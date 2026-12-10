use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::clipboard_ipc::{self, ChunkAssembler, ReadMetadata};

const MAGIC: &[u8; 4] = b"CVBI";
const VERSION: u16 = 1;
const HEADER_SIZE: usize = 20;
const MAX_FRAME_SIZE: usize = 64 * 1024;
const RESPONSE_BIT: u16 = 0x8000;

const REGISTER: u16 = 1;
const STATUS_OK: u16 = 0;
const STATUS_BAD_REQUEST: u16 = 1;
const STATUS_NOT_REGISTERED: u16 = 2;
const STATUS_INVALID_TOKEN: u16 = 3;
const STATUS_UNSUPPORTED: u16 = 4;

const TOKEN_SIZE: usize = 32;
const REGISTER_RESPONSE_SIZE: usize = 44;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(2);

const RECONNECT_INITIAL: Duration = Duration::from_millis(250);
// Retrying a missing socket costs almost nothing, and the outage note
// promises that output is copied once the service starts: keep the wait short.
const RECONNECT_MAX: Duration = Duration::from_secs(2);
const RECONNECT_JITTER_PERCENT: u64 = 20;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_JITTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

#[derive(Debug, PartialEq, Eq)]
struct Frame {
    operation: u16,
    request_id: u64,
    payload: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClipboardResult {
    Read(Option<Vec<u8>>),
    Write,
    Restore,
}

enum ClipboardTransfer {
    Restore {
        request_id: u64,
        deadline: Instant,
    },
    Read {
        request_id: u64,
        deadline: Instant,
        metadata_received: bool,
        assembler: Option<ChunkAssembler>,
    },
    Write {
        request_id: u64,
        deadline: Instant,
        bytes: Vec<u8>,
        offset: usize,
        next_index: u32,
        phase: WritePhase,
    },
}

enum WritePhase {
    BeginQueued,
    SendingChunks,
    ChunkQueued { end_offset: usize },
    AwaitingResponse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    Connecting,
    Registering,
    Registered,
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

/// Decode at most one complete frame while retaining an incomplete prefix.
fn decode_frame(buffer: &mut Vec<u8>) -> Result<Option<Frame>, String> {
    if buffer.len() < HEADER_SIZE {
        return Ok(None);
    }

    if &buffer[0..4] != MAGIC {
        return Err("CVB master IPC response has invalid magic".into());
    }

    let version = u16::from_be_bytes([buffer[4], buffer[5]]);
    if version != VERSION {
        return Err(format!(
            "CVB master IPC protocol mismatch: server version {version}, client version {VERSION}"
        ));
    }

    let length = u32::from_be_bytes(
        buffer[16..20]
            .try_into()
            .map_err(|_| "CVB master IPC response has an invalid payload length".to_string())?,
    ) as usize;
    if length > MAX_FRAME_SIZE {
        return Err("CVB master IPC response exceeds 64 KiB".into());
    }

    let frame_length = HEADER_SIZE + length;
    if buffer.len() < frame_length {
        return Ok(None);
    }
    let operation = u16::from_be_bytes([buffer[6], buffer[7]]);
    let request_id = u64::from_be_bytes(
        buffer[8..16]
            .try_into()
            .map_err(|_| "CVB master IPC response has an invalid request ID".to_string())?,
    );
    let payload = buffer[HEADER_SIZE..frame_length].to_vec();
    buffer.drain(..frame_length);

    Ok(Some(Frame {
        operation,
        request_id,
        payload,
    }))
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

fn clipboard_status_error(status: u16) -> String {
    match status {
        clipboard_ipc::STATUS_BAD_REQUEST => "CVB master rejected the clipboard request".into(),
        clipboard_ipc::STATUS_NOT_REGISTERED => "CVB master session is no longer registered".into(),
        clipboard_ipc::STATUS_INVALID_TOKEN => {
            "CVB master rejected clipboard authentication".into()
        }
        clipboard_ipc::STATUS_UNSUPPORTED => {
            "CVB master does not support clipboard transfers".into()
        }
        clipboard_ipc::STATUS_BUSY => "CVB clipboard service is busy".into(),
        clipboard_ipc::STATUS_UNAVAILABLE => "CVB clipboard owner is unavailable".into(),
        clipboard_ipc::STATUS_TOO_LARGE => "CVB clipboard transfer exceeds the size limit".into(),
        clipboard_ipc::STATUS_CANCELLED => "CVB clipboard transfer was cancelled".into(),
        clipboard_ipc::STATUS_TIMED_OUT => "CVB clipboard transfer timed out".into(),
        clipboard_ipc::STATUS_UNAUTHORIZED => {
            "CVB master denied clipboard publication: focus authorization was missing, revoked \
             or no longer current"
                .into()
        }
        other => format!("CVB master returned unknown clipboard status {other}"),
    }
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

/// Write as much as the nonblocking socket currently accepts, preserving the
/// caller's offset when the descriptor would block.
fn write_pending<W: Write>(writer: &mut W, buffer: &[u8], offset: &mut usize) -> io::Result<bool> {
    if *offset > buffer.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CVB master IPC write offset exceeds buffer length",
        ));
    }

    while *offset < buffer.len() {
        match writer.write(&buffer[*offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned zero bytes",
                ));
            }
            Ok(count) => *offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        }
    }

    Ok(true)
}

/// An authenticated connection to cvb-service, advanced only by the owning
/// proxy's readiness loop. The socket and token must never be passed to Bash.
pub(crate) struct SessionClient {
    stream: UnixStream,
    state: ConnectionState,
    deadline: Instant,
    request_id: u64,
    write_buffer: Vec<u8>,
    write_offset: usize,
    read_buffer: Vec<u8>,
    session_id: Option<u64>,
    token: Option<[u8; TOKEN_SIZE]>,
    transfer: Option<ClipboardTransfer>,
    clipboard_result: Option<Result<ClipboardResult, String>>,
}

impl SessionClient {
    /// Start a nonblocking connection to the canonical XDG runtime socket.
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
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() || bytes.contains(&0) {
            return Err("CVB master IPC socket path is empty or contains NUL".into());
        }

        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if bytes.len() >= address.sun_path.len() {
            return Err("CVB master IPC socket path is too long".into());
        }
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                address.sun_path.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }

        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(format!(
                "cannot create CVB master IPC socket: {}",
                io::Error::last_os_error()
            ));
        }

        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let address_length =
            (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
        let result = unsafe {
            libc::connect(
                stream.as_raw_fd(),
                (&address as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                address_length,
            )
        };

        let connecting = if result == 0 {
            false
        } else {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINPROGRESS)
                || error.raw_os_error() == Some(libc::EAGAIN)
                || error.raw_os_error() == Some(libc::EINTR)
            {
                true
            } else {
                return Err(format!("CVB master service is unavailable: {error}"));
            }
        };

        let request_id = next_request_id()?;
        let mut client = Self {
            stream,
            state: ConnectionState::Connecting,
            deadline: Instant::now() + CONNECT_TIMEOUT,
            request_id,
            write_buffer: Vec::new(),
            write_offset: 0,
            read_buffer: Vec::with_capacity(HEADER_SIZE + REGISTER_RESPONSE_SIZE),
            session_id: None,
            token: None,
            transfer: None,
            clipboard_result: None,
        };

        if !connecting {
            client.begin_registration()?;
        }

        Ok(client)
    }

    /// Establish and register a native clipboard client for synchronous
    /// startup/CLI work before handing it to the PTY proxy or dropping it.
    pub(crate) fn connect_blocking() -> Result<Self, String> {
        let mut client = Self::connect()?;
        client.finish_registration_blocking()?;
        Ok(client)
    }

    fn finish_registration_blocking(&mut self) -> Result<(), String> {
        while self.state != ConnectionState::Registered {
            self.wait_for_io()?;
        }
        Ok(())
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub(crate) fn state(&self) -> ConnectionState {
        self.state
    }

    pub(crate) fn session_id(&self) -> Option<u64> {
        self.session_id
    }

    /// Whether the poll loop should request POLLOUT for this socket.
    pub(crate) fn wants_write(&self) -> bool {
        self.state == ConnectionState::Connecting
            || self.write_offset < self.write_buffer.len()
            || matches!(
                self.transfer.as_ref(),
                Some(ClipboardTransfer::Write {
                    phase: WritePhase::SendingChunks,
                    ..
                })
            )
    }

    /// Start one authenticated clipboard read. Completion is retrieved with
    /// take_clipboard_result(); all socket progress remains readiness-driven.
    pub(crate) fn start_clipboard_read(&mut self) -> Result<(), String> {
        self.ensure_transfer_available()?;
        let request_id = next_request_id()?;
        let token = self
            .token
            .ok_or_else(|| "CVB master IPC session has no authentication token".to_string())?;
        self.write_buffer = encode_frame(clipboard_ipc::CLIPBOARD_READ, request_id, &token)?;
        self.write_offset = 0;
        self.transfer = Some(ClipboardTransfer::Read {
            request_id,
            deadline: Instant::now() + Duration::from_secs(clipboard_ipc::TRANSFER_TIMEOUT_SECS),
            metadata_received: false,
            assembler: None,
        });
        Ok(())
    }

    /// Start one authenticated clipboard write without constructing a second
    /// full-size framed copy. At most one bounded chunk frame is queued.
    /// The intent byte declares whether this publication is an automatic
    /// capture or a deliberate user action; the service admits them under
    /// different policies.
    pub(crate) fn start_clipboard_write(
        &mut self,
        bytes: Vec<u8>,
        intent: clipboard_ipc::PublicationIntent,
    ) -> Result<(), String> {
        self.ensure_transfer_available()?;
        if bytes.len() > clipboard_ipc::MAX_TRANSFER_SIZE {
            return Err("clipboard transfer exceeds maximum size".into());
        }
        let request_id = next_request_id()?;
        let token = self
            .token
            .ok_or_else(|| "CVB master IPC session has no authentication token".to_string())?;
        let length = u32::try_from(bytes.len())
            .map_err(|_| "clipboard transfer length exceeds protocol range".to_string())?;
        let mut payload = Vec::with_capacity(TOKEN_SIZE + 5);
        payload.extend_from_slice(&token);
        payload.extend_from_slice(&length.to_be_bytes());
        payload.push(intent.wire());
        self.write_buffer =
            encode_frame(clipboard_ipc::CLIPBOARD_WRITE_BEGIN, request_id, &payload)?;
        self.write_offset = 0;
        self.transfer = Some(ClipboardTransfer::Write {
            request_id,
            deadline: Instant::now() + Duration::from_secs(clipboard_ipc::TRANSFER_TIMEOUT_SECS),
            bytes,
            offset: 0,
            next_index: 0,
            phase: WritePhase::BeginQueued,
        });
        Ok(())
    }

    /// Request a conditional, service-owned recovery. This operation never
    /// blocks the PTY and cannot race with another clipboard transfer.
    pub(crate) fn start_clipboard_restore(&mut self, digest: [u8; 32]) -> Result<(), String> {
        self.ensure_transfer_available()?;
        let request_id = next_request_id()?;
        let token = self
            .token
            .ok_or_else(|| "CVB master IPC session has no authentication token".to_string())?;
        let mut payload = Vec::with_capacity(TOKEN_SIZE + digest.len());
        payload.extend_from_slice(&token);
        payload.extend_from_slice(&digest);
        self.write_buffer = encode_frame(clipboard_ipc::CLIPBOARD_RESTORE, request_id, &payload)?;
        self.write_offset = 0;
        self.transfer = Some(ClipboardTransfer::Restore {
            request_id,
            deadline: Instant::now() + Duration::from_secs(clipboard_ipc::TRANSFER_TIMEOUT_SECS),
        });
        Ok(())
    }

    /// Read the current text offer using the same authenticated service IPC
    /// protocol as the nonblocking proxy path.
    pub(crate) fn read_text_blocking(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.start_clipboard_read()?;
        match self.wait_for_clipboard_result()? {
            ClipboardResult::Read(bytes) => Ok(bytes),
            ClipboardResult::Write | ClipboardResult::Restore => {
                Err("unexpected clipboard result during read".into())
            }
        }
    }

    /// Publish text and wait for the native service's publication acknowledgement.
    pub(crate) fn write_text_blocking(
        &mut self,
        bytes: Vec<u8>,
        intent: clipboard_ipc::PublicationIntent,
    ) -> Result<(), String> {
        self.start_clipboard_write(bytes, intent)?;
        match self.wait_for_clipboard_result()? {
            ClipboardResult::Write => Ok(()),
            ClipboardResult::Read(_) | ClipboardResult::Restore => {
                Err("unexpected clipboard result during write".into())
            }
        }
    }

    fn wait_for_clipboard_result(&mut self) -> Result<ClipboardResult, String> {
        loop {
            if let Some(result) = self.take_clipboard_result() {
                return result;
            }
            self.wait_for_io()?;
        }
    }

    pub(crate) fn take_clipboard_result(&mut self) -> Option<Result<ClipboardResult, String>> {
        self.clipboard_result.take()
    }

    fn ensure_transfer_available(&self) -> Result<(), String> {
        if self.state != ConnectionState::Registered {
            return Err("CVB master IPC session is not registered".into());
        }
        if self.transfer.is_some() || self.clipboard_result.is_some() {
            return Err("a clipboard transfer is already active or awaiting collection".into());
        }
        if self.write_offset < self.write_buffer.len() {
            return Err("CVB master IPC has pending registration output".into());
        }
        Ok(())
    }

    fn prepare_next_write_frame(&mut self) -> Result<(), String> {
        let next = match self.transfer.as_mut() {
            Some(ClipboardTransfer::Write {
                request_id,
                bytes,
                offset,
                next_index,
                phase,
                ..
            }) if matches!(phase, WritePhase::SendingChunks) => {
                let end = offset
                    .saturating_add(clipboard_ipc::MAX_CHUNK_SIZE)
                    .min(bytes.len());
                let mut payload = Vec::with_capacity(4 + end - *offset);
                payload.extend_from_slice(&next_index.to_be_bytes());
                payload.extend_from_slice(&bytes[*offset..end]);
                *phase = WritePhase::ChunkQueued { end_offset: end };
                Some((*request_id, payload))
            }
            _ => None,
        };

        if let Some((request_id, payload)) = next {
            self.write_buffer =
                encode_frame(clipboard_ipc::CLIPBOARD_WRITE_CHUNK, request_id, &payload)?;
            self.write_offset = 0;
        }
        Ok(())
    }

    fn mark_write_frame_sent(&mut self) {
        if let Some(ClipboardTransfer::Write {
            bytes,
            offset,
            next_index,
            phase,
            ..
        }) = self.transfer.as_mut()
        {
            match phase {
                WritePhase::BeginQueued => {
                    *phase = if bytes.is_empty() {
                        WritePhase::AwaitingResponse
                    } else {
                        WritePhase::SendingChunks
                    };
                }
                WritePhase::ChunkQueued { end_offset } => {
                    *offset = *end_offset;
                    *next_index = (*next_index).saturating_add(1);
                    *phase = if *offset == bytes.len() {
                        WritePhase::AwaitingResponse
                    } else {
                        WritePhase::SendingChunks
                    };
                }
                WritePhase::SendingChunks | WritePhase::AwaitingResponse => {}
            }
        }
    }

    fn accept_clipboard_response(&mut self, frame: Frame) -> Result<(), String> {
        let transfer = self.transfer.take().ok_or_else(|| {
            "CVB master IPC received an unsolicited clipboard response".to_string()
        })?;

        match transfer {
            ClipboardTransfer::Restore { request_id, .. } => {
                if frame.operation != clipboard_ipc::CLIPBOARD_RESTORE | RESPONSE_BIT {
                    return Err("CVB clipboard restore response operation mismatch".into());
                }
                if frame.request_id != request_id {
                    return Err("CVB clipboard restore response request ID mismatch".into());
                }
                if frame.payload.len() != 2 {
                    return Err("CVB clipboard restore response is malformed".into());
                }
                let status = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                self.clipboard_result = Some(if status == clipboard_ipc::STATUS_OK {
                    Ok(ClipboardResult::Restore)
                } else {
                    Err(clipboard_status_error(status))
                });
            }
            ClipboardTransfer::Read {
                request_id,
                deadline,
                metadata_received,
                mut assembler,
            } => {
                if frame.operation != clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT {
                    return Err("CVB clipboard read response operation mismatch".into());
                }
                if frame.request_id != request_id {
                    return Err("CVB clipboard read response request ID mismatch".into());
                }

                if !metadata_received {
                    if frame.payload.len() == 2 {
                        let status = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                        self.clipboard_result = Some(Err(clipboard_status_error(status)));
                        return Ok(());
                    }
                    let metadata = ReadMetadata::decode(&frame.payload)?;
                    if metadata.status != clipboard_ipc::STATUS_OK {
                        self.clipboard_result = Some(Err(clipboard_status_error(metadata.status)));
                    } else {
                        match metadata.length {
                            None => {
                                self.clipboard_result = Some(Ok(ClipboardResult::Read(None)));
                            }
                            Some(0) => {
                                self.clipboard_result =
                                    Some(Ok(ClipboardResult::Read(Some(Vec::new()))));
                            }
                            Some(length) => {
                                assembler = Some(ChunkAssembler::new(length)?);
                                self.transfer = Some(ClipboardTransfer::Read {
                                    request_id,
                                    deadline,
                                    metadata_received: true,
                                    assembler,
                                });
                            }
                        }
                    }
                    return Ok(());
                }

                if frame.payload.len() <= 4 {
                    return Err("CVB clipboard read chunk is empty or truncated".into());
                }
                let index = u32::from_be_bytes(
                    frame.payload[..4]
                        .try_into()
                        .map_err(|_| "CVB clipboard read chunk index is invalid".to_string())?,
                );
                let mut assembler = assembler
                    .ok_or_else(|| "CVB clipboard read metadata is missing".to_string())?;
                assembler.push(index, &frame.payload[4..])?;
                if assembler.remaining() == 0 {
                    self.clipboard_result =
                        Some(Ok(ClipboardResult::Read(Some(assembler.finish()?))));
                } else {
                    self.transfer = Some(ClipboardTransfer::Read {
                        request_id,
                        deadline,
                        metadata_received: true,
                        assembler: Some(assembler),
                    });
                }
            }
            ClipboardTransfer::Write {
                request_id,
                deadline: _,
                bytes: _,
                offset,
                next_index: _,
                phase,
            } => {
                if !matches!(phase, WritePhase::AwaitingResponse) {
                    return Err(
                        "CVB clipboard write acknowledgement arrived before upload completion"
                            .into(),
                    );
                }
                if frame.operation != clipboard_ipc::CLIPBOARD_WRITE_BEGIN | RESPONSE_BIT {
                    return Err("CVB clipboard write response operation mismatch".into());
                }
                if frame.request_id != request_id {
                    return Err("CVB clipboard write response request ID mismatch".into());
                }
                if offset > clipboard_ipc::MAX_TRANSFER_SIZE || frame.payload.len() != 2 {
                    return Err("CVB clipboard write status response is malformed".into());
                }
                let status = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                self.clipboard_result = Some(if status == clipboard_ipc::STATUS_OK {
                    Ok(ClipboardResult::Write)
                } else {
                    Err(clipboard_status_error(status))
                });
            }
        }
        Ok(())
    }

    /// Absolute deadline for the current connect or registration stage.
    pub(crate) fn deadline(&self) -> Instant {
        match self.transfer.as_ref() {
            Some(ClipboardTransfer::Read { deadline, .. })
            | Some(ClipboardTransfer::Write { deadline, .. })
            | Some(ClipboardTransfer::Restore { deadline, .. }) => *deadline,
            None => self.deadline,
        }
    }

    pub(crate) fn has_clipboard_transfer(&self) -> bool {
        self.transfer.is_some()
    }

    /// Expire the current attempt. The caller should drop this client and retry.
    pub(crate) fn check_deadline(&self, now: Instant) -> Result<(), String> {
        if now >= self.deadline && self.state != ConnectionState::Registered {
            return Err(match self.state {
                ConnectionState::Connecting => "CVB master IPC connection timed out".into(),
                ConnectionState::Registering => "CVB master IPC registration timed out".into(),
                ConnectionState::Registered => unreachable!(),
            });
        }
        if self
            .transfer
            .as_ref()
            .is_some_and(|transfer| match transfer {
                ClipboardTransfer::Read { deadline, .. }
                | ClipboardTransfer::Write { deadline, .. }
                | ClipboardTransfer::Restore { deadline, .. } => now >= *deadline,
            })
        {
            return Err("CVB clipboard transfer timed out".into());
        }
        Ok(())
    }

    /// Wait for socket readiness and advance the same state machine used by
    /// the PTY poll loop. This is reserved for one-shot CLI operations outside
    /// an interactive session; the proxy itself remains fully nonblocking.
    fn wait_for_io(&mut self) -> Result<(), String> {
        let now = Instant::now();
        self.check_deadline(now)?;

        let mut descriptor = libc::pollfd {
            fd: self.fd(),
            events: libc::POLLIN | if self.wants_write() { libc::POLLOUT } else { 0 },
            revents: 0,
        };
        let remaining = self.deadline().saturating_duration_since(now);
        let timeout = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(format!("CVB master IPC poll failed: {error}"));
        }
        if ready == 0 {
            return self.check_deadline(Instant::now());
        }

        let events = descriptor.revents;
        if events & libc::POLLNVAL != 0 {
            return Err("CVB master IPC socket became invalid".into());
        }
        if events & libc::POLLOUT != 0 {
            self.on_writable(Instant::now())?;
        }
        if events & libc::POLLIN != 0 {
            self.on_readable(Instant::now())?;
        } else if events & (libc::POLLERR | libc::POLLHUP) != 0 {
            if self.state == ConnectionState::Connecting {
                self.on_writable(Instant::now())?;
            } else {
                self.on_readable(Instant::now())?;
            }
        }
        Ok(())
    }

    /// Advance connect completion and pending bytes after POLLOUT.
    pub(crate) fn on_writable(&mut self, now: Instant) -> Result<(), String> {
        self.check_deadline(now)?;
        if self.state == ConnectionState::Connecting {
            self.finish_connect()?;
        }
        if self.write_buffer.is_empty() {
            self.prepare_next_write_frame()?;
        }
        self.flush_write()
    }

    /// Read available bytes after POLLIN and advance registration if complete.
    pub(crate) fn on_readable(&mut self, now: Instant) -> Result<(), String> {
        self.check_deadline(now)?;
        if self.state == ConnectionState::Connecting {
            self.finish_connect()?;
        }

        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("CVB master IPC connection closed by service".into()),
                Ok(count) => {
                    self.read_buffer.extend_from_slice(&chunk[..count]);
                    if self.read_buffer.len() > HEADER_SIZE + MAX_FRAME_SIZE {
                        return Err("CVB master IPC response exceeds 64 KiB".into());
                    }
                    while let Some(frame) = decode_frame(&mut self.read_buffer)? {
                        if self.state == ConnectionState::Registering {
                            self.accept_registration(frame)?;
                            if !self.read_buffer.is_empty() {
                                return Err(
                                    "CVB master IPC received unexpected data after registration"
                                        .into(),
                                );
                            }
                        } else if self.state == ConnectionState::Registered {
                            self.accept_clipboard_response(frame)?;
                        } else {
                            return Err(
                                "CVB master IPC received a response before connection completion"
                                    .into(),
                            );
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => {
                    return Err(format!("CVB master IPC response read failed: {error}"));
                }
            }
        }
    }

    fn finish_connect(&mut self) -> Result<(), String> {
        let mut socket_error: libc::c_int = 0;
        loop {
            let mut length = std::mem::size_of_val(&socket_error) as libc::socklen_t;
            let result = unsafe {
                libc::getsockopt(
                    self.stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut socket_error as *mut libc::c_int).cast::<libc::c_void>(),
                    &mut length,
                )
            };
            if result == 0 {
                break;
            }

            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("cannot verify CVB master IPC connection: {error}"));
        }
        if socket_error != 0 {
            return Err(format!(
                "CVB master service connection failed: {}",
                io::Error::from_raw_os_error(socket_error)
            ));
        }

        self.begin_registration()
    }

    fn begin_registration(&mut self) -> Result<(), String> {
        self.state = ConnectionState::Registering;
        self.deadline = Instant::now() + REGISTER_TIMEOUT;
        self.write_buffer = encode_frame(REGISTER, self.request_id, &[])?;
        self.write_offset = 0;
        Ok(())
    }

    fn flush_write(&mut self) -> Result<(), String> {
        let complete = write_pending(&mut self.stream, &self.write_buffer, &mut self.write_offset)
            .map_err(|error| format!("CVB master IPC request write failed: {error}"))?;

        if complete {
            self.write_buffer.clear();
            self.write_offset = 0;
            self.mark_write_frame_sent();
        }
        Ok(())
    }

    fn accept_registration(&mut self, response: Frame) -> Result<(), String> {
        if self.state != ConnectionState::Registering {
            return Err("CVB master IPC received a response outside registration".into());
        }
        if response.operation != REGISTER | RESPONSE_BIT {
            return Err("CVB master IPC registration response operation mismatch".into());
        }
        if response.request_id != self.request_id {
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
        if token.iter().all(|byte| *byte == 0) {
            return Err("CVB master returned an invalid empty authentication token".into());
        }

        self.session_id = Some(session_id);
        self.token = Some(token);
        self.state = ConnectionState::Registered;
        Ok(())
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        if let Some(token) = self.token.as_mut() {
            token.fill(0);
        }
    }
}

/// Capped exponential retry delay with bounded jitter. Reset after a successful
/// registration; callers own the retry timer and stop it when the proxy exits.
#[derive(Debug, Default)]
pub(crate) struct ReconnectBackoff {
    failures: u32,
}

impl ReconnectBackoff {
    pub(crate) fn next_delay(&mut self) -> Duration {
        let shift = self.failures.min(16);
        self.failures = self.failures.saturating_add(1);
        let base_ms = RECONNECT_INITIAL
            .as_millis()
            .saturating_mul(1u128 << shift)
            .min(RECONNECT_MAX.as_millis()) as u64;

        let random = NEXT_JITTER
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(
                    value
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407)
                        .wrapping_add(std::process::id() as u64),
                )
            })
            .unwrap_or(0);
        let spread = base_ms * RECONNECT_JITTER_PERCENT / 100;
        let offset = if spread == 0 {
            0
        } else {
            random % (spread * 2 + 1)
        };
        let jittered = base_ms.saturating_sub(spread).saturating_add(offset);
        Duration::from_millis(jittered.min(RECONNECT_MAX.as_millis() as u64))
    }

    pub(crate) fn reset(&mut self) {
        self.failures = 0;
    }

    #[cfg(test)]
    fn failures(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PING: u16 = 3;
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
        let mut header = [0u8; HEADER_SIZE];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(&header[..4], MAGIC);
        let length = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;
        assert!(length <= MAX_FRAME_SIZE);
        let mut payload = vec![0; length];
        stream.read_exact(&mut payload).unwrap();
        Frame {
            operation: u16::from_be_bytes(header[6..8].try_into().unwrap()),
            request_id: u64::from_be_bytes(header[8..16].try_into().unwrap()),
            payload,
        }
    }

    fn registration_frame(request_id: u64, session_id: u64) -> Vec<u8> {
        let mut payload = [0u8; REGISTER_RESPONSE_SIZE];
        payload[0..2].copy_from_slice(&STATUS_OK.to_be_bytes());
        payload[2..4].copy_from_slice(&VERSION.to_be_bytes());
        payload[4..12].copy_from_slice(&session_id.to_be_bytes());
        payload[12..44].copy_from_slice(&[0x5a; TOKEN_SIZE]);
        encode_frame(REGISTER | RESPONSE_BIT, request_id, &payload).unwrap()
    }

    fn drive_until_registered(client: &mut SessionClient) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while client.state() != ConnectionState::Registered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("test client did not register before deadline".into());
            }
            let mut descriptor = libc::pollfd {
                fd: client.fd(),
                events: libc::POLLIN
                    | if client.wants_write() {
                        libc::POLLOUT
                    } else {
                        0
                    },
                revents: 0,
            };
            let timeout = remaining.as_millis().min(i32::MAX as u128) as i32;
            let result = unsafe { libc::poll(&mut descriptor, 1, timeout) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.to_string());
            }
            if result == 0 {
                continue;
            }
            if descriptor.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                if descriptor.revents & libc::POLLIN == 0 {
                    return Err("test socket closed before registration".into());
                }
            }
            if descriptor.revents & libc::POLLOUT != 0 {
                client.on_writable(Instant::now())?;
            }
            if descriptor.revents & libc::POLLIN != 0 {
                client.on_readable(Instant::now())?;
            }
        }
        Ok(())
    }

    fn client_in_state_with_expired_deadline(state: ConnectionState) -> SessionClient {
        let (stream, _peer) = UnixStream::pair().unwrap();
        SessionClient {
            stream,
            state,
            deadline: Instant::now() - Duration::from_millis(1),
            request_id: 1,
            write_buffer: Vec::new(),
            write_offset: 0,
            read_buffer: Vec::new(),
            session_id: None,
            token: None,
            transfer: None,
            clipboard_result: None,
        }
    }

    #[test]
    fn connecting_deadline_expires_without_registering() {
        let client = client_in_state_with_expired_deadline(ConnectionState::Connecting);

        let mut client = client;
        let error = client.on_writable(Instant::now()).unwrap_err();

        assert_eq!(error, "CVB master IPC connection timed out");
        assert_eq!(client.state(), ConnectionState::Connecting);
        assert_eq!(client.session_id(), None);
    }

    #[test]
    fn registration_deadline_expires_without_registering() {
        let client = client_in_state_with_expired_deadline(ConnectionState::Registering);

        let mut client = client;
        let error = client.on_readable(Instant::now()).unwrap_err();

        assert_eq!(error, "CVB master IPC registration timed out");
        assert_eq!(client.state(), ConnectionState::Registering);
        assert_eq!(client.session_id(), None);
    }

    #[test]
    fn frame_encoding_matches_service_wire_layout() {
        let encoded = encode_frame(REGISTER, 0x0102_0304_0506_0708, &[]).unwrap();
        assert_eq!(&encoded[0..4], b"CVBI");
        assert_eq!(&encoded[4..6], &1u16.to_be_bytes());
        assert_eq!(&encoded[6..8], &REGISTER.to_be_bytes());
        assert_eq!(&encoded[8..16], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&encoded[16..20], &0u32.to_be_bytes());
    }

    #[test]
    fn frame_encoding_rejects_oversized_payload() {
        assert!(encode_frame(REGISTER, 1, &vec![0; MAX_FRAME_SIZE + 1]).is_err());
    }

    #[test]
    fn decoder_retains_fragmented_header_and_payload() {
        let frame = registration_frame(9, 42);
        let mut buffer = Vec::new();

        for fragment in frame.chunks(3) {
            buffer.extend_from_slice(fragment);
            let decoded = decode_frame(&mut buffer).unwrap();
            if buffer.is_empty() {
                assert_eq!(decoded.unwrap().request_id, 9);
            } else {
                assert!(decoded.is_none());
            }
        }
    }

    #[test]
    fn decoder_rejects_bad_magic_unsupported_version_and_oversized_length() {
        let mut bad_magic = encode_frame(REGISTER | RESPONSE_BIT, 1, &[]).unwrap();
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(decode_frame(&mut bad_magic).is_err());

        let mut bad_version = encode_frame(REGISTER | RESPONSE_BIT, 1, &[]).unwrap();
        bad_version[4..6].copy_from_slice(&(VERSION + 1).to_be_bytes());
        assert!(decode_frame(&mut bad_version).is_err());

        let mut oversized = encode_frame(REGISTER | RESPONSE_BIT, 1, &[]).unwrap();
        oversized[16..20].copy_from_slice(&((MAX_FRAME_SIZE + 1) as u32).to_be_bytes());
        assert!(decode_frame(&mut oversized).is_err());
    }

    #[test]
    fn nonblocking_registration_handles_fragmented_response() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            assert_eq!(request.operation, REGISTER);
            assert!(request.payload.is_empty());
            let response = registration_frame(request.request_id, 42);
            for fragment in response.chunks(5) {
                stream.write_all(fragment).unwrap();
                thread::sleep(Duration::from_millis(1));
            }
            // Hold the connection open until the client is done: the
            // client must not observe the server's close while it is still
            // reading the fragmented registration response.
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
        });

        let mut client = SessionClient::connect_at(&path).unwrap();
        drive_until_registered(&mut client).unwrap();
        assert_eq!(client.state(), ConnectionState::Registered);
        assert_eq!(client.session_id(), Some(42));

        drop(client);
        server.join().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn blocking_registration_uses_the_shared_session_state_machine() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            assert_eq!(request.operation, REGISTER);
            stream
                .write_all(&registration_frame(request.request_id, 42))
                .unwrap();
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
        });

        let mut client = SessionClient::connect_at(&path).unwrap();
        client.finish_registration_blocking().unwrap();
        assert_eq!(client.state(), ConnectionState::Registered);
        assert_eq!(client.session_id(), Some(42));

        drop(client);
        server.join().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn blocking_clipboard_helpers_read_and_write_through_authenticated_ipc() {
        let (mut client, mut peer) = registered_client_pair();
        let expected_read = b"previous clipboard offer".to_vec();
        let expected_write = b"new clipboard publication".to_vec();
        let server_read = expected_read.clone();
        let server_write = expected_write.clone();
        let server = thread::spawn(move || {
            let read = read_request(&mut peer);
            assert_eq!(read.operation, clipboard_ipc::CLIPBOARD_READ);
            assert_eq!(read.payload, vec![0x5a; TOKEN_SIZE]);

            let metadata = ReadMetadata {
                status: clipboard_ipc::STATUS_OK,
                length: Some(server_read.len()),
            }
            .encode()
            .unwrap();
            peer.write_all(
                &encode_frame(
                    clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT,
                    read.request_id,
                    &metadata,
                )
                .unwrap(),
            )
            .unwrap();

            let mut chunk = Vec::with_capacity(4 + server_read.len());
            chunk.extend_from_slice(&0u32.to_be_bytes());
            chunk.extend_from_slice(&server_read);
            peer.write_all(
                &encode_frame(
                    clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT,
                    read.request_id,
                    &chunk,
                )
                .unwrap(),
            )
            .unwrap();

            let begin = read_request(&mut peer);
            assert_eq!(begin.operation, clipboard_ipc::CLIPBOARD_WRITE_BEGIN);
            assert_eq!(&begin.payload[..TOKEN_SIZE], &[0x5a; TOKEN_SIZE]);
            assert_eq!(
                u32::from_be_bytes(
                    begin.payload[TOKEN_SIZE..TOKEN_SIZE + 4].try_into().unwrap()
                ) as usize,
                server_write.len()
            );
            assert_eq!(
                clipboard_ipc::PublicationIntent::from_wire(begin.payload[TOKEN_SIZE + 4]),
                Some(clipboard_ipc::PublicationIntent::Explicit)
            );

            let write_chunk = read_request(&mut peer);
            assert_eq!(write_chunk.operation, clipboard_ipc::CLIPBOARD_WRITE_CHUNK);
            assert_eq!(write_chunk.request_id, begin.request_id);
            assert_eq!(&write_chunk.payload[..4], &0u32.to_be_bytes());
            assert_eq!(&write_chunk.payload[4..], server_write.as_slice());

            peer.write_all(
                &encode_frame(
                    clipboard_ipc::CLIPBOARD_WRITE_BEGIN | RESPONSE_BIT,
                    begin.request_id,
                    &clipboard_ipc::STATUS_OK.to_be_bytes(),
                )
                .unwrap(),
            )
            .unwrap();
            let mut byte = [0u8; 1];
            let _ = peer.read(&mut byte);
        });

        assert_eq!(client.read_text_blocking().unwrap(), Some(expected_read));
        client
            .write_text_blocking(expected_write, clipboard_ipc::PublicationIntent::Explicit)
            .unwrap();

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn registered_client_rejects_unsolicited_server_data() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        // A complete garbage frame, not a single byte: a lone byte below the
        // frame header size is buffered without invalidating the connection,
        // so the rejection must be observed from real frame decoding.
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            assert_eq!(request.operation, REGISTER);
            stream
                .write_all(&registration_frame(request.request_id, 42))
                .unwrap();
            thread::sleep(Duration::from_millis(20));
            stream.write_all(&[0x5a; 32]).unwrap();
        });

        let mut client = SessionClient::connect_at(&path).unwrap();
        let registration = drive_until_registered(&mut client);
        server.join().unwrap();

        // The garbage may land in the same read as the registration frame
        // (rejected during registration) or afterwards (rejected by frame
        // decoding). Both orderings must invalidate the connection.
        let rejected = if registration.is_ok() {
            assert_eq!(client.state(), ConnectionState::Registered);
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut rejected = false;
            while Instant::now() < deadline {
                if client.on_readable(Instant::now()).is_err() {
                    rejected = true;
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            rejected
        } else {
            true
        };

        assert!(
            rejected,
            "unsolicited bytes after registration must invalidate the connection"
        );

        drop(client);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn registration_rejects_zero_session_id_and_empty_token() {
        for (session_id, empty_token) in [(0, false), (7, true)] {
            let path = socket_path();
            let listener = UnixListener::bind(&path).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let mut response = registration_frame(request.request_id, session_id);
                if empty_token {
                    response[HEADER_SIZE + 12..HEADER_SIZE + 44].fill(0);
                }
                stream.write_all(&response).unwrap();
            });

            let mut client = SessionClient::connect_at(&path).unwrap();
            assert!(drive_until_registered(&mut client).is_err());
            assert_ne!(client.state(), ConnectionState::Registered);
            server.join().unwrap();
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn registration_rejects_mismatched_operation_request_id_status_and_length() {
        for corruption in 0..4 {
            let path = socket_path();
            let listener = UnixListener::bind(&path).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                assert_eq!(request.operation, REGISTER);

                let mut response = registration_frame(request.request_id, 42);
                match corruption {
                    0 => response[6..8].copy_from_slice(&(PING | RESPONSE_BIT).to_be_bytes()),
                    1 => response[8..16].copy_from_slice(&u64::MAX.to_be_bytes()),
                    2 => response[HEADER_SIZE..HEADER_SIZE + 2]
                        .copy_from_slice(&STATUS_INVALID_TOKEN.to_be_bytes()),
                    3 => response[16..20].copy_from_slice(&43u32.to_be_bytes()),
                    _ => unreachable!(),
                }
                stream.write_all(&response).unwrap();
            });

            let mut client = SessionClient::connect_at(&path).unwrap();
            assert!(
                drive_until_registered(&mut client).is_err(),
                "corrupted registration response {corruption} must be rejected"
            );
            assert_ne!(client.state(), ConnectionState::Registered);
            server.join().unwrap();
            fs::remove_file(path).unwrap();
        }
    }

    fn registered_client_pair() -> (SessionClient, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        (
            SessionClient {
                stream,
                state: ConnectionState::Registered,
                deadline: Instant::now() + Duration::from_secs(30),
                request_id: 1,
                write_buffer: Vec::new(),
                write_offset: 0,
                read_buffer: Vec::new(),
                session_id: Some(7),
                token: Some([0x5a; TOKEN_SIZE]),
                transfer: None,
                clipboard_result: None,
            },
            peer,
        )
    }

    #[test]
    fn clipboard_write_streams_authenticated_ordered_bounded_chunks() {
        let (mut client, mut peer) = registered_client_pair();
        let bytes = vec![0x37; clipboard_ipc::MAX_CHUNK_SIZE + 1];
        client
            .start_clipboard_write(bytes, clipboard_ipc::PublicationIntent::Automatic)
            .unwrap();

        while client.wants_write() {
            client.on_writable(Instant::now()).unwrap();
        }

        let begin = read_request(&mut peer);
        assert_eq!(begin.operation, clipboard_ipc::CLIPBOARD_WRITE_BEGIN);
        assert_eq!(&begin.payload[..TOKEN_SIZE], &[0x5a; TOKEN_SIZE]);
        assert_eq!(
            u32::from_be_bytes(
                begin.payload[TOKEN_SIZE..TOKEN_SIZE + 4].try_into().unwrap()
            ) as usize,
            clipboard_ipc::MAX_CHUNK_SIZE + 1
        );
        assert_eq!(
            clipboard_ipc::PublicationIntent::from_wire(begin.payload[TOKEN_SIZE + 4]),
            Some(clipboard_ipc::PublicationIntent::Automatic)
        );

        let first = read_request(&mut peer);
        assert_eq!(first.operation, clipboard_ipc::CLIPBOARD_WRITE_CHUNK);
        assert_eq!(first.request_id, begin.request_id);
        assert_eq!(
            u32::from_be_bytes(first.payload[..4].try_into().unwrap()),
            0
        );
        assert_eq!(first.payload.len(), 4 + clipboard_ipc::MAX_CHUNK_SIZE);

        let second = read_request(&mut peer);
        assert_eq!(second.operation, clipboard_ipc::CLIPBOARD_WRITE_CHUNK);
        assert_eq!(second.request_id, begin.request_id);
        assert_eq!(
            u32::from_be_bytes(second.payload[..4].try_into().unwrap()),
            1
        );
        assert_eq!(&second.payload[4..], &[0x37]);

        peer.write_all(
            &encode_frame(
                clipboard_ipc::CLIPBOARD_WRITE_BEGIN | RESPONSE_BIT,
                begin.request_id,
                &clipboard_ipc::STATUS_OK.to_be_bytes(),
            )
            .unwrap(),
        )
        .unwrap();
        client.on_readable(Instant::now()).unwrap();
        assert_eq!(
            client.take_clipboard_result(),
            Some(Ok(ClipboardResult::Write))
        );
        assert!(!client.has_clipboard_transfer());
    }

    #[test]
    fn clipboard_restore_is_authenticated_and_nonblocking() {
        let (mut client, mut peer) = registered_client_pair();
        let digest = clipboard_ipc::report_digest(b"test report\n");
        client.start_clipboard_restore(digest).unwrap();
        assert!(client.has_clipboard_transfer());
        client.on_writable(Instant::now()).unwrap();

        let request = read_request(&mut peer);
        assert_eq!(request.operation, clipboard_ipc::CLIPBOARD_RESTORE);
        assert_eq!(&request.payload[..TOKEN_SIZE], &[0x5a; TOKEN_SIZE]);
        assert_eq!(&request.payload[TOKEN_SIZE..], &digest);

        peer.write_all(
            &encode_frame(
                clipboard_ipc::CLIPBOARD_RESTORE | RESPONSE_BIT,
                request.request_id,
                &clipboard_ipc::STATUS_OK.to_be_bytes(),
            )
            .unwrap(),
        )
        .unwrap();
        client.on_readable(Instant::now()).unwrap();
        assert_eq!(
            client.take_clipboard_result(),
            Some(Ok(ClipboardResult::Restore))
        );
        assert!(!client.has_clipboard_transfer());
    }

    #[test]
    fn clipboard_read_reassembles_multiple_response_frames() {
        let (mut client, mut peer) = registered_client_pair();
        client.start_clipboard_read().unwrap();
        client.on_writable(Instant::now()).unwrap();

        let request = read_request(&mut peer);
        assert_eq!(request.operation, clipboard_ipc::CLIPBOARD_READ);
        assert_eq!(request.payload, [0x5a; TOKEN_SIZE]);

        let metadata = ReadMetadata {
            status: clipboard_ipc::STATUS_OK,
            length: Some(5),
        }
        .encode()
        .unwrap();
        let mut chunk = 0u32.to_be_bytes().to_vec();
        chunk.extend_from_slice(b"hello");
        peer.write_all(
            &encode_frame(
                clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT,
                request.request_id,
                &metadata,
            )
            .unwrap(),
        )
        .unwrap();
        peer.write_all(
            &encode_frame(
                clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT,
                request.request_id,
                &chunk,
            )
            .unwrap(),
        )
        .unwrap();

        client.on_readable(Instant::now()).unwrap();
        assert_eq!(
            client.take_clipboard_result(),
            Some(Ok(ClipboardResult::Read(Some(b"hello".to_vec()))))
        );
    }

    #[test]
    fn clipboard_read_preserves_absent_and_empty_offer_distinction() {
        for length in [None, Some(0)] {
            let (mut client, mut peer) = registered_client_pair();
            client.start_clipboard_read().unwrap();
            client.on_writable(Instant::now()).unwrap();
            let request = read_request(&mut peer);
            let metadata = ReadMetadata {
                status: clipboard_ipc::STATUS_OK,
                length,
            }
            .encode()
            .unwrap();
            peer.write_all(
                &encode_frame(
                    clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT,
                    request.request_id,
                    &metadata,
                )
                .unwrap(),
            )
            .unwrap();
            client.on_readable(Instant::now()).unwrap();
            let expected = match length {
                None => ClipboardResult::Read(None),
                Some(0) => ClipboardResult::Read(Some(Vec::new())),
                _ => unreachable!(),
            };
            assert_eq!(client.take_clipboard_result(), Some(Ok(expected)));
        }
    }

    #[test]
    fn clipboard_transfer_rejects_mismatched_request_ids_and_expires() {
        let (mut client, mut peer) = registered_client_pair();
        client.start_clipboard_read().unwrap();
        client.on_writable(Instant::now()).unwrap();
        let request = read_request(&mut peer);
        let metadata = ReadMetadata {
            status: clipboard_ipc::STATUS_OK,
            length: None,
        }
        .encode()
        .unwrap();
        peer.write_all(
            &encode_frame(
                clipboard_ipc::CLIPBOARD_READ | RESPONSE_BIT,
                request.request_id + 1,
                &metadata,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(client.on_readable(Instant::now()).is_err());

        let (mut client, _peer) = registered_client_pair();
        client.start_clipboard_read().unwrap();
        if let Some(ClipboardTransfer::Read { deadline, .. }) = client.transfer.as_mut() {
            *deadline = Instant::now() - Duration::from_millis(1);
        }
        assert_eq!(
            client.check_deadline(Instant::now()).unwrap_err(),
            "CVB clipboard transfer timed out"
        );
    }

    #[test]
    fn reconnect_backoff_is_capped_jittered_and_resettable() {
        let mut backoff = ReconnectBackoff::default();
        let mut delays = Vec::new();
        for _ in 0..16 {
            delays.push(backoff.next_delay());
        }
        assert_eq!(backoff.failures(), 16);
        assert!(
            delays
                .iter()
                .all(|delay| { *delay >= Duration::from_millis(200) && *delay <= RECONNECT_MAX })
        );
        assert!(delays[0] < delays[1]);
        let capped = backoff.next_delay();
        assert!(capped >= RECONNECT_MAX * 8 / 10 && capped <= RECONNECT_MAX);
        backoff.reset();
        assert_eq!(backoff.failures(), 0);
        assert!(backoff.next_delay() <= Duration::from_millis(300));
    }

    #[test]
    fn nonblocking_writer_preserves_offset_across_partial_write_and_would_block() {
        struct ScriptedWriter {
            output: Vec<u8>,
            calls: usize,
        }

        impl Write for ScriptedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                if self.calls == 2 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let count = bytes.len().min(3);
                self.output.extend_from_slice(&bytes[..count]);
                Ok(count)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let expected = b"fragmented request frame";
        let mut writer = ScriptedWriter {
            output: Vec::new(),
            calls: 0,
        };
        let mut offset = 0;

        assert!(!write_pending(&mut writer, expected, &mut offset).unwrap());
        assert_eq!(offset, 3);
        assert_eq!(writer.output, expected[..3]);
        assert!(write_pending(&mut writer, expected, &mut offset).unwrap());
        assert_eq!(offset, expected.len());
        assert_eq!(writer.output, expected);
    }

    #[test]
    fn master_socket_descriptor_is_close_on_exec() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
        });

        let client = SessionClient::connect_at(&path).unwrap();
        let flags = unsafe { libc::fcntl(client.fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "master IPC descriptor must not leak through exec"
        );

        drop(client);
        server.join().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn nonblocking_connect_reports_unavailable_service() {
        let path = socket_path();
        match SessionClient::connect_at(&path) {
            Err(_) => {}
            Ok(mut client) => assert!(drive_until_registered(&mut client).is_err()),
        }
    }
}
