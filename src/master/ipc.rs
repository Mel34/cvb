use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::clipboard_ipc as clipboard_protocol;
use crate::focus::PublicationGrant;

const MAGIC: &[u8; 4] = b"CVBI";
const VERSION: u16 = 1;
const HEADER_SIZE: usize = 20;
const MAX_FRAME_SIZE: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 64;
const READ_POLL_INTERVAL: Duration = Duration::from_millis(500);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

const REGISTER: u16 = 1;
const UNREGISTER: u16 = 2;
const PING: u16 = 3;
const RESPONSE_BIT: u16 = 0x8000;

const STATUS_OK: u16 = 0;
const STATUS_BAD_REQUEST: u16 = 1;
const STATUS_NOT_REGISTERED: u16 = 2;
const STATUS_INVALID_TOKEN: u16 = 3;
const STATUS_UNSUPPORTED: u16 = 4;

const TOKEN_SIZE: usize = 32;
const REGISTER_RESPONSE_SIZE: usize = 44;
const SOCKET_NAME: &str = "cvb.sock";
const LOCK_NAME: &str = "cvb.lock";

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

struct Session {
    id: u64,
    token: [u8; TOKEN_SIZE],
    peer_uid: u32,
    peer_pid: i32,
    /// Set when the session retires (disconnect, unregister or panic
    /// unwinding). Publication grants reference it so a queued clipboard
    /// write can never outlive its session.
    retired: Arc<AtomicBool>,
}

#[derive(Default)]
struct RegistryState {
    sessions: HashMap<u64, Session>,
    connections: HashMap<u64, u64>,
}

#[derive(Default)]
struct SessionRegistry {
    state: Mutex<RegistryState>,
}

enum Authentication {
    Authenticated,
    NotRegistered,
    InvalidToken,
}

pub(super) trait ClipboardOperations: Send + Sync {
    fn read_text(&self) -> Result<Option<Vec<u8>>, String>;
    /// Authorized publication. The grant bound at IPC admission is
    /// mandatory: there is no production path without authorization.
    fn write_text(&self, bytes: Vec<u8>, grant: PublicationGrant) -> Result<(), String>;
    fn restore_displaced(
        &self,
        _digest: [u8; 32],
        _grant: PublicationGrant,
    ) -> Result<(), String> {
        Err("clipboard recovery unsupported".into())
    }
    /// A registered session runs under this compositor socket.
    fn supply_endpoint(&self, _path: PathBuf) {}
}

/// Mints publication authorizations from the shared focus registry and the
/// registered session identity. Fail closed: without a usable registry, or
/// without current, uncontested focus evidence for the authenticated
/// session's process, no automatic publication is ever admitted.
struct PublicationAuthority {
    dir: Option<PathBuf>,
}

impl PublicationAuthority {
    /// Production: the registry resolved from the service environment.
    fn discover() -> Self {
        Self {
            dir: crate::focus::registry_dir(),
        }
    }

    /// Binds publication to a registered session and to the focus
    /// generation currently in evidence for that session's process.
    /// `None` denies publication.
    fn authorize(
        &self,
        session_id: u64,
        retired: Arc<AtomicBool>,
        pid: i32,
    ) -> Option<PublicationGrant> {
        let dir = self.dir.as_ref()?;
        if pid <= 0 {
            return None;
        }
        let epoch = crate::focus::PublicationEpoch::observe(dir, pid as u32)?;
        Some(PublicationGrant::new(
            session_id,
            retired,
            epoch,
            dir.clone(),
        ))
    }

    /// Fails closed: no registry, no publication authorization.
    #[cfg(test)]
    fn nowhere() -> Self {
        Self { dir: None }
    }

    /// A registry pinned explicitly; for tests.
    #[cfg(test)]
    fn at(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }
}

/// Largest `/proc/<pid>/environ` read when looking for a session's
/// compositor. Environments are normally a few KiB.
const MAX_ENVIRON_SIZE: u64 = 1024 * 1024;

/// The compositor socket named by a process environment: `WAYLAND_DISPLAY`
/// as an absolute path, or relative to that environment's `XDG_RUNTIME_DIR`.
fn wayland_endpoint_from_environ(environ: &[u8]) -> Option<PathBuf> {
    let mut display = None;
    let mut runtime = None;
    for entry in environ.split(|byte| *byte == 0) {
        if let Some(value) = entry.strip_prefix(b"WAYLAND_DISPLAY=") {
            display = Some(value);
        } else if let Some(value) = entry.strip_prefix(b"XDG_RUNTIME_DIR=") {
            runtime = Some(value);
        }
    }
    let display = display.filter(|value| !value.is_empty())?;
    let display = PathBuf::from(std::ffi::OsStr::from_bytes(display));
    if display.is_absolute() {
        return Some(display);
    }
    let runtime = PathBuf::from(std::ffi::OsStr::from_bytes(runtime?));
    if !runtime.is_absolute() || display.components().count() != 1 {
        return None;
    }
    Some(runtime.join(display))
}

/// Only a socket owned by the service's own user is ever used.
fn is_own_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() }
    })
}

/// The compositor socket the registered peer runs under, read from its own
/// environment. The pidfd check after the read rejects a PID that was reused
/// by another process after the peer exited.
fn session_wayland_endpoint(pid: i32, pidfd: std::os::fd::RawFd) -> Option<PathBuf> {
    let mut environ = Vec::new();
    File::open(format!("/proc/{pid}/environ"))
        .ok()?
        .take(MAX_ENVIRON_SIZE)
        .read_to_end(&mut environ)
        .ok()?;
    let mut descriptor = libc::pollfd {
        fd: pidfd,
        events: libc::POLLIN,
        revents: 0,
    };
    // A pidfd becomes readable once its process has exited.
    if unsafe { libc::poll(&mut descriptor, 1, 0) } != 0 {
        return None;
    }
    wayland_endpoint_from_environ(&environ).filter(|path| is_own_socket(path))
}

#[cfg(test)]
struct UnavailableClipboard;

#[cfg(test)]
impl ClipboardOperations for UnavailableClipboard {
    fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
        Err("clipboard owner is unavailable".into())
    }

    fn write_text(&self, _bytes: Vec<u8>, _grant: PublicationGrant) -> Result<(), String> {
        Err("clipboard owner is unavailable".into())
    }
}

impl SessionRegistry {
    fn register(
        &self,
        connection_id: u64,
        peer_uid: u32,
        peer_pid: i32,
    ) -> Result<(u64, [u8; TOKEN_SIZE]), String> {
        let token = random_token()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "session registry lock poisoned".to_string())?;

        if state.connections.contains_key(&connection_id) {
            return Err("connection already registered".into());
        }

        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        if id == u64::MAX {
            return Err("session identity space exhausted".into());
        }

        state.sessions.insert(
            id,
            Session {
                id,
                token,
                peer_uid,
                peer_pid,
                retired: Arc::new(AtomicBool::new(false)),
            },
        );
        state.connections.insert(connection_id, id);

        Ok((id, token))
    }

    /// The identity of the session on a connection: its registered id and
    /// the retirement flag that revokes outstanding publication grants.
    fn session_identity(
        &self,
        connection_id: u64,
    ) -> Result<(u64, Arc<AtomicBool>), String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "session registry lock poisoned".to_string())?;

        let Some(id) = state.connections.get(&connection_id) else {
            return Err("connection is not registered".into());
        };

        let session = state
            .sessions
            .get(id)
            .ok_or_else(|| "session registry indexes are inconsistent".to_string())?;

        Ok((session.id, Arc::clone(&session.retired)))
    }

    fn authenticate(
        &self,
        connection_id: u64,
        peer_uid: u32,
        peer_pid: i32,
        supplied: &[u8],
    ) -> Result<Authentication, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "session registry lock poisoned".to_string())?;

        let Some(id) = state.connections.get(&connection_id) else {
            return Ok(Authentication::NotRegistered);
        };

        let session = state
            .sessions
            .get(id)
            .ok_or_else(|| "session registry indexes are inconsistent".to_string())?;

        if session.peer_uid != peer_uid
            || session.peer_pid != peer_pid
            || !token_matches(&session.token, supplied)
        {
            return Ok(Authentication::InvalidToken);
        }

        Ok(Authentication::Authenticated)
    }

    fn has_connection(&self, connection_id: u64) -> Result<bool, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "session registry lock poisoned".to_string())?;
        Ok(state.connections.contains_key(&connection_id))
    }

    fn revoke(&self, connection_id: u64) -> Result<Option<u64>, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "session registry lock poisoned".to_string())?;

        let Some(id) = state.connections.remove(&connection_id) else {
            return Ok(None);
        };

        let session = state
            .sessions
            .remove(&id)
            .ok_or_else(|| "session registry indexes are inconsistent".to_string())?;

        // Retire the session's outstanding publication grants.
        session.retired.store(true, Ordering::Release);

        Ok(Some(session.id))
    }

    #[cfg(test)]
    fn session_count(&self) -> usize {
        self.state.lock().unwrap().sessions.len()
    }
}

struct Frame {
    operation: u16,
    request_id: u64,
    payload: Vec<u8>,
}

fn open_directory_at(parent: &File, name: &std::ffi::OsStr) -> Result<File, String> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| "directory component contains a NUL byte".to_string())?;

    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };

    if fd < 0 {
        return Err(format!(
            "cannot safely open directory component: {}",
            io::Error::last_os_error()
        ));
    }

    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_directory_path(path: &Path) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("directory path must be absolute".into());
    }

    let mut directory =
        File::open("/").map_err(|error| format!("cannot open filesystem root: {error}"))?;

    for component in path.components().skip(1) {
        match component {
            std::path::Component::Normal(name) => {
                directory = open_directory_at(&directory, name)?;
            }
            _ => return Err("directory path contains an invalid component".into()),
        }
    }

    Ok(directory)
}

fn create_private_directory_at(parent: &File, name: &std::ffi::OsStr) -> Result<File, String> {
    let component = CString::new(name.as_bytes())
        .map_err(|_| "directory component contains a NUL byte".to_string())?;

    let result = unsafe { libc::mkdirat(parent.as_raw_fd(), component.as_ptr(), 0o700) };

    if result != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(format!("cannot create service directory: {error}"));
        }
    }

    let directory = open_directory_at(parent, name)
        .map_err(|error| format!("cannot securely open service directory: {error}"))?;

    let metadata = directory
        .metadata()
        .map_err(|error| format!("cannot inspect service directory: {error}"))?;

    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err("service directory has invalid ownership or type".into());
    }

    if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
        return Err(format!(
            "cannot secure service directory: {}",
            io::Error::last_os_error()
        ));
    }

    let metadata = directory
        .metadata()
        .map_err(|error| format!("cannot verify service directory: {error}"))?;

    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err("service directory is not private".into());
    }

    Ok(directory)
}

fn descriptor_path(directory: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{}", directory.as_raw_fd(), name))
}

fn stat_at(directory: &File, name: &str) -> Result<Option<libc::stat>, String> {
    let name = CString::new(name).map_err(|_| "invalid directory entry name".to_string())?;
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::zeroed();

    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };

    if result != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(format!("cannot inspect service directory entry: {error}"));
    }

    Ok(Some(unsafe { metadata.assume_init() }))
}

fn socket_identity_at(directory: &File, name: &str) -> Result<(u64, u64), String> {
    let metadata =
        stat_at(directory, name)?.ok_or_else(|| "bound service socket disappeared".to_string())?;

    if metadata.st_mode & libc::S_IFMT != libc::S_IFSOCK
        || metadata.st_uid != unsafe { libc::geteuid() }
    {
        return Err("bound service socket has unexpected type or ownership".into());
    }

    Ok((metadata.st_dev as u64, metadata.st_ino as u64))
}

fn remove_stale_socket_at(directory: &File, name: &str) -> Result<(), String> {
    let Some(metadata) = stat_at(directory, name)? else {
        return Ok(());
    };

    if metadata.st_mode & libc::S_IFMT != libc::S_IFSOCK
        || metadata.st_uid != unsafe { libc::geteuid() }
    {
        return Err("refusing to remove an unexpected service socket entry".into());
    }

    let name = CString::new(name).map_err(|_| "invalid socket name".to_string())?;
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(format!(
            "cannot remove stale service socket: {}",
            io::Error::last_os_error()
        ));
    }

    Ok(())
}

fn remove_socket_if_identity_at(
    directory: &File,
    name: &str,
    expected: (u64, u64),
) -> Result<(), String> {
    let Some(metadata) = stat_at(directory, name)? else {
        return Ok(());
    };

    let actual = (metadata.st_dev as u64, metadata.st_ino as u64);
    if actual != expected
        || metadata.st_mode & libc::S_IFMT != libc::S_IFSOCK
        || metadata.st_uid != unsafe { libc::geteuid() }
    {
        return Ok(());
    }

    let name = CString::new(name).map_err(|_| "invalid socket name".to_string())?;
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::NotFound {
            return Err(format!("cannot remove CVB service socket: {error}"));
        }
    }

    Ok(())
}

fn open_service_directory(runtime: &Path) -> Result<File, String> {
    if !runtime.is_absolute() {
        return Err("XDG_RUNTIME_DIR must be an absolute path".into());
    }

    let runtime_directory = open_directory_path(&runtime)?;

    let metadata = runtime_directory
        .metadata()
        .map_err(|error| format!("cannot inspect runtime directory: {error}"))?;

    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("runtime directory has invalid ownership or type".into());
    }

    let cvb_directory =
        create_private_directory_at(&runtime_directory, std::ffi::OsStr::new("cvb"))?;
    let service_directory =
        create_private_directory_at(&cvb_directory, std::ffi::OsStr::new("service"))?;

    Ok(service_directory)
}

fn socket_location() -> Result<File, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())?;
    open_service_directory(&PathBuf::from(runtime))
}

fn acquire_instance_lock(directory: &File) -> Result<File, String> {
    let name = CString::new(LOCK_NAME).unwrap();
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600,
        )
    };

    if fd < 0 {
        return Err(format!(
            "cannot open service instance lock: {}",
            io::Error::last_os_error()
        ));
    }

    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect service instance lock: {error}"))?;

    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } || metadata.nlink() != 1
    {
        return Err("service instance lock has unsafe type or ownership".into());
    }

    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        return Err(format!(
            "cannot secure service instance lock: {}",
            io::Error::last_os_error()
        ));
    }

    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot verify service instance lock: {error}"))?;

    if metadata.mode() & 0o077 != 0 {
        return Err("service instance lock has unsafe permissions".into());
    }

    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };

    if result != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err("another CVB service instance is already running".into());
        }
        return Err(format!("cannot acquire service instance lock: {error}"));
    }

    verify_instance_lock_entry(directory, &file)?;

    Ok(file)
}

fn verify_instance_lock_entry(directory: &File, file: &File) -> Result<(), String> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect locked service instance file: {error}"))?;

    let entry = stat_at(directory, LOCK_NAME)?
        .ok_or_else(|| "service instance lock disappeared during acquisition".to_string())?;

    if entry.st_dev as u64 != metadata.dev()
        || entry.st_ino as u64 != metadata.ino()
        || entry.st_mode & libc::S_IFMT != libc::S_IFREG
        || entry.st_uid != unsafe { libc::geteuid() }
        || entry.st_nlink != 1
    {
        return Err("service instance lock entry changed during acquisition".into());
    }

    Ok(())
}

pub(super) struct Server {
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
    socket_identity: (u64, u64),
    service_directory: File,
    _lock: File,
}

impl Server {
    pub(super) fn start(clipboard: Arc<dyn ClipboardOperations>) -> Result<Self, String> {
        let service_directory = socket_location()?;
        let lock = acquire_instance_lock(&service_directory)?;

        remove_stale_socket_at(&service_directory, SOCKET_NAME)?;

        // /proc/self/fd anchors bind to the already-verified directory,
        // even if its pathname is subsequently replaced.
        let bind_path = descriptor_path(&service_directory, SOCKET_NAME);
        let listener = UnixListener::bind(&bind_path)
            .map_err(|error| format!("cannot bind CVB service socket: {error}"))?;

        fs::set_permissions(&bind_path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot secure CVB service socket: {error}"))?;

        listener
            .set_nonblocking(true)
            .map_err(|error| format!("cannot configure CVB service socket: {error}"))?;

        let identity = socket_identity_at(&service_directory, SOCKET_NAME)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);

        let thread = match thread::Builder::new()
            .name("cvb-ipc-listener".into())
            .spawn(move || {
                run_listener(
                    listener,
                    thread_shutdown,
                    clipboard,
                    Arc::new(PublicationAuthority::discover()),
                )
            })
        {
            Ok(thread) => thread,
            Err(error) => {
                let _ = remove_socket_if_identity_at(&service_directory, SOCKET_NAME, identity);
                return Err(format!("cannot start IPC listener: {error}"));
            }
        };

        super::logging::event("ipc_ready", "transport=unix version=1");

        Ok(Self {
            shutdown,
            thread: Some(thread),
            socket_identity: identity,
            service_directory,
            _lock: lock,
        })
    }

    pub(super) fn shutdown(mut self) -> Result<(), String> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), String> {
        self.shutdown.store(true, Ordering::Release);

        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| "IPC listener thread panicked".to_string())??;
        }

        remove_socket_if_identity_at(&self.service_directory, SOCKET_NAME, self.socket_identity)?;

        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            super::logging::event("ipc_shutdown_error", &error);
        }
    }
}

fn reserve_connection(active: &AtomicUsize) -> bool {
    let mut current = active.load(Ordering::Acquire);

    loop {
        if current >= MAX_CONNECTIONS {
            return false;
        }

        match active.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn run_listener(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
    clipboard: Arc<dyn ClipboardOperations>,
    authority: Arc<PublicationAuthority>,
) -> Result<(), String> {
    run_listener_with_services(
        listener,
        shutdown,
        Arc::new(SessionRegistry::default()),
        clipboard,
        authority,
    )
}

fn run_listener_with_services(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
    registry: Arc<SessionRegistry>,
    clipboard: Arc<dyn ClipboardOperations>,
    authority: Arc<PublicationAuthority>,
) -> Result<(), String> {
    let active = Arc::new(AtomicUsize::new(0));
    let active_transfers = Arc::new(AtomicUsize::new(0));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let mut accept_error = None;
    let mut worker_panicked = false;

    while !shutdown.load(Ordering::Acquire) {
        let mut index = 0;
        while index < workers.len() {
            if workers[index].is_finished() {
                let worker = workers.swap_remove(index);
                worker_panicked |= join_client_worker(worker, "execution");
            } else {
                index += 1;
            }
        }

        match listener.accept() {
            Ok((stream, _)) => {
                if !reserve_connection(&active) {
                    drop(stream);
                    continue;
                }

                let worker_active = Arc::clone(&active);
                let worker_shutdown = Arc::clone(&shutdown);
                let worker_registry = Arc::clone(&registry);
                let worker_clipboard = Arc::clone(&clipboard);
                let worker_transfers = Arc::clone(&active_transfers);
                let worker_authority = Arc::clone(&authority);
                let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);

                match thread::Builder::new()
                    .name("cvb-ipc-client".into())
                    .spawn(move || {
                        let _permit = ConnectionPermit(worker_active);
                        if let Err(error) = handle_client(
                            stream,
                            worker_shutdown,
                            worker_registry,
                            connection_id,
                            worker_clipboard,
                            worker_transfers,
                            worker_authority,
                        ) {
                            super::logging::event("ipc_client_closed", &error);
                        }
                    }) {
                    Ok(worker) => workers.push(worker),
                    Err(_) => {
                        active.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                accept_error = Some(format!("IPC accept failed: {error}"));
                shutdown.store(true, Ordering::Release);
                break;
            }
        }
    }

    for worker in workers {
        worker_panicked |= join_client_worker(worker, "shutdown");
    }

    match accept_error {
        Some(error) if worker_panicked => {
            Err(format!("{error}; one or more IPC client workers panicked"))
        }
        Some(error) => Err(error),
        None if worker_panicked => Err("one or more IPC client workers panicked".into()),
        None => Ok(()),
    }
}

fn join_client_worker(worker: JoinHandle<()>, phase: &str) -> bool {
    if worker.join().is_err() {
        super::logging::event(
            "ipc_client_worker_panicked",
            &format!("client worker panicked during {phase}"),
        );
        true
    } else {
        false
    }
}

struct ConnectionPermit(Arc<AtomicUsize>);

struct TransferPermit(Arc<AtomicUsize>);

impl Drop for TransferPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn reserve_transfer(active: &AtomicUsize) -> bool {
    let mut current = active.load(Ordering::Acquire);
    loop {
        if current >= clipboard_protocol::MAX_ACTIVE_TRANSFERS {
            return false;
        }
        match active.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

struct SessionRevocationGuard {
    registry: Arc<SessionRegistry>,
    connection_id: u64,
}

impl Drop for SessionRevocationGuard {
    fn drop(&mut self) {
        match self.registry.revoke(self.connection_id) {
            Ok(Some(id)) => {
                super::logging::event("session_revoked", &format!("session_id={id}"));
            }
            Ok(None) => {}
            Err(error) => {
                super::logging::event(
                    "session_revocation_error",
                    &format!("connection_id={} {error}", self.connection_id),
                );
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn peer_credentials(stream: &UnixStream) -> Result<(u32, i32), String> {
    let mut credentials = unsafe { std::mem::zeroed::<libc::ucred>() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;

    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };

    if result != 0 || length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(format!(
            "cannot verify IPC peer credentials: {}",
            io::Error::last_os_error()
        ));
    }

    Ok((credentials.uid, credentials.pid))
}

fn peer_pidfd(stream: &UnixStream) -> Result<OwnedFd, String> {
    let mut pidfd: libc::c_int = -1;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;

    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&mut pidfd as *mut libc::c_int).cast(),
            &mut length,
        )
    };

    if result != 0 {
        return Err(format!(
            "cannot obtain kernel-bound peer pidfd (Linux 6.5+ required): {}",
            io::Error::last_os_error()
        ));
    }

    if pidfd < 0 || length as usize != std::mem::size_of::<libc::c_int>() {
        if pidfd >= 0 {
            unsafe {
                libc::close(pidfd);
            }
        }
        return Err("kernel returned an invalid peer pidfd".into());
    }

    Ok(unsafe { OwnedFd::from_raw_fd(pidfd) })
}

fn peer_process_exited(pidfd: std::os::fd::RawFd) -> Result<bool, String> {
    loop {
        let mut descriptor = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };

        let result = unsafe { libc::poll(&mut descriptor, 1, 0) };

        if result > 0 {
            return Ok(descriptor.revents != 0);
        }

        if result == 0 {
            return Ok(false);
        }

        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }

        return Err(format!("peer pidfd poll failed: {error}"));
    }
}

fn read_exact_interruptible(
    stream: &mut UnixStream,
    bytes: &mut [u8],
    shutdown: &AtomicBool,
    allow_clean_eof: bool,
    peer_pidfd: Option<std::os::fd::RawFd>,
    deadline: Option<Instant>,
) -> Result<bool, String> {
    let mut offset = 0;

    while offset < bytes.len() {
        if shutdown.load(Ordering::Acquire) {
            return Ok(false);
        }

        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("IPC read deadline exceeded".into());
        }

        if let Some(pidfd) = peer_pidfd {
            if peer_process_exited(pidfd)? {
                return Ok(false);
            }
        }

        match stream.read(&mut bytes[offset..]) {
            Ok(0) if offset == 0 && allow_clean_eof => return Ok(false),
            Ok(0) => return Err("truncated IPC frame".into()),
            Ok(count) => {
                offset += count;

                // The peer may have exited while read() was blocked.
                // An inherited socket descriptor must not let another
                // process submit data after the original peer has died.
                if let Some(pidfd) = peer_pidfd {
                    if peer_process_exited(pidfd)? {
                        return Ok(false);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(error) => return Err(format!("IPC read failed: {error}")),
        }
    }

    Ok(true)
}

fn read_frame(
    stream: &mut UnixStream,
    shutdown: &AtomicBool,
    peer_pidfd: Option<std::os::fd::RawFd>,
    registration_deadline: Option<Instant>,
    frame_timeout: Duration,
) -> Result<Option<Frame>, String> {
    let mut header = [0u8; HEADER_SIZE];

    // Registered clients may remain idle indefinitely. For unregistered
    // clients, the first byte must arrive before the registration deadline.
    if !read_exact_interruptible(
        stream,
        &mut header[..1],
        shutdown,
        true,
        peer_pidfd,
        registration_deadline,
    )? {
        return Ok(None);
    }

    // Once a frame starts, its completion deadline is absolute. Slow
    // incremental writes cannot keep a connection occupied indefinitely.
    let frame_deadline = Instant::now() + frame_timeout;
    let deadline = registration_deadline
        .map(|registration| registration.min(frame_deadline))
        .unwrap_or(frame_deadline);

    if !read_exact_interruptible(
        stream,
        &mut header[1..],
        shutdown,
        false,
        peer_pidfd,
        Some(deadline),
    )? {
        return Ok(None);
    }

    if &header[0..4] != MAGIC {
        return Err("invalid IPC frame magic".into());
    }

    let version = u16::from_be_bytes([header[4], header[5]]);
    if version != VERSION {
        return Err("unsupported IPC protocol version".into());
    }

    let operation = u16::from_be_bytes([header[6], header[7]]);
    let request_id = u64::from_be_bytes(header[8..16].try_into().unwrap());
    let length = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;

    if length > MAX_FRAME_SIZE {
        return Err("IPC frame exceeds maximum size".into());
    }

    let mut payload = vec![0u8; length];
    if length > 0
        && !read_exact_interruptible(
            stream,
            &mut payload,
            shutdown,
            false,
            peer_pidfd,
            Some(deadline),
        )?
    {
        return Ok(None);
    }

    Ok(Some(Frame {
        operation,
        request_id,
        payload,
    }))
}

fn write_frame(
    stream: &mut UnixStream,
    operation: u16,
    request_id: u64,
    payload: &[u8],
) -> Result<(), String> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err("IPC response exceeds maximum size".into());
    }

    let mut header = [0u8; HEADER_SIZE];
    header[0..4].copy_from_slice(MAGIC);
    header[4..6].copy_from_slice(&VERSION.to_be_bytes());
    header[6..8].copy_from_slice(&operation.to_be_bytes());
    header[8..16].copy_from_slice(&request_id.to_be_bytes());
    header[16..20].copy_from_slice(&(payload.len() as u32).to_be_bytes());

    stream
        .write_all(&header)
        .and_then(|_| stream.write_all(payload))
        .map_err(|error| format!("IPC response write failed: {error}"))
}

fn write_frame_until(
    stream: &mut UnixStream,
    operation: u16,
    request_id: u64,
    payload: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("IPC transfer write deadline exceeded".into());
    }
    stream
        .set_write_timeout(Some(WRITE_TIMEOUT.min(remaining)))
        .map_err(|error| format!("cannot configure IPC transfer write timeout: {error}"))?;
    let result = write_frame(stream, operation, request_id, payload);
    let restore = stream
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(|error| format!("cannot restore IPC write timeout: {error}"));
    result.and(restore)
}

fn random_token() -> Result<[u8; TOKEN_SIZE], String> {
    let mut token = [0u8; TOKEN_SIZE];
    let mut offset = 0;

    while offset < token.len() {
        let result = unsafe {
            libc::getrandom(token[offset..].as_mut_ptr().cast(), token.len() - offset, 0)
        };

        if result > 0 {
            offset += result as usize;
            continue;
        }

        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("operating system token generation failed: {error}"));
        }

        return Err("operating system returned an empty random read".into());
    }

    Ok(token)
}

fn token_matches(expected: &[u8; TOKEN_SIZE], supplied: &[u8]) -> bool {
    if supplied.len() != TOKEN_SIZE {
        return false;
    }

    expected
        .iter()
        .zip(supplied)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn send_status(
    stream: &mut UnixStream,
    operation: u16,
    request_id: u64,
    status: u16,
) -> Result<(), String> {
    write_frame(
        stream,
        operation | RESPONSE_BIT,
        request_id,
        &status.to_be_bytes(),
    )
}

fn authenticate_clipboard_request(
    registry: &SessionRegistry,
    connection_id: u64,
    uid: u32,
    pid: i32,
    payload: &[u8],
) -> Result<(), u16> {
    if payload.len() < TOKEN_SIZE {
        return Err(STATUS_BAD_REQUEST);
    }
    match registry
        .authenticate(connection_id, uid, pid, &payload[..TOKEN_SIZE])
        .map_err(|_| STATUS_INVALID_TOKEN)?
    {
        Authentication::Authenticated => Ok(()),
        Authentication::NotRegistered => Err(STATUS_NOT_REGISTERED),
        Authentication::InvalidToken => Err(STATUS_INVALID_TOKEN),
    }
}

/// Publication authorization for an authenticated session. An automatic
/// capture is bound to the registered session identity and to the focus
/// generation currently in evidence for that session's process; it fails
/// closed when the focus registry is missing, unreadable, stale or
/// contested. A deliberate user action declared by the session is bound
/// through the explicit-intent policy instead, which requires no focus
/// evidence.
fn authorize_publication(
    registry: &SessionRegistry,
    authority: &PublicationAuthority,
    connection_id: u64,
    pid: i32,
    intent: clipboard_protocol::PublicationIntent,
) -> Result<PublicationGrant, u16> {
    let (session_id, retired) = registry
        .session_identity(connection_id)
        .map_err(|_| STATUS_INVALID_TOKEN)?;
    match intent {
        clipboard_protocol::PublicationIntent::Explicit => {
            let grant = PublicationGrant::new_explicit(session_id, retired);
            super::logging::event(
                "publication_admitted",
                &format!("session_id={session_id} peer_pid={pid} intent=explicit"),
            );
            Ok(grant)
        }
        clipboard_protocol::PublicationIntent::Automatic => authority
            .authorize(session_id, retired, pid)
            .ok_or(clipboard_protocol::STATUS_UNAUTHORIZED),
    }
}

fn handle_clipboard_read(
    stream: &mut UnixStream,
    request_id: u64,
    clipboard: &dyn ClipboardOperations,
    active_transfers: Arc<AtomicUsize>,
) -> Result<(), String> {
    if !reserve_transfer(&active_transfers) {
        let metadata = clipboard_protocol::ReadMetadata {
            status: clipboard_protocol::STATUS_BUSY,
            length: None,
        };
        return write_frame(
            stream,
            clipboard_protocol::CLIPBOARD_READ | RESPONSE_BIT,
            request_id,
            &metadata.encode()?,
        );
    }
    let _permit = TransferPermit(active_transfers);
    let deadline = Instant::now() + Duration::from_secs(clipboard_protocol::TRANSFER_TIMEOUT_SECS);
    let bytes = match clipboard.read_text() {
        Ok(bytes) => bytes,
        Err(_) => {
            let metadata = clipboard_protocol::ReadMetadata {
                status: clipboard_protocol::STATUS_UNAVAILABLE,
                length: None,
            };
            return write_frame_until(
                stream,
                clipboard_protocol::CLIPBOARD_READ | RESPONSE_BIT,
                request_id,
                &metadata.encode()?,
                deadline,
            );
        }
    };

    let metadata = match bytes.as_ref() {
        Some(bytes) if bytes.len() <= clipboard_protocol::MAX_TRANSFER_SIZE => {
            clipboard_protocol::ReadMetadata {
                status: clipboard_protocol::STATUS_OK,
                length: Some(bytes.len()),
            }
        }
        Some(_) => clipboard_protocol::ReadMetadata {
            status: clipboard_protocol::STATUS_TOO_LARGE,
            length: None,
        },
        None => clipboard_protocol::ReadMetadata {
            status: clipboard_protocol::STATUS_OK,
            length: None,
        },
    };
    write_frame_until(
        stream,
        clipboard_protocol::CLIPBOARD_READ | RESPONSE_BIT,
        request_id,
        &metadata.encode()?,
        deadline,
    )?;

    if metadata.status != clipboard_protocol::STATUS_OK {
        return Ok(());
    }
    let Some(bytes) = bytes else {
        return Ok(());
    };

    let mut chunks = clipboard_protocol::ChunkCursor::new(&bytes)?;
    while let Some((index, chunk)) = chunks.next() {
        let mut payload = Vec::with_capacity(4 + chunk.len());
        payload.extend_from_slice(&index.to_be_bytes());
        payload.extend_from_slice(chunk);
        write_frame_until(
            stream,
            clipboard_protocol::CLIPBOARD_READ | RESPONSE_BIT,
            request_id,
            &payload,
            deadline,
        )?;
    }
    Ok(())
}

fn handle_clipboard_write(
    stream: &mut UnixStream,
    request_id: u64,
    declared_length: usize,
    shutdown: &AtomicBool,
    peer_pidfd: std::os::fd::RawFd,
    clipboard: &dyn ClipboardOperations,
    active_transfers: Arc<AtomicUsize>,
    registry: &SessionRegistry,
    connection_id: u64,
    uid: u32,
    pid: i32,
    // Authorization bound at admission, before transfer assembly. The
    // same grant is revalidated after assembly and carried to the native
    // publication boundary; it is never refreshed.
    grant: PublicationGrant,
) -> Result<(), String> {
    if declared_length > clipboard_protocol::MAX_TRANSFER_SIZE {
        return send_status(
            stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            request_id,
            clipboard_protocol::STATUS_TOO_LARGE,
        );
    }
    if !reserve_transfer(&active_transfers) {
        return send_status(
            stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            request_id,
            clipboard_protocol::STATUS_BUSY,
        );
    }
    let _permit = TransferPermit(active_transfers);
    let mut assembler = clipboard_protocol::ChunkAssembler::new(declared_length)?;
    let deadline = Instant::now() + Duration::from_secs(clipboard_protocol::TRANSFER_TIMEOUT_SECS);

    while assembler.remaining() > 0 {
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return send_status(
                stream,
                clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
                request_id,
                clipboard_protocol::STATUS_TIMED_OUT,
            );
        }

        let frame = read_frame(
            stream,
            shutdown,
            Some(peer_pidfd),
            Some(deadline),
            FRAME_TIMEOUT,
        )?;
        let Some(frame) = frame else {
            return Ok(());
        };

        if frame.operation == clipboard_protocol::CLIPBOARD_CANCEL && frame.request_id == request_id
        {
            if frame.payload.len() != TOKEN_SIZE
                || authenticate_clipboard_request(registry, connection_id, uid, pid, &frame.payload)
                    .is_err()
            {
                return send_status(
                    stream,
                    clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
                    request_id,
                    clipboard_protocol::STATUS_INVALID_TOKEN,
                );
            }
            return send_status(
                stream,
                clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
                request_id,
                clipboard_protocol::STATUS_CANCELLED,
            );
        }

        if frame.operation != clipboard_protocol::CLIPBOARD_WRITE_CHUNK
            || frame.request_id != request_id
            || frame.payload.len() <= 4
        {
            return send_status(
                stream,
                clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
                request_id,
                clipboard_protocol::STATUS_BAD_REQUEST,
            );
        }

        let index = u32::from_be_bytes(frame.payload[..4].try_into().unwrap());
        if assembler.push(index, &frame.payload[4..]).is_err() {
            return send_status(
                stream,
                clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
                request_id,
                clipboard_protocol::STATUS_BAD_REQUEST,
            );
        }
    }

    if Instant::now() >= deadline {
        return send_status(
            stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            request_id,
            clipboard_protocol::STATUS_TIMED_OUT,
        );
    }
    let bytes = assembler.finish()?;
    // The authorization bound before assembly must still be valid now.
    // A focus loss — or a loss followed by reacquisition — changed the
    // focus generation, and a reacquired focus is a different generation,
    // never a replacement authorization for this request.
    if !grant.remains_authorized() {
        super::logging::event(
            "publication_denied",
            &format!("session_id={} peer_pid={pid} phase=after_assembly", grant.session_id()),
        );
        return send_status(
            stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            request_id,
            clipboard_protocol::STATUS_UNAUTHORIZED,
        );
    }
    let status = match clipboard.write_text(bytes, grant) {
        Ok(()) => clipboard_protocol::STATUS_OK,
        Err(_) => clipboard_protocol::STATUS_UNAVAILABLE,
    };
    send_status(
        stream,
        clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
        request_id,
        status,
    )
}

fn handle_client(
    mut stream: UnixStream,
    shutdown: Arc<AtomicBool>,
    registry: Arc<SessionRegistry>,
    connection_id: u64,
    clipboard: Arc<dyn ClipboardOperations>,
    active_transfers: Arc<AtomicUsize>,
    authority: Arc<PublicationAuthority>,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(READ_POLL_INTERVAL))
        .map_err(|error| format!("cannot configure IPC read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(|error| format!("cannot configure IPC write timeout: {error}"))?;

    let (uid, pid) = peer_credentials(&stream)?;
    if uid != unsafe { libc::geteuid() } {
        return Err("IPC peer UID does not match service UID".into());
    }

    // This pidfd refers to the process which established the connection,
    // not a PID that could later be reused. Inherited socket descriptors
    // cannot keep the original process's session alive.
    let peer_pidfd = peer_pidfd(&stream)?;

    // Revocation must also happen if client handling unwinds through a panic.
    let _session_guard = SessionRevocationGuard {
        registry: Arc::clone(&registry),
        connection_id,
    };

    let result = (|| -> Result<(), String> {
        let registration_deadline = Instant::now() + REGISTRATION_TIMEOUT;
        let mut registered = false;

        while !shutdown.load(Ordering::Acquire) {
            let Some(frame) = read_frame(
                &mut stream,
                &shutdown,
                Some(peer_pidfd.as_raw_fd()),
                if registered {
                    None
                } else {
                    Some(registration_deadline)
                },
                FRAME_TIMEOUT,
            )?
            else {
                break;
            };

            match frame.operation {
                REGISTER => {
                    if !frame.payload.is_empty() {
                        send_status(
                            &mut stream,
                            frame.operation,
                            frame.request_id,
                            STATUS_BAD_REQUEST,
                        )?;
                        continue;
                    }

                    let (id, token) = match registry.register(connection_id, uid, pid) {
                        Ok(credentials) => credentials,
                        Err(_) => {
                            send_status(
                                &mut stream,
                                frame.operation,
                                frame.request_id,
                                STATUS_BAD_REQUEST,
                            )?;
                            continue;
                        }
                    };

                    registered = true;

                    let mut response = [0u8; REGISTER_RESPONSE_SIZE];
                    response[0..2].copy_from_slice(&STATUS_OK.to_be_bytes());
                    response[2..4].copy_from_slice(&VERSION.to_be_bytes());
                    response[4..12].copy_from_slice(&id.to_be_bytes());
                    response[12..44].copy_from_slice(&token);

                    write_frame(
                        &mut stream,
                        REGISTER | RESPONSE_BIT,
                        frame.request_id,
                        &response,
                    )?;

                    super::logging::event(
                        "session_registered",
                        &format!("session_id={id} peer_pid={pid}"),
                    );

                    if let Some(endpoint) = session_wayland_endpoint(pid, peer_pidfd.as_raw_fd()) {
                        clipboard.supply_endpoint(endpoint);
                    }
                }
                UNREGISTER | PING => {
                    match registry.authenticate(connection_id, uid, pid, &frame.payload)? {
                        Authentication::Authenticated => {}
                        Authentication::NotRegistered => {
                            send_status(
                                &mut stream,
                                frame.operation,
                                frame.request_id,
                                STATUS_NOT_REGISTERED,
                            )?;
                            continue;
                        }
                        Authentication::InvalidToken => {
                            send_status(
                                &mut stream,
                                frame.operation,
                                frame.request_id,
                                STATUS_INVALID_TOKEN,
                            )?;
                            continue;
                        }
                    }

                    send_status(&mut stream, frame.operation, frame.request_id, STATUS_OK)?;

                    if frame.operation == UNREGISTER {
                        break;
                    }
                }
                operation if operation == clipboard_protocol::CLIPBOARD_READ => {
                    if frame.request_id == 0 {
                        send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                        continue;
                    }
                    if let Err(status) = authenticate_clipboard_request(
                        &registry,
                        connection_id,
                        uid,
                        pid,
                        &frame.payload,
                    ) {
                        send_status(&mut stream, operation, frame.request_id, status)?;
                        continue;
                    }
                    if frame.payload.len() != TOKEN_SIZE {
                        send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                        continue;
                    }
                    handle_clipboard_read(
                        &mut stream,
                        frame.request_id,
                        clipboard.as_ref(),
                        Arc::clone(&active_transfers),
                    )?;
                }
                operation if operation == clipboard_protocol::CLIPBOARD_RESTORE => {
                    if frame.request_id == 0 {
                        send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                        continue;
                    }
                    if let Err(status) = authenticate_clipboard_request(
                        &registry,
                        connection_id,
                        uid,
                        pid,
                        &frame.payload,
                    ) {
                        send_status(&mut stream, operation, frame.request_id, status)?;
                        continue;
                    }
                    if frame.payload.len() != TOKEN_SIZE + 32 {
                        send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                        continue;
                    }
                    // Recovery follows the same admission policy as a fresh
                    // automatic publication: bound to the registered session
                    // and to the current focus generation.
                    let grant = match authorize_publication(
                        &registry,
                        &authority,
                        connection_id,
                        pid,
                        clipboard_protocol::PublicationIntent::Automatic,
                    ) {
                        Ok(grant) => grant,
                        Err(status) => {
                            super::logging::event(
                                "publication_denied",
                                &format!("peer_pid={pid} operation=restore status={status}"),
                            );
                            send_status(&mut stream, operation, frame.request_id, status)?;
                            continue;
                        }
                    };
                    let digest: [u8; 32] = frame.payload[TOKEN_SIZE..].try_into().unwrap();
                    let status = match clipboard.restore_displaced(digest, grant) {
                        Ok(()) => clipboard_protocol::STATUS_OK,
                        Err(_) => clipboard_protocol::STATUS_UNAVAILABLE,
                    };
                    send_status(&mut stream, operation, frame.request_id, status)?;
                }
                operation if operation == clipboard_protocol::CLIPBOARD_WRITE_BEGIN => {
                    if frame.request_id == 0 {
                        send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                        continue;
                    }
                    if let Err(status) = authenticate_clipboard_request(
                        &registry,
                        connection_id,
                        uid,
                        pid,
                        &frame.payload,
                    ) {
                        send_status(&mut stream, operation, frame.request_id, status)?;
                        continue;
                    }
                    if frame.payload.len() != TOKEN_SIZE + 5 {
                        send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                        continue;
                    }
                    // Bind publication authorization before transfer
                    // assembly, from the authenticated session identity and
                    // the declared intent.
                    let intent =
                        match clipboard_protocol::PublicationIntent::from_wire(
                            frame.payload[TOKEN_SIZE + 4],
                        ) {
                            Some(intent) => intent,
                            None => {
                                send_status(
                                    &mut stream,
                                    operation,
                                    frame.request_id,
                                    STATUS_BAD_REQUEST,
                                )?;
                                continue;
                            }
                        };
                    let grant =
                        match authorize_publication(&registry, &authority, connection_id, pid, intent)
                        {
                            Ok(grant) => grant,
                            Err(status) => {
                                super::logging::event(
                                    "publication_denied",
                                    &format!(
                                        "peer_pid={pid} operation=write intent={} status={status}",
                                        intent.wire()
                                    ),
                                );
                                send_status(&mut stream, operation, frame.request_id, status)?;
                                continue;
                            }
                        };
                    let declared_length = u32::from_be_bytes(
                        frame.payload[TOKEN_SIZE..TOKEN_SIZE + 4].try_into().unwrap(),
                    ) as usize;
                    handle_clipboard_write(
                        &mut stream,
                        frame.request_id,
                        declared_length,
                        &shutdown,
                        peer_pidfd.as_raw_fd(),
                        clipboard.as_ref(),
                        Arc::clone(&active_transfers),
                        &registry,
                        connection_id,
                        uid,
                        pid,
                        grant,
                    )?;
                }
                operation
                    if operation == clipboard_protocol::CLIPBOARD_CANCEL
                        || operation == clipboard_protocol::CLIPBOARD_WRITE_CHUNK =>
                {
                    send_status(&mut stream, operation, frame.request_id, STATUS_BAD_REQUEST)?;
                }
                _ => {
                    send_status(
                        &mut stream,
                        frame.operation,
                        frame.request_id,
                        if registry.has_connection(connection_id)? {
                            STATUS_UNSUPPORTED
                        } else {
                            STATUS_NOT_REGISTERED
                        },
                    )?;
                }
            }
        }

        Ok(())
    })();

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileTypeExt;
    use std::process::{Command, Stdio};
    use std::sync::Barrier;
    use std::time::Instant;

    static NEXT_TEST_SOCKET: AtomicU64 = AtomicU64::new(1);

    struct TestServer {
        path: PathBuf,
        shutdown: Arc<AtomicBool>,
        registry: Arc<SessionRegistry>,
        thread: Option<JoinHandle<Result<(), String>>>,
        /// Live focus evidence for this test process's session, published in
        /// the registry the server's publication authority observes. Held
        /// for the server's lifetime; its `Drop` removes the entry.
        #[allow(dead_code)]
        focus: crate::focus::FocusRegistry,
        focus_dir: PathBuf,
    }

    impl TestServer {
        fn start() -> Self {
            Self::start_with_clipboard(Arc::new(UnavailableClipboard))
        }

        fn start_with_clipboard(clipboard: Arc<dyn ClipboardOperations>) -> Self {
            Self::start_with_focus(clipboard, true)
        }

        /// `focused: false` leaves the session without confirmed focus
        /// evidence, so publication admission must deny it.
        fn start_with_focus(clipboard: Arc<dyn ClipboardOperations>, focused: bool) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cvb-ipc-test-{}-{}.sock",
                std::process::id(),
                NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
            ));

            let focus_dir = std::env::temp_dir().join(format!(
                "cvb-ipc-focus-{}-{}.d",
                std::process::id(),
                NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
            ));
            let mut focus = crate::focus::FocusRegistry::with_dir(
                focus_dir.clone(),
                std::process::id(),
            )
            .unwrap();
            if focused {
                focus.handle(crate::focus::FocusEvent::In);
            }

            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();

            let authority = Arc::new(PublicationAuthority::at(focus_dir.clone()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let registry = Arc::new(SessionRegistry::default());
            let thread_shutdown = Arc::clone(&shutdown);
            let thread_registry = Arc::clone(&registry);

            let thread = thread::spawn(move || {
                run_listener_with_services(
                    listener,
                    thread_shutdown,
                    thread_registry,
                    clipboard,
                    authority,
                )
            });

            Self {
                path,
                shutdown,
                registry,
                thread: Some(thread),
                focus,
                focus_dir,
            }
        }

        fn stop(&mut self) -> Result<(), String> {
            self.shutdown.store(true, Ordering::Release);

            let result = match self.thread.take() {
                Some(thread) => thread
                    .join()
                    .map_err(|_| "test IPC listener panicked".to_string())?,
                None => Ok(()),
            };

            let _ = fs::remove_file(&self.path);
            result
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            if let Err(error) = self.stop() {
                eprintln!("test IPC server cleanup failed: {error}");
            }
            let _ = fs::remove_dir_all(&self.focus_dir);
        }
    }

    fn test_request(
        stream: &mut UnixStream,
        operation: u16,
        request_id: u64,
        payload: &[u8],
    ) -> Frame {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        write_frame(stream, operation, request_id, payload).unwrap();

        let shutdown = AtomicBool::new(false);
        read_frame(stream, &shutdown, None, None, FRAME_TIMEOUT)
            .unwrap()
            .unwrap()
    }

    fn register_test_client(stream: &mut UnixStream) -> (u64, [u8; TOKEN_SIZE]) {
        let response = test_request(stream, REGISTER, 1, &[]);

        assert_eq!(response.operation, REGISTER | RESPONSE_BIT);
        assert_eq!(response.payload.len(), REGISTER_RESPONSE_SIZE);
        assert_eq!(
            u16::from_be_bytes(response.payload[0..2].try_into().unwrap()),
            STATUS_OK
        );
        assert_eq!(
            u16::from_be_bytes(response.payload[2..4].try_into().unwrap()),
            VERSION
        );

        let id = u64::from_be_bytes(response.payload[4..12].try_into().unwrap());
        let token = response.payload[12..44].try_into().unwrap();

        (id, token)
    }

    fn wait_for_session_count(registry: &SessionRegistry, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);

        while registry.session_count() != expected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(registry.session_count(), expected);
    }

    struct TestClipboard {
        bytes: Mutex<Option<Vec<u8>>>,
        /// Whether each publication reached the clipboard with a grant that
        /// was still authorized at the engine boundary.
        authorized: Mutex<Vec<bool>>,
    }

    impl TestClipboard {
        fn new(bytes: Option<Vec<u8>>) -> Self {
            Self {
                bytes: Mutex::new(bytes),
                authorized: Mutex::new(Vec::new()),
            }
        }
    }

    impl ClipboardOperations for TestClipboard {
        fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
            Ok(self.bytes.lock().unwrap().clone())
        }

        fn write_text(&self, bytes: Vec<u8>, grant: PublicationGrant) -> Result<(), String> {
            self.authorized
                .lock()
                .unwrap()
                .push(grant.remains_authorized());
            *self.bytes.lock().unwrap() = Some(bytes);
            Ok(())
        }
    }

    fn read_test_frame(stream: &mut UnixStream) -> Frame {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let shutdown = AtomicBool::new(false);
        read_frame(stream, &shutdown, None, None, FRAME_TIMEOUT)
            .unwrap()
            .unwrap()
    }

    /// A `CLIPBOARD_WRITE_BEGIN` payload: token, declared length, intent.
    fn write_begin_payload(
        token: &[u8],
        length: u32,
        intent: clipboard_protocol::PublicationIntent,
    ) -> Vec<u8> {
        let mut payload = token.to_vec();
        payload.extend_from_slice(&length.to_be_bytes());
        payload.push(intent.wire());
        payload
    }

    #[test]
    fn clipboard_restore_requires_authenticated_fixed_size_request() {
        let clipboard = Arc::new(TestClipboard::new(Some(b"external".to_vec())));
        let server = TestServer::start_with_clipboard(clipboard);
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        let bad = test_request(
            &mut stream,
            clipboard_protocol::CLIPBOARD_RESTORE,
            11,
            &[0u8; TOKEN_SIZE + 32],
        );
        assert_eq!(
            u16::from_be_bytes(bad.payload.try_into().unwrap()),
            STATUS_INVALID_TOKEN
        );

        let short = test_request(
            &mut stream,
            clipboard_protocol::CLIPBOARD_RESTORE,
            12,
            &token,
        );
        assert_eq!(
            u16::from_be_bytes(short.payload.try_into().unwrap()),
            STATUS_BAD_REQUEST
        );

        let mut payload = token.to_vec();
        payload.extend_from_slice(&clipboard_protocol::report_digest(b"report"));
        let authorized = test_request(
            &mut stream,
            clipboard_protocol::CLIPBOARD_RESTORE,
            13,
            &payload,
        );
        // TestClipboard does not implement recovery, but authentication and
        // dispatch must reach the operation rather than returning BAD_REQUEST.
        assert_eq!(
            u16::from_be_bytes(authorized.payload.try_into().unwrap()),
            clipboard_protocol::STATUS_UNAVAILABLE
        );
    }

    #[test]
    fn authenticated_clipboard_read_returns_metadata_and_ordered_chunks() {
        let expected = vec![0x6d; clipboard_protocol::MAX_CHUNK_SIZE + 17];
        let clipboard = Arc::new(TestClipboard::new(Some(expected.clone())));
        let server = TestServer::start_with_clipboard(clipboard);
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        write_frame(&mut stream, clipboard_protocol::CLIPBOARD_READ, 22, &token).unwrap();

        let metadata_frame = read_test_frame(&mut stream);
        assert_eq!(
            metadata_frame.operation,
            clipboard_protocol::CLIPBOARD_READ | RESPONSE_BIT
        );
        assert_eq!(metadata_frame.request_id, 22);
        let metadata = clipboard_protocol::ReadMetadata::decode(&metadata_frame.payload).unwrap();
        assert_eq!(metadata.status, clipboard_protocol::STATUS_OK);
        assert_eq!(metadata.length, Some(expected.len()));

        let mut assembler = clipboard_protocol::ChunkAssembler::new(expected.len()).unwrap();
        while assembler.remaining() > 0 {
            let frame = read_test_frame(&mut stream);
            assert_eq!(
                frame.operation,
                clipboard_protocol::CLIPBOARD_READ | RESPONSE_BIT
            );
            assert_eq!(frame.request_id, 22);
            let index = u32::from_be_bytes(frame.payload[..4].try_into().unwrap());
            assembler.push(index, &frame.payload[4..]).unwrap();
        }
        assert_eq!(assembler.finish().unwrap(), expected);
    }

    #[test]
    fn clipboard_read_distinguishes_absent_from_empty_offer() {
        for (initial, expected_length) in [(None, None), (Some(Vec::new()), Some(0))] {
            let server = TestServer::start_with_clipboard(Arc::new(TestClipboard::new(initial)));
            let mut stream = UnixStream::connect(&server.path).unwrap();
            let (_, token) = register_test_client(&mut stream);
            write_frame(&mut stream, clipboard_protocol::CLIPBOARD_READ, 21, &token).unwrap();

            let response = read_test_frame(&mut stream);
            let metadata = clipboard_protocol::ReadMetadata::decode(&response.payload).unwrap();
            assert_eq!(metadata.status, clipboard_protocol::STATUS_OK);
            assert_eq!(metadata.length, expected_length);
        }
    }

    #[test]
    fn authenticated_clipboard_write_assembles_chunks_before_publication() {
        let clipboard = Arc::new(TestClipboard::new(None));
        let server = TestServer::start_with_clipboard(clipboard.clone());
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);
        let expected = vec![0x3c; clipboard_protocol::MAX_CHUNK_SIZE + 31];

        let begin = write_begin_payload(
            &token,
            expected.len() as u32,
            clipboard_protocol::PublicationIntent::Automatic,
        );
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            23,
            &begin,
        )
        .unwrap();

        let mut cursor = clipboard_protocol::ChunkCursor::new(&expected).unwrap();
        while let Some((index, chunk)) = cursor.next() {
            let mut payload = Vec::with_capacity(4 + chunk.len());
            payload.extend_from_slice(&index.to_be_bytes());
            payload.extend_from_slice(chunk);
            write_frame(
                &mut stream,
                clipboard_protocol::CLIPBOARD_WRITE_CHUNK,
                23,
                &payload,
            )
            .unwrap();
        }

        let response = read_test_frame(&mut stream);
        assert_eq!(
            response.operation,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN | RESPONSE_BIT
        );
        assert_eq!(response.request_id, 23);
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_OK
        );
        assert_eq!(*clipboard.bytes.lock().unwrap(), Some(expected));
        assert_eq!(
            *clipboard.authorized.lock().unwrap(),
            vec![true],
            "a focused publication must reach the boundary with a valid grant"
        );
    }

    #[test]
    fn clipboard_write_cancellation_releases_transfer_and_preserves_clipboard() {
        let clipboard = Arc::new(TestClipboard::new(None));
        let server = TestServer::start_with_clipboard(clipboard.clone());
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        let begin = write_begin_payload(
            &token,
            (clipboard_protocol::MAX_CHUNK_SIZE + 1) as u32,
            clipboard_protocol::PublicationIntent::Automatic,
        );
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            40,
            &begin,
        )
        .unwrap();
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_CANCEL,
            40,
            &token,
        )
        .unwrap();

        let response = read_test_frame(&mut stream);
        assert_eq!(
            response.operation,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN | RESPONSE_BIT
        );
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_CANCELLED
        );
        assert_eq!(*clipboard.bytes.lock().unwrap(), None);

        write_frame(&mut stream, clipboard_protocol::CLIPBOARD_READ, 41, &token).unwrap();
        let read_response = read_test_frame(&mut stream);
        assert_eq!(
            clipboard_protocol::ReadMetadata::decode(&read_response.payload)
                .unwrap()
                .status,
            clipboard_protocol::STATUS_OK
        );
    }

    #[test]
    fn clipboard_write_rejects_oversized_and_out_of_order_chunks() {
        let clipboard = Arc::new(TestClipboard::new(None));
        let server = TestServer::start_with_clipboard(clipboard.clone());
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        let oversized = write_begin_payload(
            &token,
            (clipboard_protocol::MAX_TRANSFER_SIZE + 1) as u32,
            clipboard_protocol::PublicationIntent::Automatic,
        );
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            50,
            &oversized,
        )
        .unwrap();
        let response = read_test_frame(&mut stream);
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_TOO_LARGE
        );

        let begin = write_begin_payload(
            &token,
            1,
            clipboard_protocol::PublicationIntent::Automatic,
        );
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            51,
            &begin,
        )
        .unwrap();
        let mut invalid_chunk = 1u32.to_be_bytes().to_vec();
        invalid_chunk.push(0x7f);
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_CHUNK,
            51,
            &invalid_chunk,
        )
        .unwrap();
        let response = read_test_frame(&mut stream);
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_BAD_REQUEST
        );
        assert_eq!(*clipboard.bytes.lock().unwrap(), None);
    }

    #[test]
    fn publication_without_focus_evidence_is_denied() {
        let clipboard = Arc::new(TestClipboard::new(Some(b"untouched".to_vec())));
        let server = TestServer::start_with_focus(clipboard.clone(), false);
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        // A registered, token-authenticated session that has never received
        // a focus report must not be authorized to publish.
        let mut begin = token.to_vec();
        begin.extend_from_slice(&64u32.to_be_bytes());
        begin.push(clipboard_protocol::PublicationIntent::Automatic.wire());
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            80,
            &begin,
        )
        .unwrap();
        let response = read_test_frame(&mut stream);
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_UNAUTHORIZED
        );
        assert_eq!(
            *clipboard.bytes.lock().unwrap(),
            Some(b"untouched".to_vec()),
            "a session without confirmed focus must not replace the clipboard"
        );

        // Recovery admission follows the same policy.
        let mut restore = token.to_vec();
        restore.extend_from_slice(&clipboard_protocol::report_digest(b"x"));
        let response = test_request(
            &mut stream,
            clipboard_protocol::CLIPBOARD_RESTORE,
            81,
            &restore,
        );
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_UNAUTHORIZED
        );
        assert!(clipboard.authorized.lock().unwrap().is_empty());
    }

    #[test]
    fn deliberate_actions_publish_under_explicit_intent_without_focus_evidence() {
        let clipboard = Arc::new(TestClipboard::new(Some(b"external".to_vec())));
        // The session has no confirmed focus evidence at all.
        let server = TestServer::start_with_focus(clipboard.clone(), false);
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        let expected = b"deliberate copy".to_vec();
        let begin = write_begin_payload(
            &token,
            expected.len() as u32,
            clipboard_protocol::PublicationIntent::Explicit,
        );
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            90,
            &begin,
        )
        .unwrap();
        let mut chunk = 0u32.to_be_bytes().to_vec();
        chunk.extend_from_slice(&expected);
        write_frame(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_CHUNK,
            90,
            &chunk,
        )
        .unwrap();

        let response = read_test_frame(&mut stream);
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_OK,
            "an explicit user action must not require focus evidence"
        );
        assert_eq!(*clipboard.bytes.lock().unwrap(), Some(expected));
        assert_eq!(*clipboard.authorized.lock().unwrap(), vec![true]);

        // An unknown intent byte is a protocol error, not a silent
        // authorization.
        let mut bad = write_begin_payload(
            &token,
            4,
            clipboard_protocol::PublicationIntent::Explicit,
        );
        bad[TOKEN_SIZE + 4] = 9;
        let response = test_request(
            &mut stream,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN,
            91,
            &bad,
        );
        assert_eq!(
            u16::from_be_bytes(response.payload.try_into().unwrap()),
            STATUS_BAD_REQUEST
        );
    }

    #[test]
    fn focus_loss_during_assembly_denies_publication_and_reacquisition_does_not_refresh() {
        let focus_dir = std::env::temp_dir().join(format!(
            "cvb-ipc-focus-loss-{}-{}.d",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        let mut focus = crate::focus::FocusRegistry::with_dir(
            focus_dir.clone(),
            std::process::id(),
        )
        .unwrap();
        focus.handle(crate::focus::FocusEvent::In);

        let registry = SessionRegistry::default();
        let uid = unsafe { libc::geteuid() };
        let pid = std::process::id() as i32;
        registry.register(100, uid, pid).unwrap();
        let (session_id, retired) = registry.session_identity(100).unwrap();
        let authority = PublicationAuthority::at(focus_dir.clone());

        // Admission mints the grant while the terminal is focused.
        let grant = authority.authorize(session_id, retired, pid).unwrap();
        assert!(grant.remains_authorized());

        // A complete transfer waits in the stream.
        let expected = vec![0x40u8; clipboard_protocol::MAX_CHUNK_SIZE + 7];
        let (mut client, mut server_end) = UnixStream::pair().unwrap();
        let mut cursor = clipboard_protocol::ChunkCursor::new(&expected).unwrap();
        while let Some((index, chunk)) = cursor.next() {
            let mut payload = Vec::with_capacity(4 + chunk.len());
            payload.extend_from_slice(&index.to_be_bytes());
            payload.extend_from_slice(chunk);
            write_frame(
                &mut client,
                clipboard_protocol::CLIPBOARD_WRITE_CHUNK,
                70,
                &payload,
            )
            .unwrap();
        }

        // While the transfer is assembled, the terminal loses focus...
        focus.handle(crate::focus::FocusEvent::Out);
        assert!(!grant.remains_authorized());

        // ...and regains it. The reacquired focus is a new generation,
        // never a replacement authorization for the in-flight request.
        focus.handle(crate::focus::FocusEvent::In);
        assert!(
            !grant.remains_authorized(),
            "reacquired focus must not refresh the bound authorization"
        );

        let clipboard = TestClipboard::new(None);
        let active = Arc::new(AtomicUsize::new(0));
        let shutdown = AtomicBool::new(false);
        // A silent connected socket stands in for the peer pidfd.
        let (keepalive, _silent) = UnixStream::pair().unwrap();
        let result = handle_clipboard_write(
            &mut server_end,
            70,
            expected.len(),
            &shutdown,
            keepalive.as_raw_fd(),
            &clipboard,
            active,
            &registry,
            100,
            uid,
            pid,
            grant,
        );

        assert!(result.is_ok(), "{result:?}");
        let response = read_test_frame(&mut client);
        assert_eq!(
            response.operation,
            clipboard_protocol::CLIPBOARD_WRITE_BEGIN | RESPONSE_BIT
        );
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            clipboard_protocol::STATUS_UNAUTHORIZED
        );
        assert_eq!(*clipboard.bytes.lock().unwrap(), None);
        assert!(clipboard.authorized.lock().unwrap().is_empty());

        drop(keepalive);
        drop(focus);
        let _ = fs::remove_dir_all(&focus_dir);
    }

    #[test]
    fn publication_authority_fails_closed_without_a_registry() {
        let authority = PublicationAuthority::nowhere();
        assert!(
            authority
                .authorize(1, Arc::new(AtomicBool::new(false)), std::process::id() as i32)
                .is_none()
        );
    }

    #[test]
    fn clipboard_operations_reject_unregistered_and_wrong_token_clients() {
        let server = TestServer::start_with_clipboard(Arc::new(TestClipboard::new(None)));
        let mut unregistered = UnixStream::connect(&server.path).unwrap();
        let response = test_request(
            &mut unregistered,
            clipboard_protocol::CLIPBOARD_READ,
            30,
            &[0; TOKEN_SIZE],
        );
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            STATUS_NOT_REGISTERED
        );

        let mut registered = UnixStream::connect(&server.path).unwrap();
        let (_, mut token) = register_test_client(&mut registered);
        token[0] ^= 0x80;
        let response = test_request(
            &mut registered,
            clipboard_protocol::CLIPBOARD_READ,
            31,
            &token,
        );
        assert_eq!(
            u16::from_be_bytes(response.payload[..2].try_into().unwrap()),
            STATUS_INVALID_TOKEN
        );
    }

    #[test]
    fn token_comparison_requires_exact_length_and_contents() {
        let token = [0x5au8; TOKEN_SIZE];
        assert!(token_matches(&token, &token));
        assert!(!token_matches(&token, &[0x5a; TOKEN_SIZE - 1]));

        let mut different = token;
        different[TOKEN_SIZE - 1] ^= 1;
        assert!(!token_matches(&token, &different));
    }

    #[test]
    fn generated_tokens_are_distinct() {
        let first = random_token().unwrap();
        let second = random_token().unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn connection_admission_is_bounded() {
        let active = AtomicUsize::new(MAX_CONNECTIONS - 1);
        assert!(reserve_connection(&active));
        assert!(!reserve_connection(&active));
        assert_eq!(active.load(Ordering::Acquire), MAX_CONNECTIONS);
    }

    #[test]
    fn connection_permit_releases_capacity_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        assert!(reserve_connection(&active));
        assert_eq!(active.load(Ordering::Acquire), 1);

        let permit = ConnectionPermit(Arc::clone(&active));
        assert_eq!(active.load(Ordering::Acquire), 1);

        drop(permit);
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert!(reserve_connection(&active));
    }

    #[test]
    fn private_directory_rejects_symlinks_without_changing_targets() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-directory-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();

        let cvb = root.join("cvb");
        symlink(&target, &cvb).unwrap();

        assert!(open_service_directory(&root).is_err());
        assert_eq!(
            fs::metadata(&target).unwrap().mode() & 0o777,
            0o755,
            "symlink target permissions must remain unchanged"
        );

        fs::remove_file(&cvb).unwrap();
        fs::create_dir(&cvb).unwrap();
        fs::set_permissions(&cvb, fs::Permissions::from_mode(0o700)).unwrap();

        let service_target = root.join("service-target");
        fs::create_dir(&service_target).unwrap();
        fs::set_permissions(&service_target, fs::Permissions::from_mode(0o755)).unwrap();

        let service = cvb.join("service");
        symlink(&service_target, &service).unwrap();

        assert!(open_service_directory(&root).is_err());
        assert_eq!(
            fs::metadata(&service_target).unwrap().mode() & 0o777,
            0o755,
            "service symlink target permissions must remain unchanged"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn private_directory_repairs_unsafe_permissions() {
        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-directory-mode-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        let cvb = root.join("cvb");
        fs::create_dir(&cvb).unwrap();
        fs::set_permissions(&cvb, fs::Permissions::from_mode(0o755)).unwrap();

        let service = cvb.join("service");
        fs::create_dir(&service).unwrap();
        fs::set_permissions(&service, fs::Permissions::from_mode(0o755)).unwrap();

        let directory = open_service_directory(&root).unwrap();

        assert_eq!(fs::metadata(&cvb).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&service).unwrap().mode() & 0o777, 0o700);
        assert_eq!(directory.metadata().unwrap().mode() & 0o777, 0o700);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_directory_rejects_symlink_components() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-runtime-symlink-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();

        let runtime = root.join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

        let alias = root.join("runtime-link");
        symlink(&runtime, &alias).unwrap();

        assert!(open_service_directory(&alias).is_err());
        assert!(
            !runtime.join("cvb").exists(),
            "a symlinked runtime path must be rejected before creating service directories"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn descriptor_lock_rejects_symlink_without_changing_target() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-lock-symlink-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        let target = root.join("target");
        fs::write(&target, b"must remain untouched").unwrap();
        symlink(&target, root.join(LOCK_NAME)).unwrap();

        let directory = File::open(&root).unwrap();
        assert!(acquire_instance_lock(&directory).is_err());
        assert_eq!(
            fs::read(&target).unwrap(),
            b"must remain untouched",
            "opening a symlinked lock must not modify its target"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lock_entry_replacement_is_detected_after_acquisition() {
        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-lock-replacement-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        let directory = File::open(&root).unwrap();
        let lock = acquire_instance_lock(&directory).unwrap();
        verify_instance_lock_entry(&directory, &lock).unwrap();

        fs::remove_file(root.join(LOCK_NAME)).unwrap();
        fs::write(root.join(LOCK_NAME), b"replacement").unwrap();

        assert!(
            verify_instance_lock_entry(&directory, &lock).is_err(),
            "a replaced lock directory entry must not be mistaken for the locked inode"
        );

        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn descriptor_socket_binding_survives_directory_path_replacement() {
        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-directory-replacement-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();

        let original = root.join("original");
        let replacement = root.join("replacement");
        let moved = root.join("moved");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();

        let directory = File::open(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        fs::rename(&replacement, &original).unwrap();

        let socket_path = descriptor_path(&directory, "anchor.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        assert!(
            fs::symlink_metadata(moved.join("anchor.sock"))
                .unwrap()
                .file_type()
                .is_socket(),
            "socket must be created in the directory held by the descriptor"
        );
        assert!(
            !original.join("anchor.sock").exists(),
            "replacement directory must not receive the socket"
        );

        drop(listener);
        fs::remove_file(moved.join("anchor.sock")).unwrap();
        drop(directory);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wayland_endpoint_is_resolved_from_a_session_environment() {
        assert_eq!(
            wayland_endpoint_from_environ(
                b"HOME=/home/anon\0XDG_RUNTIME_DIR=/run/user/1000\0WAYLAND_DISPLAY=wayland-1\0"
            ),
            Some(PathBuf::from("/run/user/1000/wayland-1"))
        );
        assert_eq!(
            wayland_endpoint_from_environ(b"WAYLAND_DISPLAY=/tmp/custom-wayland\0"),
            Some(PathBuf::from("/tmp/custom-wayland"))
        );
    }

    #[test]
    fn unusable_session_environments_supply_no_endpoint() {
        // No compositor (a TTY or SSH session).
        assert_eq!(
            wayland_endpoint_from_environ(b"XDG_RUNTIME_DIR=/run/user/1000\0"),
            None
        );
        assert_eq!(
            wayland_endpoint_from_environ(b"WAYLAND_DISPLAY=\0XDG_RUNTIME_DIR=/run/user/1000\0"),
            None
        );
        // A relative name needs an absolute runtime directory.
        assert_eq!(
            wayland_endpoint_from_environ(b"WAYLAND_DISPLAY=wayland-1\0"),
            None
        );
        assert_eq!(
            wayland_endpoint_from_environ(b"WAYLAND_DISPLAY=wayland-1\0XDG_RUNTIME_DIR=run\0"),
            None
        );
        // A relative name may not climb out of the runtime directory.
        assert_eq!(
            wayland_endpoint_from_environ(
                b"WAYLAND_DISPLAY=../other/wayland-0\0XDG_RUNTIME_DIR=/run/user/1000\0"
            ),
            None
        );
    }

    #[test]
    fn only_sockets_owned_by_the_service_user_are_accepted() {
        let root = std::env::temp_dir().join(format!(
            "cvb-endpoint-socket-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        let socket = root.join("wayland-test");
        let _listener = UnixListener::bind(&socket).unwrap();
        let regular = root.join("not-a-socket");
        fs::write(&regular, b"").unwrap();

        assert!(is_own_socket(&socket));
        assert!(!is_own_socket(&regular));
        assert!(!is_own_socket(&root.join("missing")));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn registration_supplies_the_session_compositor_to_the_clipboard() {
        // Simulate this test process as a session under a compositor socket.
        // /proc/self/environ holds the process's initial environment, so the
        // check runs in a child whose environment names the test socket.
        if let Some(socket) = std::env::var_os("CVB_IPC_ENDPOINT_HELPER_SOCKET") {
            let pid = std::process::id() as i32;
            let stream = UnixStream::connect(&socket).unwrap();
            let pidfd = peer_pidfd(&stream).unwrap();
            let endpoint = session_wayland_endpoint(pid, pidfd.as_raw_fd());
            let expected = std::env::var_os("CVB_IPC_ENDPOINT_HELPER_EXPECT").map(PathBuf::from);
            unsafe { libc::_exit(if endpoint == expected { 0 } else { 1 }) }
        }

        let root = std::env::temp_dir().join(format!(
            "cvb-endpoint-session-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        let compositor = root.join("wayland-9");
        let _compositor = UnixListener::bind(&compositor).unwrap();
        // The helper connects to itself through this socket only to obtain a
        // pidfd for its own process, the way the server does for a peer.
        let pidfd_socket = root.join("pidfd.sock");
        let pidfd_listener = UnixListener::bind(&pidfd_socket).unwrap();
        let accept = thread::spawn(move || pidfd_listener.accept().map(|_| ()));

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "master::ipc::tests::registration_supplies_the_session_compositor_to_the_clipboard",
                "--nocapture",
            ])
            .env("CVB_IPC_ENDPOINT_HELPER_SOCKET", &pidfd_socket)
            .env("CVB_IPC_ENDPOINT_HELPER_EXPECT", &compositor)
            .env("XDG_RUNTIME_DIR", &root)
            .env("WAYLAND_DISPLAY", "wayland-9")
            .status()
            .unwrap();
        accept.join().unwrap().unwrap();

        assert!(status.success());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn socket_cleanup_preserves_replacement_socket() {
        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-socket-replacement-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        let directory = File::open(&root).unwrap();
        let socket_path = descriptor_path(&directory, SOCKET_NAME);

        let original = UnixListener::bind(&socket_path).unwrap();
        let original_identity = socket_identity_at(&directory, SOCKET_NAME).unwrap();

        fs::remove_file(root.join(SOCKET_NAME)).unwrap();

        // Keep the unlinked original bound until the replacement exists, so
        // its inode cannot be recycled for the replacement (ext4 reuses freed
        // inode numbers immediately; tmpfs usually does not).
        let replacement = UnixListener::bind(&socket_path).unwrap();
        let replacement_identity = socket_identity_at(&directory, SOCKET_NAME).unwrap();
        drop(original);
        assert_ne!(original_identity, replacement_identity);

        remove_socket_if_identity_at(&directory, SOCKET_NAME, original_identity).unwrap();

        assert_eq!(
            socket_identity_at(&directory, SOCKET_NAME).unwrap(),
            replacement_identity,
            "cleanup must preserve a replacement socket"
        );

        drop(replacement);
        fs::remove_file(root.join(SOCKET_NAME)).unwrap();
        drop(directory);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsafe_runtime_permissions_are_rejected_before_creation() {
        let root = std::env::temp_dir().join(format!(
            "cvb-ipc-runtime-mode-test-{}-{}",
            std::process::id(),
            NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(open_service_directory(&root).is_err());
        assert!(
            !root.join("cvb").exists(),
            "unsafe runtime directory must be rejected before creating service resources"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn frame_header_uses_network_byte_order() {
        let mut stream = UnixStream::pair().unwrap();
        write_frame(&mut stream.0, REGISTER, 0x0102030405060708, &[1, 2, 3]).unwrap();

        let mut header = [0u8; HEADER_SIZE];
        stream.1.read_exact(&mut header).unwrap();

        assert_eq!(&header[0..4], MAGIC);
        assert_eq!(&header[4..6], &VERSION.to_be_bytes());
        assert_eq!(&header[6..8], &REGISTER.to_be_bytes());
        assert_eq!(&header[8..16], &0x0102030405060708u64.to_be_bytes());
        assert_eq!(&header[16..20], &3u32.to_be_bytes());
    }

    #[test]
    fn read_frame_deadlines_bound_registration_and_partial_frames() {
        let timeout = Duration::from_millis(60);

        // An unregistered client that sends nothing must be disconnected.
        let mut idle = UnixStream::pair().unwrap();
        idle.0
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();

        let started = Instant::now();
        let result = read_frame(
            &mut idle.0,
            &AtomicBool::new(false),
            None,
            Some(started + timeout),
            Duration::from_secs(1),
        );

        assert!(result.is_err());
        assert!(started.elapsed() >= timeout);
        assert!(started.elapsed() < Duration::from_secs(1));

        // Sending the beginning of a frame must not reset its deadline.
        let mut partial = UnixStream::pair().unwrap();
        partial
            .0
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        partial.1.write_all(&MAGIC[..1]).unwrap();

        let started = Instant::now();
        let result = read_frame(&mut partial.0, &AtomicBool::new(false), None, None, timeout);

        assert!(result.is_err());
        assert!(started.elapsed() >= timeout);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn registry_binds_sessions_to_connections_and_peer_credentials() {
        let registry = SessionRegistry::default();
        let (id, token) = registry.register(10, 1000, 1234).unwrap();

        assert!(matches!(
            registry.authenticate(10, 1000, 1234, &token).unwrap(),
            Authentication::Authenticated
        ));
        assert!(matches!(
            registry.authenticate(11, 1000, 1234, &token).unwrap(),
            Authentication::NotRegistered
        ));
        assert!(matches!(
            registry.authenticate(10, 1001, 1234, &token).unwrap(),
            Authentication::InvalidToken
        ));
        assert!(matches!(
            registry.authenticate(10, 1000, 5678, &token).unwrap(),
            Authentication::InvalidToken
        ));

        assert_eq!(registry.session_count(), 1);
        assert_eq!(registry.revoke(10).unwrap(), Some(id));
        assert_eq!(registry.session_count(), 0);
    }

    #[test]
    fn registry_isolates_multiple_sessions() {
        let registry = SessionRegistry::default();
        let (first_id, first_token) = registry.register(10, 1000, 1234).unwrap();
        let (second_id, second_token) = registry.register(11, 1000, 5678).unwrap();

        assert_ne!(first_id, second_id);
        assert_ne!(first_token, second_token);
        assert!(matches!(
            registry.authenticate(10, 1000, 1234, &first_token).unwrap(),
            Authentication::Authenticated
        ));
        assert!(matches!(
            registry
                .authenticate(11, 1000, 5678, &second_token)
                .unwrap(),
            Authentication::Authenticated
        ));
        assert!(!matches!(
            registry
                .authenticate(10, 1000, 1234, &second_token)
                .unwrap(),
            Authentication::Authenticated
        ));

        registry.revoke(10).unwrap();
        assert_eq!(registry.session_count(), 1);
        assert!(matches!(
            registry
                .authenticate(11, 1000, 5678, &second_token)
                .unwrap(),
            Authentication::Authenticated
        ));
    }

    #[test]
    fn registry_rejects_duplicate_registration() {
        let registry = SessionRegistry::default();
        registry.register(10, 1000, 1234).unwrap();

        assert!(registry.register(10, 1000, 1234).is_err());
        assert_eq!(registry.session_count(), 1);
    }

    #[test]
    fn registry_revocation_is_idempotent() {
        let registry = SessionRegistry::default();
        registry.register(10, 1000, 1234).unwrap();

        assert!(registry.revoke(10).unwrap().is_some());
        assert_eq!(registry.revoke(10).unwrap(), None);
        assert_eq!(registry.session_count(), 0);
    }

    #[test]
    fn session_retirement_revokes_outstanding_publication_grants() {
        let registry = SessionRegistry::default();
        registry.register(10, 1000, 1234).unwrap();

        let (_, retired) = registry.session_identity(10).unwrap();
        assert!(!retired.load(Ordering::Acquire));

        registry.revoke(10).unwrap();
        assert!(
            retired.load(Ordering::Acquire),
            "retirement must invalidate the session's outstanding grants"
        );
    }

    #[test]
    fn session_guard_revokes_registration_during_unwinding() {
        let registry = Arc::new(SessionRegistry::default());
        registry.register(10, 1000, 1234).unwrap();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe({
            let registry = Arc::clone(&registry);
            move || {
                let _guard = SessionRevocationGuard {
                    registry,
                    connection_id: 10,
                };
                panic!("simulated client worker panic");
            }
        }));

        assert!(result.is_err());
        assert_eq!(registry.session_count(), 0);
    }

    #[test]
    fn client_worker_join_reports_panics() {
        let successful = thread::spawn(|| {});
        assert!(!join_client_worker(successful, "test"));

        let panicking = thread::spawn(|| {
            panic!("simulated client worker panic");
        });
        assert!(join_client_worker(panicking, "test"));
    }

    #[test]
    fn four_real_clients_register_isolate_revoke_and_shutdown() {
        let mut server = TestServer::start();
        let barrier = Arc::new(Barrier::new(4));
        let mut registrations = Vec::new();

        // Connect four independent processes' worth of client connections
        // and release their REGISTER requests simultaneously.
        let mut workers = Vec::new();
        for _ in 0..4 {
            let path = server.path.clone();
            let barrier = Arc::clone(&barrier);

            workers.push(thread::spawn(move || {
                let mut stream = UnixStream::connect(path).unwrap();
                barrier.wait();
                let (id, token) = register_test_client(&mut stream);
                (stream, id, token)
            }));
        }

        for worker in workers {
            registrations.push(worker.join().unwrap());
        }

        assert_eq!(server.registry.session_count(), 4);

        let ids: HashSet<_> = registrations.iter().map(|(_, id, _)| *id).collect();
        let tokens: HashSet<_> = registrations.iter().map(|(_, _, token)| *token).collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(tokens.len(), 4);

        // Each connection can authenticate using only its own token.
        for (stream, _, token) in &mut registrations {
            let response = test_request(stream, PING, 2, token);
            assert_eq!(response.operation, PING | RESPONSE_BIT);
            assert_eq!(
                u16::from_be_bytes(response.payload.try_into().unwrap()),
                STATUS_OK
            );
        }

        // A token from another connection must not authenticate.
        let other_token = registrations[1].2;
        let response = test_request(&mut registrations[0].0, PING, 3, &other_token);
        assert_eq!(
            u16::from_be_bytes(response.payload.try_into().unwrap()),
            STATUS_INVALID_TOKEN
        );

        // Failed authentication must not invalidate the legitimate session.
        let own_token = registrations[0].2;
        let response = test_request(&mut registrations[0].0, PING, 4, &own_token);
        assert_eq!(
            u16::from_be_bytes(response.payload.try_into().unwrap()),
            STATUS_OK
        );

        // Duplicate registration is rejected without replacing the token.
        let response = test_request(&mut registrations[0].0, REGISTER, 5, &[]);
        assert_eq!(
            u16::from_be_bytes(response.payload.try_into().unwrap()),
            STATUS_BAD_REQUEST
        );

        // Explicit unregister revokes only its own session.
        let unregister_token = registrations[1].2;
        let response = test_request(&mut registrations[1].0, UNREGISTER, 6, &unregister_token);
        assert_eq!(
            u16::from_be_bytes(response.payload.try_into().unwrap()),
            STATUS_OK
        );
        wait_for_session_count(&server.registry, 3);

        // Abrupt disconnect also revokes only its own session.
        drop(registrations.remove(2));
        wait_for_session_count(&server.registry, 2);

        // Leave two registered clients connected while the service stops.
        let started = Instant::now();
        server.stop().unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "IPC shutdown took too long: {elapsed:?}"
        );
        assert_eq!(server.registry.session_count(), 0);
    }

    fn inherited_socket_helper(report_fd: libc::c_int, trigger_fd: libc::c_int) -> ! {
        let path = std::env::var_os("CVB_IPC_TEST_SOCKET").expect("missing test socket path");
        let mut stream = UnixStream::connect(path).unwrap();
        let (_, token) = register_test_client(&mut stream);

        // Prepare the complete request before fork. The child must only use
        // async-signal-safe libc operations after inheriting the descriptor.
        let mut frame = Vec::with_capacity(HEADER_SIZE + TOKEN_SIZE);
        frame.extend_from_slice(MAGIC);
        frame.extend_from_slice(&VERSION.to_be_bytes());
        frame.extend_from_slice(&PING.to_be_bytes());
        frame.extend_from_slice(&2u64.to_be_bytes());
        frame.extend_from_slice(&(TOKEN_SIZE as u32).to_be_bytes());
        frame.extend_from_slice(&token);

        let child_pid = unsafe { libc::fork() };
        assert!(child_pid >= 0, "fork failed");

        if child_pid == 0 {
            let mut trigger = 0u8;
            if unsafe { libc::read(trigger_fd, (&mut trigger as *mut u8).cast(), 1) } != 1 {
                unsafe { libc::_exit(2) }
            }

            let socket_fd = stream.as_raw_fd();
            let mut offset = 0;
            while offset < frame.len() {
                let result = unsafe {
                    libc::send(
                        socket_fd,
                        frame[offset..].as_ptr().cast(),
                        frame.len() - offset,
                        libc::MSG_NOSIGNAL,
                    )
                };
                if result <= 0 {
                    break;
                }
                offset += result as usize;
            }

            let mut descriptor = libc::pollfd {
                fd: socket_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            };
            let poll_result = unsafe { libc::poll(&mut descriptor, 1, 5_000) };
            let rejected = if poll_result > 0 {
                let mut response = [0u8; 1];
                let received = unsafe {
                    libc::recv(
                        socket_fd,
                        response.as_mut_ptr().cast(),
                        response.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                received == 0
                    || (received < 0
                        && matches!(
                            io::Error::last_os_error().raw_os_error(),
                            Some(libc::ECONNRESET | libc::EPIPE)
                        ))
                    || descriptor.revents & (libc::POLLHUP | libc::POLLERR) != 0
            } else {
                false
            };

            let result: &[u8] = if rejected {
                b"INHERITED_REJECTED\n"
            } else {
                b"INHERITED_UNEXPECTED\n"
            };
            unsafe {
                libc::write(report_fd, result.as_ptr().cast(), result.len());
                libc::_exit(if rejected { 0 } else { 1 });
            }
        }

        // Give the server time to enter its next blocking socket read
        // while the original peer is still alive.
        thread::sleep(Duration::from_millis(50));

        // Report the child PID through the dedicated pipe. The original
        // process then exits without closing the inherited socket itself.
        let report = format!("INHERITED_PID={child_pid}\n");
        let bytes = report.as_bytes();
        let mut offset = 0;
        while offset < bytes.len() {
            let written = unsafe {
                libc::write(
                    report_fd,
                    bytes[offset..].as_ptr().cast(),
                    bytes.len() - offset,
                )
            };
            if written <= 0 {
                unsafe { libc::_exit(3) }
            }
            offset += written as usize;
        }

        unsafe { libc::_exit(0) }
    }

    #[test]
    fn inherited_socket_does_not_keep_dead_peer_session_alive() {
        if std::env::var_os("CVB_IPC_INHERIT_HELPER").is_some() {
            let report_fd: libc::c_int = std::env::var("CVB_IPC_TEST_REPORT_FD")
                .unwrap()
                .parse()
                .unwrap();
            let trigger_fd: libc::c_int = std::env::var("CVB_IPC_TEST_TRIGGER_FD")
                .unwrap()
                .parse()
                .unwrap();
            inherited_socket_helper(report_fd, trigger_fd);
        }

        let mut server = TestServer::start();

        let mut report_pipe = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(report_pipe.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );

        let report_read = unsafe { File::from_raw_fd(report_pipe[0]) };
        let report_write = report_pipe[1];

        let mut trigger_pipe = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(trigger_pipe.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );

        let trigger_read = trigger_pipe[0];
        let trigger_write = trigger_pipe[1];

        let flags = unsafe { libc::fcntl(report_write, libc::F_GETFD) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(report_write, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
            0
        );

        let flags = unsafe { libc::fcntl(trigger_read, libc::F_GETFD) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(trigger_read, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
            0
        );

        let mut helper = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "master::ipc::tests::inherited_socket_does_not_keep_dead_peer_session_alive",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("CVB_IPC_INHERIT_HELPER", "1")
            .env("CVB_IPC_TEST_SOCKET", &server.path)
            .env("CVB_IPC_TEST_REPORT_FD", report_write.to_string())
            .env("CVB_IPC_TEST_TRIGGER_FD", trigger_read.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        unsafe { libc::close(report_write) };
        unsafe { libc::close(trigger_read) };

        let mut output = std::io::BufReader::new(report_read);
        let mut line = String::new();
        assert!(std::io::BufRead::read_line(&mut output, &mut line).unwrap() > 0);
        assert!(
            line.trim()
                .strip_prefix("INHERITED_PID=")
                .and_then(|pid| pid.parse::<i32>().ok())
                .is_some_and(|pid| pid > 0),
            "helper did not report its inherited child: {line:?}"
        );

        // The original connecting process exits, while its child retains
        // the inherited socket descriptor.
        assert!(helper.wait().unwrap().success());

        // Only now allow the surviving process to attempt authentication.
        assert_eq!(
            unsafe { libc::write(trigger_write, b"x".as_ptr().cast(), 1) },
            1
        );
        unsafe { libc::close(trigger_write) };

        line.clear();
        assert!(std::io::BufRead::read_line(&mut output, &mut line).unwrap() > 0);
        assert_eq!(
            line.trim(),
            "INHERITED_REJECTED",
            "a surviving process reused the dead peer's session"
        );

        assert_eq!(server.registry.session_count(), 0);
        server.stop().unwrap();
    }
}
