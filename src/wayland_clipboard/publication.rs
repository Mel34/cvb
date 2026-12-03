use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, poll};

pub(super) const MIME_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_WRITERS: usize = 8;
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Publication {
    bytes: Arc<[u8]>,
    writers: Mutex<Vec<JoinHandle<()>>>,
    write_timeout: Duration,
}

impl Publication {
    pub(super) fn from_stdin() -> Result<Self, String> {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("stdin read failed: {error}"))?;

        Self::from_bytes(bytes, WRITE_TIMEOUT)
    }

    pub(super) fn from_bytes(bytes: Vec<u8>, write_timeout: Duration) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err("clipboard publication exceeds 16 MiB".into());
        }

        std::str::from_utf8(&bytes).map_err(|_| "clipboard publication requires UTF-8 text")?;

        Ok(Self {
            bytes: Arc::from(bytes),
            writers: Mutex::new(Vec::new()),
            write_timeout,
        })
    }

    pub(super) fn send(&self, mime_type: &str, fd: OwnedFd) {
        if !MIME_TYPES.contains(&mime_type) {
            return;
        }

        let Ok(mut writers) = self.writers.lock() else {
            return;
        };

        let mut index = 0;
        while index < writers.len() {
            if writers[index].is_finished() {
                let _ = writers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }

        if writers.len() >= MAX_WRITERS {
            eprintln!("clipboard_probe: concurrent writer limit reached");
            return;
        }

        let bytes = Arc::clone(&self.bytes);
        let write_timeout = self.write_timeout;
        match thread::Builder::new()
            .name("clipboard-writer".into())
            .spawn(move || {
                if let Err(error) = write_payload_with_timeout(fd, &bytes, write_timeout) {
                    eprintln!("clipboard_probe: {error}");
                }
            }) {
            Ok(writer) => writers.push(writer),
            Err(error) => {
                eprintln!("clipboard_probe: writer startup failed: {error}");
            }
        }
    }

    pub(super) fn finish(self) {
        if let Ok(writers) = self.writers.into_inner() {
            for writer in writers {
                let _ = writer.join();
            }
        }
    }
}

fn write_payload_with_timeout(
    fd: OwnedFd,
    mut bytes: &[u8],
    timeout: Duration,
) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(format!(
            "clipboard writer configuration failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let mut file = File::from(fd);
    let deadline = Instant::now() + timeout;

    while !bytes.is_empty() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or("clipboard writer timed out")?;

        match file.write(bytes) {
            Ok(0) => return Err("clipboard writer made no progress".into()),
            Ok(count) => {
                bytes = &bytes[count..];
                continue;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::BrokenPipe => return Ok(()),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => {
                return Err(format!("clipboard write failed: {error}"));
            }
        }

        let mut fds = [PollFd::new(file.as_fd(), PollFlags::POLLOUT)];
        let timeout = remaining.as_millis().clamp(1, u16::MAX as u128) as u16;

        match poll(&mut fds, timeout) {
            Ok(0) => continue,
            Ok(_) => {
                let ready = fds[0].revents().unwrap_or_else(PollFlags::empty);
                if ready.contains(PollFlags::POLLNVAL) {
                    return Err("clipboard writer descriptor invalid".into());
                }
                if ready.intersects(PollFlags::POLLERR | PollFlags::POLLHUP) {
                    return Ok(());
                }
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!("clipboard writer poll failed: {error}"));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::transfer;
    use super::*;

    #[test]
    fn writes_exact_bytes() {
        let (reader, writer) = transfer::pipe().unwrap();
        let expected = "Native CVB — clipboard\n\n".as_bytes();
        write_payload_with_timeout(writer, expected, WRITE_TIMEOUT).unwrap();
        let actual = transfer::read(reader, Instant::now() + Duration::from_secs(1)).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn writes_empty_payload() {
        let (reader, writer) = transfer::pipe().unwrap();
        write_payload_with_timeout(writer, b"", WRITE_TIMEOUT).unwrap();
        let actual = transfer::read(reader, Instant::now() + Duration::from_secs(1)).unwrap();
        assert!(actual.is_empty());
    }

    #[test]
    fn closed_reader_is_harmless() {
        let (reader, writer) = transfer::pipe().unwrap();
        drop(reader);
        assert!(write_payload_with_timeout(writer, b"test", WRITE_TIMEOUT).is_ok());
    }

    #[test]
    fn stalled_consumer_times_out() {
        let (reader, writer) = transfer::pipe().unwrap();
        let payload = vec![b'x'; 1024 * 1024];

        let error =
            write_payload_with_timeout(writer, &payload, Duration::from_millis(30)).unwrap_err();

        assert!(error.contains("timed out"));
        drop(reader);
    }

    #[test]
    fn concurrent_writers_are_bounded() {
        let publication =
            Publication::from_bytes(vec![b'x'; 1024 * 1024], Duration::from_secs(2)).unwrap();
        let mut readers = Vec::new();

        for _ in 0..=MAX_WRITERS {
            let (reader, writer) = transfer::pipe().unwrap();
            readers.push(reader);
            publication.send("text/plain", writer);
        }

        let writers = publication.writers.lock().unwrap();
        assert_eq!(writers.len(), MAX_WRITERS);
        drop(writers);

        drop(readers);
        publication.finish();
    }

    #[test]
    fn unsupported_mime_closes_request_fd() {
        let publication = Publication::from_bytes(b"plain text".to_vec(), WRITE_TIMEOUT).unwrap();
        let (reader, writer) = transfer::pipe().unwrap();

        publication.send("image/png", writer);

        let actual = transfer::read(reader, Instant::now() + Duration::from_secs(1)).unwrap();
        assert!(actual.is_empty());
        publication.finish();
    }
}
