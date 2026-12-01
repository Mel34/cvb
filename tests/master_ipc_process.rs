use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const MAGIC: &[u8; 4] = b"CVBI";
const VERSION: u16 = 1;
const HEADER_SIZE: usize = 20;
const TOKEN_SIZE: usize = 32;
const REGISTER_RESPONSE_SIZE: usize = 44;
const REGISTER: u16 = 1;
const UNREGISTER: u16 = 2;
const PING: u16 = 3;
const RESPONSE_BIT: u16 = 0x8000;
const STATUS_OK: u16 = 0;
const STATUS_INVALID_TOKEN: u16 = 3;

static NEXT_RUNTIME: AtomicU64 = AtomicU64::new(1);

struct ServiceProcess {
    runtime: PathBuf,
    child: Child,
}

impl ServiceProcess {
    fn start() -> Self {
        let runtime = std::env::temp_dir().join(format!(
            "cvb-master-process-test-{}-{}",
            std::process::id(),
            NEXT_RUNTIME.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_cvb-service"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start real cvb-service process");

        let mut service = Self { runtime, child };
        service.wait_until_ready();
        service
    }

    fn socket_path(&self) -> PathBuf {
        self.runtime.join("cvb/service/cvb.sock")
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("cvb-service exited before becoming ready: {status}");
            }
            if self.socket_path().exists() {
                // A bound socket can become visible just before the listener
                // worker is accepting, so verify it with a real connection.
                if UnixStream::connect(self.socket_path()).is_ok() {
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "cvb-service did not become ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect(&self) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match UnixStream::connect(self.socket_path()) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    return stream;
                }
                Err(error) if Instant::now() < deadline => {
                    let _ = error;
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("connect to cvb-service: {error}"),
            }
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

    fn restart(&mut self) {
        self.child = Command::new(env!("CARGO_BIN_EXE_cvb-service"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("restart real cvb-service process");
        self.wait_until_ready();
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
        let _ = fs::remove_dir_all(&self.runtime);
    }
}

struct Registration {
    session_id: u64,
    token: [u8; TOKEN_SIZE],
}

fn write_frame(stream: &mut UnixStream, operation: u16, request_id: u64, payload: &[u8]) {
    let mut frame = Vec::with_capacity(HEADER_SIZE + payload.len());
    frame.extend_from_slice(MAGIC);
    frame.extend_from_slice(&VERSION.to_be_bytes());
    frame.extend_from_slice(&operation.to_be_bytes());
    frame.extend_from_slice(&request_id.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    stream.write_all(&frame).unwrap();
}

fn read_frame(stream: &mut UnixStream) -> (u16, u64, Vec<u8>) {
    let mut header = [0u8; HEADER_SIZE];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header[..4], MAGIC);
    assert_eq!(u16::from_be_bytes([header[4], header[5]]), VERSION);
    let length = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;
    assert!(length <= 64 * 1024);
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).unwrap();
    (
        u16::from_be_bytes(header[6..8].try_into().unwrap()),
        u64::from_be_bytes(header[8..16].try_into().unwrap()),
        payload,
    )
}

fn request(stream: &mut UnixStream, operation: u16, request_id: u64, payload: &[u8]) -> Vec<u8> {
    write_frame(stream, operation, request_id, payload);
    let (response_operation, response_id, response_payload) = read_frame(stream);
    assert_eq!(response_operation, operation | RESPONSE_BIT);
    assert_eq!(response_id, request_id);
    response_payload
}

fn register(stream: &mut UnixStream, request_id: u64) -> Registration {
    let payload = request(stream, REGISTER, request_id, &[]);
    assert_eq!(payload.len(), REGISTER_RESPONSE_SIZE);
    assert_eq!(
        u16::from_be_bytes(payload[0..2].try_into().unwrap()),
        STATUS_OK
    );
    assert_eq!(
        u16::from_be_bytes(payload[2..4].try_into().unwrap()),
        VERSION
    );
    let session_id = u64::from_be_bytes(payload[4..12].try_into().unwrap());
    let token = payload[12..44].try_into().unwrap();
    assert_ne!(session_id, 0);
    assert_ne!(token, [0; TOKEN_SIZE]);
    Registration { session_id, token }
}

fn assert_status(payload: Vec<u8>, expected: u16) {
    assert_eq!(payload.len(), 2);
    assert_eq!(u16::from_be_bytes(payload.try_into().unwrap()), expected);
}

#[test]
fn real_service_process_isolates_sessions_and_revokes_independently() {
    let mut service = ServiceProcess::start();

    let mut first_stream = service.connect();
    let mut second_stream = service.connect();
    let first = register(&mut first_stream, 1);
    let second = register(&mut second_stream, 1);

    assert_ne!(first.session_id, second.session_id);
    assert_ne!(first.token, second.token);

    assert_status(request(&mut first_stream, PING, 2, &first.token), STATUS_OK);
    assert_status(
        request(&mut second_stream, PING, 2, &second.token),
        STATUS_OK,
    );

    // A token issued to another connection must not authenticate here.
    assert_status(
        request(&mut first_stream, PING, 3, &second.token),
        STATUS_INVALID_TOKEN,
    );

    // A failed cross-session attempt must not damage the legitimate session.
    assert_status(request(&mut first_stream, PING, 4, &first.token), STATUS_OK);

    // Explicitly unregister one session; the other remains independently live.
    assert_status(
        request(&mut second_stream, UNREGISTER, 3, &second.token),
        STATUS_OK,
    );
    drop(second_stream);
    assert_status(request(&mut first_stream, PING, 5, &first.token), STATUS_OK);

    // Closing the remaining connection exercises server-side disconnect cleanup.
    drop(first_stream);
    service.stop();
}

#[test]
fn real_service_process_can_restart_on_the_same_runtime_directory() {
    let mut service = ServiceProcess::start();
    let mut stream = service.connect();
    let first = register(&mut stream, 1);
    assert_status(request(&mut stream, PING, 2, &first.token), STATUS_OK);

    // Keep the registered client connected while the service shuts down.
    // The service must close the old transport before a replacement starts.
    service.stop();
    let mut byte = [0u8; 1];
    assert_eq!(stream.read(&mut byte).unwrap(), 0);
    drop(stream);

    service.restart();

    // A fresh service process must recreate its private socket hierarchy and
    // accept a new registration without relying on stale socket state.
    let mut stream = service.connect();
    let second = register(&mut stream, 1);
    assert_ne!(first.token, second.token);
    assert_status(request(&mut stream, PING, 2, &second.token), STATUS_OK);
    drop(stream);
    service.stop();
}
