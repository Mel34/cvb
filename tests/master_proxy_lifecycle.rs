use nix::pty::{Winsize, openpty};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_RUNTIME: AtomicU64 = AtomicU64::new(1);
const READY_PROMPT: &str = "__CVB_PROXY_READY__";

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "cvb-proxy-lifecycle-{}-{}",
            std::process::id(),
            NEXT_RUNTIME.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(path.join("runtime")).unwrap();
        fs::set_permissions(path.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(path.join("home")).unwrap();
        fs::create_dir(path.join("config")).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn runtime(&self) -> PathBuf {
        self.0.join("runtime")
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ServiceProcess {
    runtime: PathBuf,
    log: PathBuf,
    child: Child,
}

impl ServiceProcess {
    fn start(runtime: &Path, log: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_cvb-service"))
            .env("XDG_RUNTIME_DIR", runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(File::create(log).unwrap()))
            .spawn()
            .expect("start real cvb-service process");

        let mut service = Self {
            runtime: runtime.to_path_buf(),
            log: log.to_path_buf(),
            child,
        };
        service.wait_until_ready();
        service
    }

    fn socket_path(&self) -> PathBuf {
        self.runtime.join("cvb/service/cvb.sock")
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("cvb-service exited before becoming ready: {status}");
            }
            if self.socket_path().exists()
                && std::os::unix::net::UnixStream::connect(self.socket_path()).is_ok()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cvb-service did not become ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let result = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
            assert_eq!(result, 0, "send SIGTERM to cvb-service");
            let status = self.child.wait().unwrap();
            assert!(status.success(), "cvb-service shutdown failed: {status}");
        }
        assert!(
            !self.socket_path().exists(),
            "cvb-service must remove its socket on clean shutdown"
        );
    }

    fn kill_abruptly(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let result = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGKILL) };
            assert_eq!(result, 0, "send SIGKILL to cvb-service");
            let status = self.child.wait().unwrap();
            assert!(!status.success(), "SIGKILL must terminate cvb-service");
        }

        assert!(
            self.socket_path().exists(),
            "SIGKILL should leave a stale socket entry for recovery testing"
        );
    }

    fn restart_after_crash(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_some(),
            "cannot restart after crash while the previous service is alive"
        );
        fs::write(&self.log, "").unwrap();
        let runtime = self.runtime.clone();
        let log = self.log.clone();
        *self = Self::start(&runtime, &log);
    }

    fn restart(&mut self) {
        self.stop();
        // The old process has exited and released its lock. Start with a fresh
        // log so session IDs reused by a new service process remain attributable.
        fs::write(&self.log, "").unwrap();
        let runtime = self.runtime.clone();
        let log = self.log.clone();
        *self = Self::start(&runtime, &log);
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for_revocation(&self, session_id: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let needle = format!("event=session_revoked session_id={session_id}");
        loop {
            let log = self.log_text();
            if log.contains(&needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "service did not revoke session {session_id}; log:\n{log}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ServiceProcess {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = self.child.wait();
        }
    }
}

struct ProxyProcess {
    child: Child,
    master: File,
    debug_log: PathBuf,
    output: Vec<u8>,
    sentinel: String,
    sentinel_sequence: usize,
}

impl ProxyProcess {
    fn start(root: &TestRoot, label: &str) -> Self {
        let home = root.path().join("home");
        let runtime = root.runtime();
        let config = root.path().join("config");
        let init = root.path().join(format!("{label}-init.sh"));
        let history = root.path().join(format!("{label}-history"));
        let parent_history = root.path().join(format!("{label}-parent-history"));
        let cwd = root.path().join(format!("{label}-cwd"));
        let debug_log = root.path().join(format!("{label}-proxy.log"));

        fs::write(&init, format!("PS1='{READY_PROMPT} '\n")).unwrap();
        for path in [&history, &parent_history, &cwd] {
            fs::write(path, "").unwrap();
        }

        let bash_source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/cvb.bash");
        let control_source =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/cvb-control.bash");
        let bash_hash = Sha256::digest(fs::read(&bash_source).unwrap());
        let bash_hash = bash_hash
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();

        let winsize = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(Some(&winsize), None).expect("create controlling test PTY");
        let master = File::from(pty.master);
        let slave = File::from(pty.slave);
        let stdin = slave.try_clone().unwrap();
        let stdout = slave.try_clone().unwrap();

        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );

        let mut command = Command::new(env!("CARGO_BIN_EXE_cvb"));
        command
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(slave))
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CONFIG_HOME", &config)
            .env("CVB_INIT_FILE", &init)
            .env("CVB_PARENT_HISTORY_FILE", &parent_history)
            .env("CVB_HISTORY_FILE", &history)
            .env("CVB_CWD_FILE", &cwd)
            .env("CVB_BASH_SOURCE", &bash_source)
            .env("CVB_BASH_SHA256", bash_hash)
            .env("CVB_CONTROL_BASH_SOURCE", &control_source)
            .env("CVB_DEBUG_LOG", &debug_log)
            .env("CVB_TEST_SENTINEL", format!("CVB_PROXY_{label}_SENTINEL"))
            .env("TERM", "xterm-256color")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .env_remove("BASH_ENV");

        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = command.spawn().expect("start real CVB proxy process");
        let mut proxy = Self {
            child,
            master,
            debug_log,
            output: Vec::new(),
            sentinel: format!("CVB_PROXY_{label}_SENTINEL"),
            sentinel_sequence: 0,
        };
        proxy.wait_for_output(READY_PROMPT, Duration::from_secs(10));
        proxy
    }

    fn read_available(&mut self) {
        let mut buffer = [0u8; 4096];
        loop {
            match self.master.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => self.output.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                // Linux PTY masters report EIO after the slave side closes.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("read CVB test PTY: {error}"),
            }
        }
    }

    fn wait_for_output(&mut self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            self.read_available();
            if self
                .output
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
            {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!(
                    "CVB exited before output {needle:?}: {status}\n{}",
                    String::from_utf8_lossy(&self.output)
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}\n{}",
                String::from_utf8_lossy(&self.output)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn send_line(&mut self, line: &str) {
        let bytes = format!("{line}\n");
        let mut offset = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        while offset < bytes.len() {
            match self.master.write(&bytes.as_bytes()[offset..]) {
                Ok(0) => panic!("write to CVB test PTY returned zero"),
                Ok(count) => offset += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out writing to CVB test PTY"
                    );
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("write to CVB test PTY: {error}"),
            }
        }
    }

    fn send_sentinel(&mut self) {
        self.sentinel_sequence += 1;
        let expected = format!("{}_{}", self.sentinel, self.sentinel_sequence);
        self.send_line(&format!(
            "printf '%s_%s\\n' \"$CVB_TEST_SENTINEL\" {}",
            self.sentinel_sequence
        ));
        self.wait_for_output(&expected, Duration::from_secs(5));
    }

    fn capture_child_descriptors(&mut self) -> Vec<(u32, String)> {
        let marker = format!("CVB_BASHPID_{}", self.sentinel_sequence);
        self.send_line(&format!("printf '%s%s\\n' '{marker}' \"$BASHPID\""));
        self.wait_for_output(&marker, Duration::from_secs(5));

        let marker_start = self
            .output
            .windows(marker.len())
            .rposition(|window| window == marker.as_bytes())
            .expect("Bash PID marker was observed");
        let pid_start = marker_start + marker.len();
        let pid_end = self.output[pid_start..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .map(|offset| pid_start + offset)
            .expect("Bash PID output is newline-terminated");
        let pid: u32 = std::str::from_utf8(&self.output[pid_start..pid_end])
            .expect("Bash PID is UTF-8")
            .parse()
            .expect("Bash PID is numeric");

        let descriptor_dir = PathBuf::from(format!("/proc/{pid}/fd"));
        fs::read_dir(&descriptor_dir)
            .unwrap_or_else(|error| {
                panic!("read Bash descriptor directory {descriptor_dir:?}: {error}")
            })
            .map(|entry| {
                let entry = entry.expect("read Bash descriptor entry");
                let fd: u32 = entry
                    .file_name()
                    .to_str()
                    .expect("descriptor filename is UTF-8")
                    .parse()
                    .expect("descriptor filename is numeric");
                let target = fs::read_link(entry.path())
                    .unwrap_or_else(|error| panic!("read Bash fd {fd} symlink: {error}"));
                (fd, target.to_string_lossy().into_owned())
            })
            .collect()
    }

    fn session_ids(&self) -> Vec<u64> {
        fs::read_to_string(&self.debug_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let value = line
                    .split("event=master_ipc_registered session_id=Some(")
                    .nth(1)?;
                value.split(')').next()?.parse().ok()
            })
            .collect()
    }

    fn wait_for_registration_count(&self, count: usize, timeout: Duration) -> Vec<u64> {
        let deadline = Instant::now() + timeout;
        loop {
            let ids = self.session_ids();
            if ids.len() >= count {
                return ids;
            }
            assert!(
                Instant::now() < deadline,
                "CVB did not reach registration {count}; observed {ids:?}\n{}",
                fs::read_to_string(&self.debug_log).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn disconnect_count(&self) -> usize {
        fs::read_to_string(&self.debug_log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("event=master_ipc_disconnected"))
            .count()
    }

    fn wait_for_disconnect(&self, previous_count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let count = self.disconnect_count();
            if count > previous_count {
                return;
            }
            let log = fs::read_to_string(&self.debug_log).unwrap_or_default();
            assert!(
                Instant::now() < deadline,
                "CVB did not report a new master IPC disconnection (previous: {previous_count}, current: {count}):\n{log}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill_abruptly(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let result = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGKILL) };
            assert_eq!(result, 0, "send SIGKILL to CVB proxy");
            let _ = self.child.wait().unwrap();
        }
    }

    fn exit_normally(&mut self) {
        self.send_line("exit");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert_eq!(
                    status.code(),
                    Some(0),
                    "CVB proxy exited unexpectedly: {status}"
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "CVB proxy did not exit after Bash exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ProxyProcess {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

#[test]
fn bash_child_inherits_only_standard_streams_and_the_control_channel() {
    let root = TestRoot::new();
    let runtime = root.runtime();
    let service_log = root.path().join("service.log");

    let _service = ServiceProcess::start(&runtime, &service_log);
    let mut proxy = ProxyProcess::start(&root, "descriptor-inventory");
    proxy.wait_for_registration_count(1, Duration::from_secs(8));

    // Inspect the actual interactive Bash process after exec, while the CVB
    // proxy has an active master IPC registration in its separate process.
    let descriptors = proxy.capture_child_descriptors();
    let mut descriptors = descriptors;
    descriptors.sort_by_key(|(fd, _)| *fd);

    let by_number: std::collections::BTreeMap<u32, &str> = descriptors
        .iter()
        .map(|(fd, target)| (*fd, target.as_str()))
        .collect();

    for fd in 0..=2 {
        let target = by_number
            .get(&fd)
            .unwrap_or_else(|| panic!("Bash is missing standard descriptor {fd}: {descriptors:?}"));
        assert!(
            target.starts_with("/dev/pts/"),
            "standard descriptor {fd} must refer to the controlling PTY, got {target:?}"
        );
    }

    let control_target = by_number
        .get(&3)
        .expect("Bash must inherit CVB control descriptor 3");
    assert!(
        control_target.starts_with("socket:["),
        "descriptor 3 must be the CVB control socket, got {control_target:?}"
    );

    // Bash opens its own runtime descriptors after exec (for example /dev/ptmx,
    // /dev/null, and its rcfile). Those are legitimate and version-dependent.
    // The security boundary here is that the only socket in Bash is the
    // explicitly installed control channel; the proxy's master IPC socket
    // must not appear in the shell.
    let socket_descriptors: Vec<u32> = descriptors
        .iter()
        .filter_map(|(fd, target)| target.starts_with("socket:[").then_some(*fd))
        .collect();
    assert_eq!(
        socket_descriptors,
        vec![3],
        "Bash must not inherit any socket other than its control channel: {descriptors:?}"
    );

    proxy.send_sentinel();
    proxy.exit_normally();
}

#[test]
fn real_proxy_sessions_survive_peer_exit_and_master_restart_without_losing_the_pty() {
    let root = TestRoot::new();
    let runtime = root.runtime();
    let service_log = root.path().join("service.log");

    // A CVB proxy must start and keep its shell usable before the optional
    // master service exists.
    let mut first = ProxyProcess::start(&root, "first");
    first.send_sentinel();

    let mut service = ServiceProcess::start(&runtime, &service_log);
    let first_ids = first.wait_for_registration_count(1, Duration::from_secs(40));

    let mut second = ProxyProcess::start(&root, "second");
    let second_ids = second.wait_for_registration_count(1, Duration::from_secs(8));
    let first_id = first_ids[0];
    let second_id = second_ids[0];

    assert_ne!(
        first_id, second_id,
        "concurrent CVB proxies must receive distinct live session IDs"
    );

    first.send_sentinel();
    second.send_sentinel();

    // An abrupt proxy death must revoke only that proxy's registration.
    first.kill_abruptly();
    service.wait_for_revocation(first_id);
    assert!(
        !service
            .log_text()
            .contains(&format!("event=session_revoked session_id={second_id}")),
        "killing one proxy must not revoke the other proxy's session"
    );

    second.send_sentinel();

    // Take the master down while the second proxy remains interactive.
    service.stop();
    second.send_sentinel();

    // Restart against the same runtime directory. The surviving proxy must
    // register again; session IDs may restart with the service process, so
    // registration count, not numeric inequality, proves a fresh handshake.
    service.restart();
    let registrations = second.wait_for_registration_count(2, Duration::from_secs(40));
    assert!(
        registrations.len() >= 2,
        "expected a fresh registration after restart"
    );

    second.send_sentinel();

    // Normal shell exit closes the proxy socket and revokes the new session.
    let restarted_id = *registrations.last().unwrap();
    second.exit_normally();
    service.wait_for_revocation(restarted_id);
    service.stop();
}

#[test]
fn proxy_recovers_after_sigkill_of_master_and_stale_socket_cleanup() {
    let root = TestRoot::new();
    let runtime = root.runtime();
    let service_log = root.path().join("service.log");

    let mut service = ServiceProcess::start(&runtime, &service_log);
    let mut proxy = ProxyProcess::start(&root, "sigkill");

    let first = proxy.wait_for_registration_count(1, Duration::from_secs(8));
    proxy.send_sentinel();

    let disconnects_before_kill = proxy.disconnect_count();
    service.kill_abruptly();

    proxy.wait_for_disconnect(disconnects_before_kill, Duration::from_secs(8));
    proxy.send_sentinel();

    service.restart_after_crash();

    let registrations = proxy.wait_for_registration_count(2, Duration::from_secs(40));

    assert!(registrations.len() >= 2);
    proxy.send_sentinel();

    assert_eq!(
        service
            .log_text()
            .matches("event=session_registered session_id=")
            .count(),
        1,
        "restarted master should have exactly one registration"
    );

    let session_id = *registrations.last().unwrap();
    proxy.exit_normally();
    service.wait_for_revocation(session_id);
    service.stop();

    assert!(!first.is_empty());
}

#[test]
fn repeated_master_restarts_do_not_duplicate_proxy_registrations() {
    let root = TestRoot::new();
    let runtime = root.runtime();
    let service_log = root.path().join("service.log");

    let mut service = ServiceProcess::start(&runtime, &service_log);
    let mut proxy = ProxyProcess::start(&root, "repeated");

    proxy.wait_for_registration_count(1, Duration::from_secs(8));

    for expected_count in 2..=4 {
        service.restart();

        let registrations =
            proxy.wait_for_registration_count(expected_count, Duration::from_secs(40));

        assert_eq!(registrations.len(), expected_count);

        proxy.send_sentinel();

        let log = service.log_text();

        assert_eq!(
            log.matches("event=session_registered session_id=").count(),
            1,
            "each fresh service process must register the surviving proxy exactly once"
        );

        assert!(
            !log.contains("event=session_revoked"),
            "a live proxy must not be revoked during successful reconnection"
        );
    }

    let session_id = *proxy.session_ids().last().unwrap();

    proxy.exit_normally();
    service.wait_for_revocation(session_id);
    service.stop();
}

#[test]
fn proxy_exits_cleanly_while_master_is_offline() {
    let root = TestRoot::new();
    let runtime = root.runtime();
    let service_log = root.path().join("service.log");

    let mut service = ServiceProcess::start(&runtime, &service_log);
    let mut proxy = ProxyProcess::start(&root, "offline-exit");

    proxy.wait_for_registration_count(1, Duration::from_secs(8));

    let disconnects_before_stop = proxy.disconnect_count();
    service.stop();

    proxy.wait_for_disconnect(disconnects_before_stop, Duration::from_secs(8));
    proxy.send_sentinel();
    proxy.exit_normally();

    service.restart();

    let mut replacement = ProxyProcess::start(&root, "replacement");

    let registrations = replacement.wait_for_registration_count(1, Duration::from_secs(8));

    replacement.send_sentinel();
    replacement.exit_normally();

    service.wait_for_revocation(*registrations.last().unwrap());
    service.stop();
}
