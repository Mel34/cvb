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
const STATUS_BAD_REQUEST: u16 = 1;
const STATUS_NOT_REGISTERED: u16 = 2;
const STATUS_INVALID_TOKEN: u16 = 3;
const STATUS_UNSUPPORTED: u16 = 4;
const MAX_FRAME_SIZE: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 64;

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
                if let Ok(probe) = UnixStream::connect(self.socket_path()) {
                    drop(probe);
                    // Let the accept worker consume the short-lived readiness
                    // probe before tests begin filling the connection limit.
                    thread::sleep(Duration::from_millis(20));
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

fn write_raw_header(
    stream: &mut UnixStream,
    magic: &[u8; 4],
    version: u16,
    operation: u16,
    request_id: u64,
    declared_length: u32,
) {
    let mut header = [0u8; HEADER_SIZE];
    header[0..4].copy_from_slice(magic);
    header[4..6].copy_from_slice(&version.to_be_bytes());
    header[6..8].copy_from_slice(&operation.to_be_bytes());
    header[8..16].copy_from_slice(&request_id.to_be_bytes());
    header[16..20].copy_from_slice(&declared_length.to_be_bytes());
    stream.write_all(&header).unwrap();
}

fn assert_peer_closed(stream: &mut UnixStream, reason: &str) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut byte = [0u8; 1];
    let result = stream.read(&mut byte);
    assert!(
        matches!(&result, Ok(0)),
        "{reason}: expected the service to close the malformed connection, got {result:?}"
    );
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

#[test]
fn malformed_frames_close_only_the_offending_connection() {
    let mut service = ServiceProcess::start();

    // Keep one authenticated connection alive throughout the fault injection.
    let mut healthy = service.connect();
    let registration = register(&mut healthy, 1);

    // Invalid magic, unsupported version, and an oversized declared payload
    // must be rejected from the fixed-size header without allocating a body.
    for (label, magic, version, declared_length) in [
        ("invalid magic", b"NOPE", VERSION, 0),
        ("unsupported version", MAGIC, VERSION + 1, 0),
        (
            "oversized frame",
            MAGIC,
            VERSION,
            (MAX_FRAME_SIZE + 1) as u32,
        ),
    ] {
        let mut malformed = service.connect();
        write_raw_header(&mut malformed, magic, version, PING, 10, declared_length);
        assert_peer_closed(&mut malformed, label);
        assert_status(
            request(&mut healthy, PING, 10, &registration.token),
            STATUS_OK,
        );
    }

    // EOF in either the header or payload is a protocol error, not a service
    // failure. Half-close the client write side so the server observes it.
    let mut truncated_header = service.connect();
    let mut partial_header = [0u8; 7];
    partial_header[..4].copy_from_slice(MAGIC);
    partial_header[4..6].copy_from_slice(&VERSION.to_be_bytes());
    partial_header[6] = PING.to_be_bytes()[0];
    truncated_header.write_all(&partial_header).unwrap();
    truncated_header
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    assert_peer_closed(&mut truncated_header, "truncated header");

    let mut truncated_payload = service.connect();
    write_raw_header(&mut truncated_payload, MAGIC, VERSION, PING, 11, 8);
    truncated_payload.write_all(&[0x5a; 3]).unwrap();
    truncated_payload
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    assert_peer_closed(&mut truncated_payload, "truncated payload");

    // The original session remains authenticated and a fresh connection can
    // still register after every malformed peer has been discarded.
    assert_status(
        request(&mut healthy, PING, 12, &registration.token),
        STATUS_OK,
    );
    let mut replacement = service.connect();
    let replacement_registration = register(&mut replacement, 1);
    assert_status(
        request(&mut replacement, PING, 2, &replacement_registration.token),
        STATUS_OK,
    );

    drop(replacement);
    drop(healthy);
    service.stop();
}

#[test]
fn unsupported_operations_and_bad_requests_do_not_poison_sessions() {
    let mut service = ServiceProcess::start();

    let mut registered = service.connect();
    let registration = register(&mut registered, 1);

    // Unknown operations receive an explicit status and leave the valid
    // registration usable. The service echoes the operation and request ID.
    assert_status(
        request(&mut registered, 0x7fff, 2, &registration.token),
        STATUS_UNSUPPORTED,
    );

    // The configured maximum is inclusive: a full 64 KiB payload is valid,
    // while the oversized-header case is rejected before its body is read.
    let maximum_payload = vec![0xa5; MAX_FRAME_SIZE];
    assert_status(
        request(&mut registered, 0x7fff, 3, &maximum_payload),
        STATUS_UNSUPPORTED,
    );

    // REGISTER with a payload is a recoverable bad request. It must not
    // replace or revoke the already-issued token.
    assert_status(
        request(&mut registered, REGISTER, 4, &[0xaa]),
        STATUS_BAD_REQUEST,
    );
    assert_status(
        request(&mut registered, PING, 5, &registration.token),
        STATUS_OK,
    );

    // An unknown operation before registration is rejected without granting
    // a session; a subsequent well-formed REGISTER must still succeed.
    let mut unregistered = service.connect();
    assert_status(
        request(&mut unregistered, 0x7fff, 5, &[]),
        STATUS_NOT_REGISTERED,
    );
    let fresh = register(&mut unregistered, 6);
    assert_status(request(&mut unregistered, PING, 7, &fresh.token), STATUS_OK);

    drop(unregistered);
    drop(registered);
    service.stop();
}

#[test]
fn invalid_tokens_and_duplicate_registration_preserve_the_original_session() {
    let mut service = ServiceProcess::start();
    let mut stream = service.connect();
    let registration = register(&mut stream, 1);

    for invalid in [
        Vec::new(),
        vec![0x5a; TOKEN_SIZE - 1],
        vec![0x5a; TOKEN_SIZE + 1],
    ] {
        assert_status(
            request(&mut stream, PING, 2, &invalid),
            STATUS_INVALID_TOKEN,
        );
    }

    let mut wrong_token = registration.token;
    wrong_token[0] ^= 0x80;
    assert_status(
        request(&mut stream, PING, 3, &wrong_token),
        STATUS_INVALID_TOKEN,
    );

    // A second REGISTER on the same connection must not replace its original
    // token or create a second session.
    assert_status(request(&mut stream, REGISTER, 4, &[]), STATUS_BAD_REQUEST);
    assert_status(
        request(&mut stream, PING, 5, &registration.token),
        STATUS_OK,
    );

    // UNREGISTER is terminal for that connection. Its token cannot be reused
    // on a different connection, which has no registration of its own.
    assert_status(
        request(&mut stream, UNREGISTER, 6, &registration.token),
        STATUS_OK,
    );
    assert_peer_closed(&mut stream, "unregistered connection");

    let mut fresh = service.connect();
    assert_status(
        request(&mut fresh, PING, 7, &registration.token),
        STATUS_NOT_REGISTERED,
    );
    let replacement = register(&mut fresh, 8);
    assert_status(request(&mut fresh, PING, 9, &replacement.token), STATUS_OK);

    drop(fresh);
    service.stop();
}

#[test]
fn connection_limit_rejects_excess_peers_without_disturbing_admitted_sessions() {
    let mut service = ServiceProcess::start();
    let mut admitted = Vec::with_capacity(MAX_CONNECTIONS);

    for request_id in 1..=MAX_CONNECTIONS {
        let mut stream = service.connect();
        let registration = register(&mut stream, request_id as u64);
        admitted.push((stream, registration));
    }

    let mut excess = service.connect();
    assert_peer_closed(&mut excess, "connection above configured limit");

    // All admitted clients remain independently authenticated after the
    // rejected connection. This also proves the limit is not an off-by-one.
    for (index, (stream, registration)) in admitted.iter_mut().enumerate() {
        assert_status(
            request(stream, PING, 100 + index as u64, &registration.token),
            STATUS_OK,
        );
    }

    drop(admitted);
    service.stop();
}
