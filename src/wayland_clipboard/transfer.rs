use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, poll};
use wayland_client::Connection;

pub(super) const TIMEOUT: Duration = Duration::from_millis(750);
const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [-1; 2];

    // Keep the writer blocking for compatibility with external owners.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(format!(
            "clipboard pipe failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(format!(
            "clipboard pipe configuration failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    Ok((reader, writer))
}

fn remaining_ms(deadline: Instant) -> Result<u16, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.as_millis().clamp(1, u16::MAX as u128) as u16)
        .ok_or_else(|| "clipboard transfer timed out".into())
}

pub(super) fn flush(connection: &Connection, deadline: Instant) -> Result<(), String> {
    loop {
        remaining_ms(deadline)?;

        match connection.flush() {
            Ok(()) => return Ok(()),
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => {
                return Err(format!("clipboard request flush failed: {error}"));
            }
        }

        let fd = connection.as_fd();
        let mut fds = [PollFd::new(fd, PollFlags::POLLOUT)];

        match poll(&mut fds, remaining_ms(deadline)?) {
            Ok(0) => continue,
            Ok(_) => {
                let ready = fds[0].revents().unwrap_or_else(PollFlags::empty);
                if ready.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
                    return Err("Wayland connection disconnected".into());
                }
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!("clipboard request poll failed: {error}"));
            }
        }
    }
}

pub(super) fn read(reader: OwnedFd, deadline: Instant) -> Result<Vec<u8>, String> {
    read_bounded(reader, deadline, MAX_BYTES)
}

fn read_bounded(reader: OwnedFd, deadline: Instant, limit: usize) -> Result<Vec<u8>, String> {
    let mut reader = File::from(reader);
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];

    loop {
        remaining_ms(deadline)?;

        match reader.read(&mut buffer) {
            Ok(0) => return Ok(bytes),
            Ok(count) => {
                if count > limit.saturating_sub(bytes.len()) {
                    return Err(format!("clipboard payload exceeds {limit} bytes"));
                }
                bytes.extend_from_slice(&buffer[..count]);
                continue;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => {
                return Err(format!("clipboard pipe read failed: {error}"));
            }
        }

        let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];

        match poll(&mut fds, remaining_ms(deadline)?) {
            Ok(0) => continue,
            Ok(_) => {
                let ready = fds[0].revents().unwrap_or_else(PollFlags::empty);
                if ready.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
                    return Err("clipboard pipe failed".into());
                }
                // POLLHUP is normal: drain remaining bytes and read EOF.
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!("clipboard pipe poll failed: {error}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    #[test]
    fn preserves_exact_bytes() {
        let (reader, writer) = pipe().unwrap();
        let expected = "CVB — Wayland\n\n".as_bytes();
        let mut writer = File::from(writer);
        writer.write_all(expected).unwrap();
        drop(writer);
        assert_eq!(read(reader, deadline()).unwrap(), expected);
    }

    #[test]
    fn accepts_empty_payload() {
        let (reader, writer) = pipe().unwrap();
        drop(writer);
        assert!(read(reader, deadline()).unwrap().is_empty());
    }

    #[test]
    fn accepts_exact_limit() {
        let (reader, writer) = pipe().unwrap();
        let mut writer = File::from(writer);
        writer.write_all(b"1234").unwrap();
        drop(writer);
        assert_eq!(read_bounded(reader, deadline(), 4).unwrap(), b"1234");
    }

    #[test]
    fn rejects_oversized_payload() {
        let (reader, writer) = pipe().unwrap();
        let mut writer = File::from(writer);
        writer.write_all(b"12345").unwrap();
        drop(writer);
        assert!(
            read_bounded(reader, deadline(), 4)
                .unwrap_err()
                .contains("exceeds")
        );
    }

    #[test]
    fn stalled_writer_times_out() {
        let (reader, _writer) = pipe().unwrap();
        let deadline = Instant::now() + Duration::from_millis(30);
        assert!(read(reader, deadline).unwrap_err().contains("timed out"));
    }
}
