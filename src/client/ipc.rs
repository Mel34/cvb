use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const MAGIC: &[u8; 4] = b"CVBI";
const VERSION: u16 = 1;
const HEADER_SIZE: usize = 20;
const MAX_FRAME_SIZE: usize = 64 * 1024;
const RESPONSE_BIT: u16 = 0x8000;

const REGISTER: u16 = 1;
const UNREGISTER: u16 = 2;
const PING: u16 = 3;

const STATUS_OK: u16 = 0;
const STATUS_BAD_REQUEST: u16 = 1;
const STATUS_NOT_REGISTERED: u16 = 2;
const STATUS_INVALID_TOKEN: u16 = 3;
const STATUS_UNSUPPORTED: u16 = 4;

const TOKEN_SIZE: usize = 32;
const REGISTER_RESPONSE_SIZE: usize = 44;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, PartialEq, Eq)]
struct Frame {
    operation: u16,
    request_id: u64,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    BadRequest,
    NotRegistered,
    InvalidToken,
    Unsupported,
    Unknown(u16),
}

impl Status {
    fn from_wire(value: u16) -> Self {
        match value {
            STATUS_OK => Self::Ok,
            STATUS_BAD_REQUEST => Self::BadRequest,
            STATUS_NOT_REGISTERED => Self::NotRegistered,
            STATUS_INVALID_TOKEN => Self::InvalidToken,
            STATUS_UNSUPPORTED => Self::Unsupported,
            other => Self::Unknown(other),
        }
    }
}

fn next_request_id() -> Result<u64, String> {
    NEXT_REQUEST_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            (value != 0 && value != u64::MAX).then_some(value + 1)
        })
        .map_err(|_| "CVB master IPC request identity space exhausted".to_string())
}

fn encode_frame(operation: u16, request_id: u64, payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err("CVB master IPC payload exceeds 64 KiB".into());
    }

    let mut bytes = Vec::with_capacity(HEADER_SIZE + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&VERSION.to_be_bytes());
    bytes.extend_from_slice(&operation.to_be_bytes());
    bytes.extend_from_slice(&request_id.to_be_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

fn read_frame(stream: &mut UnixStream) -> Result<Frame, String> {
    let mut header = [0u8; HEADER_SIZE];
    stream
        .read_exact(&mut header)
        .map_err(|error| format!("CVB master IPC response header failed: {error}"))?;

    if &header[0..4] != MAGIC {
        return Err("CVB master IPC response has invalid magic".into());
    }

    let version = u16::from_be_bytes([header[4], header[5]]);
    if version != VERSION {
        return Err(format!(
            "CVB master IPC protocol mismatch: server version {version}, client version {VERSION}"
        ));
    }

    let operation = u16::from_be_bytes([header[6], header[7]]);
    let request_id = u64::from_be_bytes(
        header[8..16]
            .try_into()
            .map_err(|_| "CVB master IPC response has an invalid request ID".to_string())?,
    );
    let length = u32::from_be_bytes(
        header[16..20]
            .try_into()
            .map_err(|_| "CVB master IPC response has an invalid payload length".to_string())?,
    ) as usize;

    if length > MAX_FRAME_SIZE {
        return Err("CVB master IPC response exceeds 64 KiB".into());
    }

    let mut payload = vec![0; length];
    stream
        .read_exact(&mut payload)
        .map_err(|error| format!("CVB master IPC response payload failed: {error}"))?;

    Ok(Frame {
        operation,
        request_id,
        payload,
    })
}

fn status_from_response(frame: Frame, operation: u16, request_id: u64) -> Result<Status, String> {
    if frame.operation != operation | RESPONSE_BIT {
        return Err(format!(
            "CVB master IPC response operation mismatch: expected {}, received {}",
            operation | RESPONSE_BIT,
            frame.operation
        ));
    }
    if frame.request_id != request_id {
        return Err(format!(
            "CVB master IPC response request ID mismatch: expected {request_id}, received {}",
            frame.request_id
        ));
    }
    if frame.payload.len() != 2 {
        return Err("CVB master IPC status response has an invalid payload length".into());
    }

    Ok(Status::from_wire(u16::from_be_bytes([
        frame.payload[0],
        frame.payload[1],
    ])))
}

fn status_error(status: Status, operation: &str) -> String {
    match status {
        Status::Ok => String::new(),
        Status::BadRequest => format!("CVB master rejected the {operation} request"),
        Status::NotRegistered => "CVB master session is no longer registered".into(),
        Status::InvalidToken => "CVB master rejected the session authentication token".into(),
        Status::Unsupported => format!("CVB master does not support the {operation} operation"),
        Status::Unknown(value) => {
            format!("CVB master returned unknown status {value} for {operation}")
        }
    }
}

/// An authenticated connection to cvb-service. The connection and token belong
/// to the CVB parent proxy; callers must not pass either into the Bash child.
pub(crate) struct SessionClient {
    stream: UnixStream,
    session_id: u64,
    token: [u8; TOKEN_SIZE],
}

impl SessionClient {
    /// Connect using the service's canonical XDG runtime socket location.
    pub(crate) fn connect() -> Result<Self, String> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())?;
        let path = PathBuf::from(runtime)
            .join("cvb")
            .join("service")
            .join("cvb.sock");
        Self::connect_at(&path)
    }

    fn connect_at(path: &Path) -> Result<Self, String> {
        let mut stream = UnixStream::connect(path)
            .map_err(|error| format!("CVB master service is unavailable: {error}"))?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|error| format!("cannot configure CVB master IPC read timeout: {error}"))?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|error| format!("cannot configure CVB master IPC write timeout: {error}"))?;

        let request_id = next_request_id()?;
        let request = encode_frame(REGISTER, request_id, &[])?;
        stream
            .write_all(&request)
            .map_err(|error| format!("CVB master IPC registration write failed: {error}"))?;

        let response = read_frame(&mut stream)?;
        if response.operation != REGISTER | RESPONSE_BIT {
            return Err("CVB master IPC registration response operation mismatch".into());
        }
        if response.request_id != request_id {
            return Err("CVB master IPC registration response request ID mismatch".into());
        }
        if response.payload.len() != REGISTER_RESPONSE_SIZE {
            return Err(
                "CVB master IPC registration response has an invalid payload length".into(),
            );
        }

        let status = Status::from_wire(u16::from_be_bytes([
            response.payload[0],
            response.payload[1],
        ]));
        if status != Status::Ok {
            return Err(status_error(status, "registration"));
        }

        let version = u16::from_be_bytes([response.payload[2], response.payload[3]]);
        if version != VERSION {
            return Err(format!(
                "CVB master registration protocol mismatch: server version {version}, client version {VERSION}"
            ));
        }

        let session_id = u64::from_be_bytes(
            response.payload[4..12]
                .try_into()
                .map_err(|_| "CVB master returned an invalid session ID".to_string())?,
        );
        if session_id == 0 {
            return Err("CVB master returned a zero session ID".into());
        }

        let mut token = [0u8; TOKEN_SIZE];
        token.copy_from_slice(&response.payload[12..44]);

        Ok(Self {
            stream,
            session_id,
            token,
        })
    }

    pub(crate) fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Verify the live connection and session token with the service.
    pub(crate) fn ping(&mut self) -> Result<(), String> {
        self.authenticated_request(PING, "ping")
    }

    /// Revoke the session explicitly. Socket closure also revokes it server-side.
    pub(crate) fn unregister(mut self) -> Result<(), String> {
        let result = self.authenticated_request(UNREGISTER, "unregister");
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        result
    }

    fn authenticated_request(&mut self, operation: u16, name: &str) -> Result<(), String> {
        let request_id = next_request_id()?;
        let request = encode_frame(operation, request_id, &self.token)?;
        self.stream
            .write_all(&request)
            .map_err(|error| format!("CVB master IPC {name} write failed: {error}"))?;

        let response = read_frame(&mut self.stream)?;
        let status = status_from_response(response, operation, request_id)?;
        if status != Status::Ok {
            return Err(status_error(status, name));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(1);

    fn socket_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "cvb-client-ipc-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn read_request(stream: &mut UnixStream) -> Frame {
        read_frame(stream).unwrap()
    }

    fn write_registration(stream: &mut UnixStream, request_id: u64, session_id: u64) {
        let mut payload = [0u8; REGISTER_RESPONSE_SIZE];
        payload[0..2].copy_from_slice(&STATUS_OK.to_be_bytes());
        payload[2..4].copy_from_slice(&VERSION.to_be_bytes());
        payload[4..12].copy_from_slice(&session_id.to_be_bytes());
        payload[12..44].copy_from_slice(&[0x5a; TOKEN_SIZE]);
        stream
            .write_all(&encode_frame(REGISTER | RESPONSE_BIT, request_id, &payload).unwrap())
            .unwrap();
    }

    fn write_status(stream: &mut UnixStream, operation: u16, request_id: u64, status: u16) {
        stream
            .write_all(
                &encode_frame(
                    operation | RESPONSE_BIT,
                    request_id,
                    &status.to_be_bytes(),
                )
                .unwrap(),
            )
            .unwrap();
    }

    #[test]
    fn frame_encoding_matches_service_wire_layout() {
        let encoded = encode_frame(PING, 0x0102_0304_0506_0708, &[0xaa, 0xbb]).unwrap();
        assert_eq!(&encoded[0..4], b"CVBI");
        assert_eq!(&encoded[4..6], &1u16.to_be_bytes());
        assert_eq!(&encoded[6..8], &PING.to_be_bytes());
        assert_eq!(&encoded[8..16], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&encoded[16..20], &2u32.to_be_bytes());
        assert_eq!(&encoded[20..], &[0xaa, 0xbb]);
    }

    #[test]
    fn frame_encoding_rejects_oversized_payload() {
        assert!(encode_frame(PING, 1, &vec![0; MAX_FRAME_SIZE + 1]).is_err());
    }

    #[test]
    fn decoder_rejects_bad_magic_and_unsupported_version() {
        for (magic, version) in [(*b"NOPE", VERSION), (*MAGIC, VERSION + 1)] {
            let path = socket_path();
            let listener = UnixListener::bind(&path).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; HEADER_SIZE + 0];
                stream.read_exact(&mut request).unwrap();
                let mut response =
                    encode_frame(REGISTER | RESPONSE_BIT, 1, &[0; REGISTER_RESPONSE_SIZE]).unwrap();
                response[0..4].copy_from_slice(&magic);
                response[4..6].copy_from_slice(&version.to_be_bytes());
                stream.write_all(&response).unwrap();
            });

            assert!(SessionClient::connect_at(&path).is_err());
            server.join().unwrap();
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn registration_and_authenticated_ping_use_server_token() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let register = read_request(&mut stream);
            assert_eq!(register.operation, REGISTER);
            assert!(register.payload.is_empty());
            write_registration(&mut stream, register.request_id, 42);

            let ping = read_request(&mut stream);
            assert_eq!(ping.operation, PING);
            assert_eq!(ping.payload, [0x5a; TOKEN_SIZE]);
            write_status(&mut stream, PING, ping.request_id, STATUS_OK);

            let unregister = read_request(&mut stream);
            assert_eq!(unregister.operation, UNREGISTER);
            assert_eq!(unregister.payload, [0x5a; TOKEN_SIZE]);
            write_status(&mut stream, UNREGISTER, unregister.request_id, STATUS_OK);
        });

        let mut client = SessionClient::connect_at(&path).unwrap();
        assert_eq!(client.session_id(), 42);
        client.ping().unwrap();
        client.unregister().unwrap();
        server.join().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn status_response_rejects_mismatched_operation_and_request_id() {
        let frame = Frame {
            operation: PING | RESPONSE_BIT,
            request_id: 7,
            payload: STATUS_OK.to_be_bytes().to_vec(),
        };
        assert!(status_from_response(frame, UNREGISTER, 7).is_err());

        let frame = Frame {
            operation: PING | RESPONSE_BIT,
            request_id: 8,
            payload: STATUS_OK.to_be_bytes().to_vec(),
        };
        assert!(status_from_response(frame, PING, 7).is_err());
    }

    #[test]
    fn registration_rejects_zero_session_id() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let register = read_request(&mut stream);
            write_registration(&mut stream, register.request_id, 0);
        });

        assert!(SessionClient::connect_at(&path).is_err());
        server.join().unwrap();
        fs::remove_file(path).unwrap();
    }
}
