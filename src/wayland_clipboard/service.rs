use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nix::poll::{PollFd, PollFlags, poll};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use super::connection::{Global, dispatch_until};
use super::protocol::{Preference, Protocol, select};
use super::publication::{MIME_TYPES, Publication};
use super::selection::{
    ext_device, ext_manager, ext_offer, ext_source, wlr_device, wlr_manager, wlr_offer, wlr_source,
};
use super::transfer;
use crate::focus::PublicationGrant;

const REQUEST_CAPACITY: usize = 16;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_READERS: usize = 4;

enum Command {
    Ping(SyncSender<Result<(), String>>),
    ReadText(SyncSender<Result<Option<Vec<u8>>, String>>),
    Snapshot(SyncSender<Result<SelectionSnapshot, String>>),
    /// Production publication. The authorization granted at IPC admission
    /// is carried unchanged and revalidated at the selection boundary; it
    /// is never refreshed while queued.
    WriteText(
        Vec<u8>,
        Option<u64>,
        PublicationGrant,
        SyncSender<Result<(), String>>,
    ),
    /// Diagnostic publication from the standalone clipboard probe. A
    /// production service request can never reach this variant.
    ProbeWrite(Vec<u8>, SyncSender<Result<(), String>>),
    Shutdown(SyncSender<()>),
}

#[derive(Debug)]
struct SelectionSnapshot {
    bytes: Option<Vec<u8>>,
    generation: u64,
    ours: bool,
}

#[derive(Clone)]
enum ReadReply {
    Text(SyncSender<Result<Option<Vec<u8>>, String>>),
    Snapshot(SyncSender<Result<SelectionSnapshot, String>>, u64),
}

impl ReadReply {
    fn send(&self, result: Result<Option<Vec<u8>>, String>) {
        match self {
            Self::Text(reply) => {
                let _ = reply.send(result);
            }
            Self::Snapshot(reply, generation) => {
                // An unreadable offer still has a trustworthy selection
                // generation. We may publish conditionally but cannot promise
                // recovery of text that was never readable.
                let _ = reply.send(Ok(SelectionSnapshot {
                    bytes: result.ok().flatten(),
                    generation: *generation,
                    ours: false,
                }));
            }
        }
    }
}

struct WakeFd(OwnedFd);

impl WakeFd {
    fn new() -> Result<Self, String> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };

        if fd < 0 {
            return Err(format!(
                "clipboard service eventfd failed: {}",
                io::Error::last_os_error()
            ));
        }

        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn notify(&self) -> Result<(), String> {
        let value: u64 = 1;
        let result = unsafe {
            libc::write(
                self.0.as_raw_fd(),
                (&value as *const u64).cast(),
                std::mem::size_of::<u64>(),
            )
        };

        if result == std::mem::size_of::<u64>() as isize {
            return Ok(());
        }

        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Ok(());
        }

        Err(format!("clipboard service wake failed: {error}"))
    }

    fn drain(&self) -> Result<(), String> {
        loop {
            let mut value = 0u64;
            let result = unsafe {
                libc::read(
                    self.0.as_raw_fd(),
                    (&mut value as *mut u64).cast(),
                    std::mem::size_of::<u64>(),
                )
            };

            if result == std::mem::size_of::<u64>() as isize {
                continue;
            }

            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }

            return Err(format!("clipboard service wake read failed: {error}"));
        }
    }
}

#[derive(Default)]
struct RegistryState {
    globals: Vec<Global>,
    synced: bool,
    finished: bool,
    selection_received: bool,
    selection_generation: u64,
    selection: Option<ObjectId>,
    offers: HashMap<ObjectId, Vec<String>>,
    sources: HashMap<ObjectId, ClipboardSource>,
    publications: HashMap<ObjectId, Publication>,
    active_source: Option<ObjectId>,
    active_marker: Option<String>,
}

impl RegistryState {
    fn owns_selection(&self) -> bool {
        self.active_source
            .as_ref()
            .is_some_and(|source| self.sources.contains_key(source))
            && self.active_marker.as_ref().is_some_and(|marker| {
                self.selection
                    .as_ref()
                    .and_then(|selection| self.offers.get(selection))
                    .is_some_and(|types| types.contains(marker))
            })
    }
}

/// A private marker tied to a live source avoids restoring over another owner
/// merely because their clipboard text happens to equal a CVB report.
fn publication_marker() -> Result<String, String> {
    let mut nonce = [0u8; 16];
    let count = unsafe { libc::getrandom(nonce.as_mut_ptr().cast(), nonce.len(), 0) };
    if count != nonce.len() as isize {
        return Err(format!(
            "clipboard publication marker generation failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(format!(
        "application/x-cvb-owned-{:032x}",
        u128::from_ne_bytes(nonce)
    ))
}

enum ClipboardSource {
    Ext(ext_source::ExtDataControlSourceV1),
    Wlr(wlr_source::ZwlrDataControlSourceV1),
}

impl ClipboardSource {
    fn id(&self) -> ObjectId {
        match self {
            Self::Ext(source) => source.id(),
            Self::Wlr(source) => source.id(),
        }
    }

    fn destroy(self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }
}

struct ReaderPermit(Arc<AtomicUsize>);

impl Drop for ReaderPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push(Global {
                name,
                interface,
                version,
            }),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for RegistryState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

wayland_client::delegate_noop!(RegistryState: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(RegistryState: ignore ext_manager::ExtDataControlManagerV1);
wayland_client::delegate_noop!(RegistryState: ignore wlr_manager::ZwlrDataControlManagerV1);

macro_rules! device_dispatch {
    ($device:ident, $device_type:ident, $offer:ident, $offer_type:ident) => {
        impl Dispatch<$device::$device_type, ()> for RegistryState {
            fn event(
                state: &mut Self,
                _: &$device::$device_type,
                event: $device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device::Event::DataOffer { id } => {
                        state.offers.entry(id.id()).or_default();
                    }
                    $device::Event::Selection { id } => {
                        state.selection_received = true;
                        state.selection_generation =
                            state.selection_generation.wrapping_add(1);
                        state.selection = id.as_ref().map(Proxy::id);
                    }
                    $device::Event::Finished => {
                        state.finished = true;
                    }
                    _ => {}
                }
            }

            wayland_client::event_created_child!(RegistryState, $device::$device_type, [
                0 => ($offer::$offer_type, ())
            ]);
        }
    };
}

macro_rules! offer_dispatch {
    ($offer:ident, $offer_type:ident) => {
        impl Dispatch<$offer::$offer_type, ()> for RegistryState {
            fn event(
                state: &mut Self,
                proxy: &$offer::$offer_type,
                event: $offer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer::Event::Offer { mime_type } = event {
                    let types = state.offers.entry(proxy.id()).or_default();
                    if !types.contains(&mime_type) {
                        types.push(mime_type);
                    }
                }
            }
        }
    };
}

offer_dispatch!(ext_offer, ExtDataControlOfferV1);
offer_dispatch!(wlr_offer, ZwlrDataControlOfferV1);

macro_rules! source_dispatch {
    ($source:ident, $source_type:ident) => {
        impl Dispatch<$source::$source_type, ()> for RegistryState {
            fn event(
                state: &mut Self,
                proxy: &$source::$source_type,
                event: $source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source::Event::Send { mime_type, fd } => {
                        if let Some(publication) = state.publications.get(&proxy.id()) {
                            publication.send(&mime_type, fd);
                        }
                    }
                    $source::Event::Cancelled => {
                        let id = proxy.id();
                        if state.active_source.as_ref() == Some(&id) {
                            state.active_source = None;
                            state.active_marker = None;
                        }
                        state.publications.remove(&id);
                        if let Some(source) = state.sources.remove(&id) {
                            source.destroy();
                        }
                    }
                    _ => {}
                }
            }
        }
    };
}

source_dispatch!(ext_source, ExtDataControlSourceV1);
source_dispatch!(wlr_source, ZwlrDataControlSourceV1);

device_dispatch!(
    ext_device,
    ExtDataControlDeviceV1,
    ext_offer,
    ExtDataControlOfferV1
);

device_dispatch!(
    wlr_device,
    ZwlrDataControlDeviceV1,
    wlr_offer,
    ZwlrDataControlOfferV1
);

enum ProtocolObjects {
    Ext {
        _manager: ext_manager::ExtDataControlManagerV1,
        _device: ext_device::ExtDataControlDeviceV1,
    },
    Wlr {
        _manager: wlr_manager::ZwlrDataControlManagerV1,
        _device: wlr_device::ZwlrDataControlDeviceV1,
    },
}

struct Owner {
    connection: Connection,
    queue: EventQueue<RegistryState>,
    state: RegistryState,
    _registry: wl_registry::WlRegistry,
    _seat: wl_seat::WlSeat,
    _protocol: Protocol,
    _objects: ProtocolObjects,
    active_readers: Arc<AtomicUsize>,
}

impl Owner {
    fn connect(preference: Preference, endpoint: &Endpoint) -> Result<Self, String> {
        let connection = match endpoint {
            Endpoint::Environment => Connection::connect_to_env()
                .map_err(|error| format!("Wayland connection failed: {error}"))?,
            Endpoint::Socket(path) => {
                let stream = std::os::unix::net::UnixStream::connect(path).map_err(|error| {
                    format!("Wayland connection to {} failed: {error}", path.display())
                })?;
                Connection::from_socket(stream).map_err(|error| {
                    format!("Wayland connection to {} failed: {error}", path.display())
                })?
            }
        };

        let mut queue = connection.new_event_queue::<RegistryState>();
        let handle = queue.handle();
        let display = connection.display();
        let registry = display.get_registry(&handle, ());
        let _sync = display.sync(&handle, ());
        let mut state = RegistryState::default();

        dispatch_until(
            &connection,
            &mut queue,
            &mut state,
            std::time::Instant::now() + STARTUP_TIMEOUT,
            |state| state.synced,
        )?;

        let protocol = select(&state.globals, preference)?;

        let mut seats = state
            .globals
            .iter()
            .filter(|global| global.interface == "wl_seat" && global.version >= 1);
        let seat_global = seats.next().ok_or("no Wayland seat available")?;
        if seats.next().is_some() {
            return Err("multiple Wayland seats; explicit seat selection required".into());
        }

        let manager_global = state
            .globals
            .iter()
            .find(|global| global.interface == protocol.name() && global.version >= 1)
            .ok_or("data-control manager unavailable")?;

        let seat: wl_seat::WlSeat = registry.bind(seat_global.name, 1, &handle, ());

        let objects = match protocol {
            Protocol::Ext => {
                let manager: ext_manager::ExtDataControlManagerV1 =
                    registry.bind(manager_global.name, 1, &handle, ());
                let device = manager.get_data_device(&seat, &handle, ());
                ProtocolObjects::Ext {
                    _manager: manager,
                    _device: device,
                }
            }
            Protocol::Wlr => {
                let manager: wlr_manager::ZwlrDataControlManagerV1 =
                    registry.bind(manager_global.name, 1, &handle, ());
                let device = manager.get_data_device(&seat, &handle, ());
                ProtocolObjects::Wlr {
                    _manager: manager,
                    _device: device,
                }
            }
        };

        connection
            .flush()
            .map_err(|error| format!("clipboard service startup flush failed: {error}"))?;

        let mut owner = Self {
            connection,
            queue,
            state,
            _registry: registry,
            _seat: seat,
            _protocol: protocol,
            _objects: objects,
            active_readers: Arc::new(AtomicUsize::new(0)),
        };

        dispatch_until(
            &owner.connection,
            &mut owner.queue,
            &mut owner.state,
            std::time::Instant::now() + STARTUP_TIMEOUT,
            |state| state.selection_received || state.finished,
        )?;

        if owner.state.finished {
            return Err("clipboard data-control device finished during startup".into());
        }

        Ok(owner)
    }

    fn run(mut self, receiver: Receiver<Command>, wake: Arc<WakeFd>) -> Result<(), String> {
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|error| format!("clipboard service dispatch failed: {error}"))?;

            if self.state.finished {
                return Err("clipboard data-control device finished".into());
            }

            let mut flags = PollFlags::POLLIN;
            match self.connection.flush() {
                Ok(()) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == io::ErrorKind::WouldBlock =>
                {
                    flags |= PollFlags::POLLOUT;
                }
                Err(error) => {
                    return Err(format!("clipboard service flush failed: {error}"));
                }
            }

            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };

            let connection_fd = guard.connection_fd();
            let mut fds = [
                PollFd::new(connection_fd.as_fd(), flags),
                PollFd::new(wake.0.as_fd(), PollFlags::POLLIN),
            ];

            match poll(&mut fds, u16::MAX) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => {
                    return Err(format!("clipboard service poll failed: {error}"));
                }
            }

            let connection_events = fds[0].revents().unwrap_or_else(PollFlags::empty);
            let wake_events = fds[1].revents().unwrap_or_else(PollFlags::empty);

            if connection_events
                .intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
            {
                return Err("Wayland connection disconnected".into());
            }

            if connection_events.contains(PollFlags::POLLIN) {
                guard
                    .read()
                    .map_err(|error| format!("clipboard service Wayland read failed: {error}"))?;
            } else {
                drop(guard);
            }

            // Apply events already read before evaluating ownership/generation.
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|error| format!("clipboard service dispatch failed: {error}"))?;
            if self.state.finished {
                return Err("clipboard data-control device finished".into());
            }

            if wake_events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
            {
                return Err("clipboard service wake descriptor failed".into());
            }

            if wake_events.contains(PollFlags::POLLIN) {
                wake.drain()?;

                loop {
                    match receiver.try_recv() {
                        Ok(Command::Ping(reply)) => {
                            let _ = reply.send(Ok(()));
                        }
                        Ok(Command::ReadText(reply)) => {
                            self.start_read(ReadReply::Text(reply));
                        }
                        Ok(Command::Snapshot(reply)) => {
                            let generation = self.state.selection_generation;
                            if self.state.owns_selection() {
                                let _ = reply.send(Ok(SelectionSnapshot {
                                    bytes: None,
                                    generation,
                                    ours: true,
                                }));
                            } else {
                                self.start_read(ReadReply::Snapshot(reply, generation));
                            }
                        }
                        Ok(Command::WriteText(bytes, expected_generation, grant, reply)) => {
                            let result = self.start_write(bytes, expected_generation, &grant);
                            let _ = reply.send(result);
                        }
                        Ok(Command::ProbeWrite(bytes, reply)) => {
                            let result = self.start_probe_write(bytes);
                            let _ = reply.send(result);
                        }
                        Ok(Command::Shutdown(reply)) => {
                            let _ = reply.send(());
                            return Ok(());
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return Ok(()),
                    }
                }
            }
        }
    }

    fn start_read(&mut self, reply: ReadReply) {
        let Some(selection) = self.state.selection.clone() else {
            let _ = reply.send(Ok(None));
            return;
        };

        let Some(types) = self.state.offers.get(&selection) else {
            let _ = reply.send(Err("clipboard selection references an unknown offer".into()));
            return;
        };

        let Some(mime_type) = super::selection::preferred_text_type(types).map(str::to_owned)
        else {
            let _ = reply.send(Err(
                "clipboard selection has no supported text MIME type".into()
            ));
            return;
        };

        let mut readers = self.active_readers.load(Ordering::Acquire);
        loop {
            if readers >= MAX_READERS {
                let _ = reply.send(Err("clipboard service reader limit reached".into()));
                return;
            }

            match self.active_readers.compare_exchange_weak(
                readers,
                readers + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => readers = actual,
            }
        }

        let (reader, writer) = match transfer::pipe() {
            Ok(pipe) => pipe,
            Err(error) => {
                self.active_readers.fetch_sub(1, Ordering::AcqRel);
                let _ = reply.send(Err(error));
                return;
            }
        };

        let offer_result = match self._protocol {
            Protocol::Ext => ext_offer::ExtDataControlOfferV1::from_id(&self.connection, selection)
                .map(|offer| offer.receive(mime_type, writer.as_fd())),
            Protocol::Wlr => {
                wlr_offer::ZwlrDataControlOfferV1::from_id(&self.connection, selection)
                    .map(|offer| offer.receive(mime_type, writer.as_fd()))
            }
        };

        if let Err(error) = offer_result {
            self.active_readers.fetch_sub(1, Ordering::AcqRel);
            let _ = reply.send(Err(format!("invalid clipboard offer: {error}")));
            return;
        }

        drop(writer);

        let permit = ReaderPermit(Arc::clone(&self.active_readers));
        let deadline = std::time::Instant::now() + transfer::TIMEOUT;
        let worker_reply = reply.clone();
        if let Err(error) = thread::Builder::new()
            .name("cvb-clipboard-reader".into())
            .spawn(move || {
                let _permit = permit;
                let result = transfer::read(reader, deadline).map(Some);
                let _ = worker_reply.send(result);
            })
        {
            let _ = reply.send(Err(format!(
                "clipboard reader thread startup failed: {error}"
            )));
        }
    }

    /// The final publication boundary. Both conditions must pass:
    ///
    /// * the focus generation — the authorization granted at IPC admission
    ///   must still be valid (the session alive, the evidence current,
    ///   uncontested and well-formed), and
    /// * the selection generation — the clipboard must not have changed
    ///   since the publication snapshot.
    ///
    /// The bound authorization is revalidated here, after preparation and
    /// before selection replacement; a queued request can never acquire a
    /// fresh focus generation instead.
    fn start_write(
        &mut self,
        bytes: Vec<u8>,
        expected_generation: Option<u64>,
        grant: &PublicationGrant,
    ) -> Result<(), String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|error| format!("clipboard service dispatch failed: {error}"))?;
        if expected_generation
            .is_some_and(|generation| generation != self.state.selection_generation)
        {
            return Err("clipboard selection changed during publication snapshot".into());
        }
        if self.state.finished {
            return Err("clipboard data-control device finished".into());
        }
        let publication = Publication::from_bytes(bytes, Duration::from_secs(2))?;
        let marker = publication_marker()?;

        if !grant.remains_authorized() {
            let pid = grant
                .pid()
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            eprintln!(
                "CVB_SERVICE event=publication_denied session={} pid={} phase=selection_boundary",
                grant.session_id(),
                pid
            );
            // Nothing has been created yet: no data source, no selection,
            // no publication resources are left behind.
            return Err(
                "clipboard publication authorization was revoked or is no longer current".into(),
            );
        }

        self.replace_selection(publication, marker)
    }

    /// Diagnostic publication from the standalone clipboard probe. This
    /// path never serves production requests, which must always arrive with
    /// an authorization granted by the authenticated service.
    fn start_probe_write(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        let publication = Publication::from_bytes(bytes, Duration::from_secs(2))?;
        let marker = publication_marker()?;
        self.replace_selection(publication, marker)
    }

    /// Replaces the compositor selection with a prepared publication,
    /// applying the ext-data-control and wlr-data-control device paths.
    fn replace_selection(
        &mut self,
        publication: Publication,
        marker: String,
    ) -> Result<(), String> {
        let handle = self.queue.handle();
        let previous_generation = self.state.selection_generation;

        let source = match &self._objects {
            ProtocolObjects::Ext { _manager, _device } => {
                let source = _manager.create_data_source(&handle, ());
                for mime_type in MIME_TYPES {
                    source.offer((*mime_type).to_owned());
                }
                source.offer(marker.clone());
                _device.set_selection(Some(&source));
                ClipboardSource::Ext(source)
            }
            ProtocolObjects::Wlr { _manager, _device } => {
                let source = _manager.create_data_source(&handle, ());
                for mime_type in MIME_TYPES {
                    source.offer((*mime_type).to_owned());
                }
                source.offer(marker.clone());
                _device.set_selection(Some(&source));
                ClipboardSource::Wlr(source)
            }
        };

        let id = source.id();
        self.state.sources.insert(id.clone(), source);
        self.state.publications.insert(id.clone(), publication);
        self.state.active_source = Some(id);
        self.state.active_marker = Some(marker);

        self.connection
            .flush()
            .map_err(|error| format!("clipboard publication flush failed: {error}"))?;

        dispatch_until(
            &self.connection,
            &mut self.queue,
            &mut self.state,
            std::time::Instant::now() + REQUEST_TIMEOUT,
            |state| {
                (state.selection_generation != previous_generation && state.owns_selection())
                    || state.finished
            },
        )?;

        if self.state.finished {
            return Err("clipboard data-control device finished during publication".into());
        }

        Ok(())
    }
}

pub(super) struct Service {
    sender: SyncSender<Command>,
    wake: Arc<WakeFd>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Service {
    pub(super) fn start(preference: Preference) -> Result<Self, String> {
        Self::start_at(preference, Endpoint::Environment)
    }

    pub(super) fn start_at(preference: Preference, endpoint: Endpoint) -> Result<Self, String> {
        let wake = Arc::new(WakeFd::new()?);
        let (sender, receiver) = mpsc::sync_channel(REQUEST_CAPACITY);
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let thread_wake = Arc::clone(&wake);

        let thread = thread::Builder::new()
            .name("cvb-wayland-clipboard".into())
            .spawn(move || {
                let owner = match Owner::connect(preference, &endpoint) {
                    Ok(owner) => {
                        let _ = ready_sender.send(Ok(()));
                        owner
                    }
                    Err(error) => {
                        let _ = ready_sender.send(Err(error.clone()));
                        return Err(error);
                    }
                };

                owner.run(receiver, thread_wake)
            })
            .map_err(|error| format!("clipboard service thread startup failed: {error}"))?;

        match ready_receiver.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                sender,
                wake,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(error) => {
                drop(thread);
                Err(format!("clipboard service startup timed out: {error}"))
            }
        }
    }

    pub(super) fn ping(&self) -> Result<(), String> {
        let (reply, response) = mpsc::sync_channel(1);

        self.sender
            .try_send(Command::Ping(reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard service is not running".to_string()
                }
            })?;

        self.wake.notify()?;

        response
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(|error| format!("clipboard service request timed out: {error}"))?
    }

    pub(super) fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
        let (reply, response) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::ReadText(reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard service is not running".to_string()
                }
            })?;
        self.wake.notify()?;
        response
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(|error| format!("clipboard read request timed out: {error}"))?
    }

    fn snapshot(&self) -> Result<SelectionSnapshot, String> {
        let (reply, response) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::Snapshot(reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard service is not running".to_string()
                }
            })?;
        self.wake.notify()?;
        response
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(|error| format!("clipboard snapshot timed out: {error}"))?
    }

    /// Diagnostic publication from the standalone clipboard probe; never
    /// used by production service requests, which carry an authorization.
    pub(super) fn write_text(&self, bytes: Vec<u8>) -> Result<(), String> {
        let (reply, response) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::ProbeWrite(bytes, reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard service is not running".to_string()
                }
            })?;
        self.wake.notify()?;
        response
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(|error| format!("clipboard write request timed out: {error}"))?
    }

    /// Authorized publication at the expected selection generation. The
    /// grant is revalidated by the engine at the selection boundary.
    fn write_text_at_generation(
        &self,
        bytes: Vec<u8>,
        expected: u64,
        grant: PublicationGrant,
    ) -> Result<(), String> {
        let (reply, response) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::WriteText(bytes, Some(expected), grant, reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard service is not running".to_string()
                }
            })?;
        self.wake.notify()?;
        response
            .recv_timeout(REQUEST_TIMEOUT)
            .map_err(|error| format!("clipboard write request timed out: {error}"))?
    }

    fn is_finished(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn join_finished(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };

        thread
            .join()
            .map_err(|_| "clipboard service thread panicked".to_string())?
    }

    fn stop(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };

        let (reply, response) = mpsc::sync_channel(1);
        let send_result = self.sender.send(Command::Shutdown(reply));

        if send_result.is_ok() {
            self.wake.notify()?;
            response
                .recv_timeout(REQUEST_TIMEOUT)
                .map_err(|error| format!("clipboard service shutdown timed out: {error}"))?;
        }

        thread
            .join()
            .map_err(|_| "clipboard service thread panicked".to_string())?
    }

    pub(super) fn shutdown(mut self) -> Result<(), String> {
        self.stop()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("CVB: {error}");
        }
    }
}

enum SupervisorRequest {
    ReadText(SyncSender<Result<Option<Vec<u8>>, String>>),
    /// Production publication; the authorization bound at IPC admission is
    /// carried to the engine unchanged, never refreshed while queued.
    WriteText(Vec<u8>, PublicationGrant, SyncSender<Result<(), String>>),
    /// Conditional recovery of displaced content, retaining the restoring
    /// session's original authorization.
    Restore([u8; 32], PublicationGrant, SyncSender<Result<(), String>>),
    /// A session supplied a Wayland endpoint: retry now instead of waiting
    /// out the backoff delay.
    Wake,
}

/// Where the clipboard owner connects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Endpoint {
    /// `WAYLAND_DISPLAY` / `WAYLAND_SOCKET` inherited by cvb-service.
    Environment,
    /// A compositor socket supplied by a registered CVB session, taken from
    /// that session's own environment.
    Socket(std::path::PathBuf),
}

impl Endpoint {
    fn describe(&self) -> String {
        match self {
            Self::Environment => "environment".into(),
            Self::Socket(path) => format!("session:{}", path.display()),
        }
    }
}

/// Endpoints to try, in order. The service's own environment wins when it
/// names a compositor. A systemd user service, however, usually starts before
/// the compositor exports `WAYLAND_DISPLAY` to the user manager and never sees
/// it afterwards, so the endpoint most recently supplied by a registered
/// session is tried next (and alone when the environment names none).
fn endpoint_candidates(
    environment_names_compositor: bool,
    supplied: Option<&std::path::Path>,
) -> Vec<Endpoint> {
    let mut candidates = Vec::new();
    if environment_names_compositor {
        candidates.push(Endpoint::Environment);
    }
    if let Some(path) = supplied {
        candidates.push(Endpoint::Socket(path.to_path_buf()));
    }
    candidates
}

fn environment_names_compositor() -> bool {
    ["WAYLAND_SOCKET", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Try each candidate endpoint in order and start an owner on the first one
/// that accepts the connection.
fn start_first<S, F>(candidates: &[Endpoint], mut start: F) -> Result<(S, Endpoint), String>
where
    F: FnMut(&Endpoint) -> Result<S, String>,
{
    if candidates.is_empty() {
        return Err(
            "no Wayland endpoint: cvb-service has no WAYLAND_DISPLAY and no CVB session \
             has supplied one yet"
                .into(),
        );
    }
    let mut errors = Vec::new();
    for candidate in candidates {
        match start(candidate) {
            Ok(service) => return Ok((service, candidate.clone())),
            Err(error) => errors.push(format!("{}: {error}", candidate.describe())),
        }
    }
    Err(errors.join("; "))
}

#[derive(Default)]
struct RecoveryTracker {
    published: Option<[u8; 32]>,
    displaced: Option<Vec<u8>>,
}

impl RecoveryTracker {
    fn record(&mut self, bytes: &[u8], snapshot: Option<SelectionSnapshot>) {
        self.published = Some(crate::clipboard_ipc::report_digest(bytes));
        if !snapshot.as_ref().is_some_and(|selection| selection.ours) {
            self.displaced = snapshot
                .and_then(|selection| selection.bytes)
                .filter(|previous| !previous.is_empty());
        }
    }

    fn eligible(&self, digest: [u8; 32]) -> bool {
        self.published == Some(digest) && self.displaced.is_some()
    }
}

/// How long a request waits for a connection attempt that is about to
/// happen (a session just supplied an endpoint, or the service just started).
/// Covers the Wayland startup timeout of one attempt.
const ATTEMPT_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct ReadinessState {
    /// A clipboard owner is connected and accepts requests.
    ready: bool,
    /// Connection attempts asked for (service start, each newly supplied
    /// endpoint) and attempts completed. While completed < requested, an
    /// attempt is pending and a request may wait for it instead of failing.
    requested: u64,
    completed: u64,
}

/// Whether the clipboard owner is connected, and whether a connection attempt
/// is pending. A session's first request usually arrives just after its
/// registration supplied the endpoint, before the supervisor has connected;
/// rejecting it would lose the startup context.
struct Readiness {
    state: Mutex<ReadinessState>,
    changed: std::sync::Condvar,
}

impl Readiness {
    fn new() -> Self {
        Self {
            state: Mutex::new(ReadinessState {
                ready: false,
                requested: 1,
                completed: 0,
            }),
            changed: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, ReadinessState>, String> {
        self.state
            .lock()
            .map_err(|_| "clipboard readiness lock poisoned".to_string())
    }

    fn set_ready(&self, ready: bool) -> Result<(), String> {
        self.lock()?.ready = ready;
        self.changed.notify_all();
        Ok(())
    }

    /// Ask for another attempt. Returns false when the owner is connected.
    fn request_attempt(&self) -> bool {
        match self.lock() {
            Ok(mut state) if !state.ready => {
                state.requested += 1;
                true
            }
            _ => false,
        }
    }

    /// Called just before an attempt starts: the attempts requested so far are
    /// the ones it answers.
    fn attempt_target(&self) -> u64 {
        self.lock().map(|state| state.requested).unwrap_or(0)
    }

    fn attempt_finished(&self, target: u64) -> Result<(), String> {
        let mut state = self.lock()?;
        state.completed = state.completed.max(target);
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    /// Wait, at most `limit`, while the owner is not ready but an attempt is
    /// pending. Returns the locked state; the caller checks `ready` and queues
    /// its request under the same lock.
    fn wait_for_pending_attempt(
        &self,
        limit: Duration,
    ) -> Result<std::sync::MutexGuard<'_, ReadinessState>, String> {
        let state = self.lock()?;
        let (state, _) = self
            .changed
            .wait_timeout_while(state, limit, |state| {
                !state.ready && state.completed < state.requested
            })
            .map_err(|_| "clipboard readiness lock poisoned".to_string())?;
        Ok(state)
    }
}

pub(super) struct Supervisor {
    shutdown: Arc<AtomicBool>,
    sender: SyncSender<SupervisorRequest>,
    ready: Arc<Readiness>,
    supplied: Arc<Mutex<Option<std::path::PathBuf>>>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Supervisor {
    pub(super) fn start() -> Result<Self, String> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let (sender, receiver) = mpsc::sync_channel(crate::clipboard_ipc::TRANSFER_QUEUE_CAPACITY);
        let ready = Arc::new(Readiness::new());
        let thread_ready = Arc::clone(&ready);
        let supplied = Arc::new(Mutex::new(None));
        let thread_supplied = Arc::clone(&supplied);
        let thread = thread::Builder::new()
            .name("cvb-wayland-supervisor".into())
            .spawn(move || run_managed(thread_shutdown, receiver, thread_ready, thread_supplied))
            .map_err(|error| format!("clipboard supervisor startup failed: {error}"))?;

        Ok(Self {
            shutdown,
            sender,
            ready,
            supplied,
            thread: Some(thread),
        })
    }

    /// Remember the compositor socket a registered session runs under. It is
    /// used the next time the owner (re)connects; an established connection
    /// is never replaced. While the owner is unavailable, the supervisor is
    /// woken to retry at once.
    pub(super) fn supply_endpoint(&self, path: std::path::PathBuf) {
        let changed = match self.supplied.lock() {
            Ok(mut supplied) => {
                if supplied.as_deref() == Some(path.as_path()) {
                    false
                } else {
                    eprintln!(
                        "CVB_SERVICE event=wayland_endpoint_supplied path={}",
                        path.display()
                    );
                    *supplied = Some(path);
                    true
                }
            }
            Err(_) => false,
        };
        if changed && self.ready.request_attempt() {
            // A full queue already guarantees the supervisor will wake.
            let _ = self.sender.try_send(SupervisorRequest::Wake);
        }
    }

    pub(super) fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
        let (reply, response) = mpsc::sync_channel(1);
        let ready = self.ready.wait_for_pending_attempt(ATTEMPT_WAIT)?;
        if !ready.ready {
            return Err("clipboard owner is unavailable".into());
        }
        self.sender
            .try_send(SupervisorRequest::ReadText(reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard supervisor is stopping".to_string()
                }
            })?;
        drop(ready);
        response
            .recv_timeout(Duration::from_secs(
                crate::clipboard_ipc::TRANSFER_TIMEOUT_SECS,
            ))
            .map_err(|error| format!("clipboard read request timed out: {error}"))?
    }

    pub(super) fn write_text(&self, bytes: Vec<u8>, grant: PublicationGrant) -> Result<(), String> {
        if bytes.len() > crate::clipboard_ipc::MAX_TRANSFER_SIZE {
            return Err("clipboard transfer exceeds maximum size".into());
        }
        let (reply, response) = mpsc::sync_channel(1);
        let ready = self.ready.wait_for_pending_attempt(ATTEMPT_WAIT)?;
        if !ready.ready {
            return Err("clipboard owner is unavailable".into());
        }
        self.sender
            .try_send(SupervisorRequest::WriteText(bytes, grant, reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard supervisor is stopping".to_string()
                }
            })?;
        drop(ready);
        response
            .recv_timeout(Duration::from_secs(
                crate::clipboard_ipc::TRANSFER_TIMEOUT_SECS,
            ))
            .map_err(|error| format!("clipboard write request timed out: {error}"))?
    }

    pub(super) fn restore_displaced(
        &self,
        digest: [u8; 32],
        grant: PublicationGrant,
    ) -> Result<(), String> {
        let (reply, response) = mpsc::sync_channel(1);
        let ready = self.ready.wait_for_pending_attempt(ATTEMPT_WAIT)?;
        if !ready.ready {
            return Err("clipboard owner is unavailable".into());
        }
        self.sender
            .try_send(SupervisorRequest::Restore(digest, grant, reply))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "clipboard service busy".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "clipboard supervisor is stopping".to_string()
                }
            })?;
        drop(ready);
        response
            .recv_timeout(Duration::from_secs(
                crate::clipboard_ipc::TRANSFER_TIMEOUT_SECS,
            ))
            .map_err(|error| format!("clipboard restore timed out: {error}"))?
    }

    pub(super) fn shutdown(mut self) -> Result<(), String> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), String> {
        self.shutdown.store(true, Ordering::Release);

        let Some(thread) = self.thread.take() else {
            return Ok(());
        };

        thread
            .join()
            .map_err(|_| "clipboard supervisor thread panicked".to_string())?
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("CVB_SERVICE event=clipboard_supervisor_shutdown_error error={error}");
        }
    }
}

const MIN_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(8);
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct RetryBackoff {
    next: Duration,
    minimum: Duration,
    maximum: Duration,
}

impl Default for RetryBackoff {
    fn default() -> Self {
        Self::new(MIN_RETRY, MAX_RETRY)
    }
}

impl RetryBackoff {
    fn new(minimum: Duration, maximum: Duration) -> Self {
        Self {
            next: minimum,
            minimum,
            maximum,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.maximum);
        delay
    }

    fn reset(&mut self) {
        self.next = self.minimum;
    }
}

trait ManagedClipboard {
    fn is_finished(&self) -> bool;
    fn join_finished(&mut self) -> Result<(), String>;
    fn shutdown(&mut self) -> Result<(), String>;
    fn read_text(&self) -> Result<Option<Vec<u8>>, String>;
    fn snapshot(&self) -> Result<SelectionSnapshot, String> {
        Err("clipboard snapshot unavailable".into())
    }
    /// Authorized publication at the native engine boundary. There is no
    /// authorization-free fallback: an owner that cannot validate the grant
    /// must reject the publication.
    fn write_text_at_generation(
        &self,
        bytes: Vec<u8>,
        expected: u64,
        grant: &PublicationGrant,
    ) -> Result<(), String>;
}

impl ManagedClipboard for Service {
    fn is_finished(&self) -> bool {
        self.is_finished()
    }

    fn join_finished(&mut self) -> Result<(), String> {
        self.join_finished()
    }

    fn shutdown(&mut self) -> Result<(), String> {
        self.stop()
    }

    fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
        Service::read_text(self)
    }

    fn snapshot(&self) -> Result<SelectionSnapshot, String> {
        Service::snapshot(self)
    }

    fn write_text_at_generation(
        &self,
        bytes: Vec<u8>,
        expected: u64,
        grant: &PublicationGrant,
    ) -> Result<(), String> {
        Service::write_text_at_generation(self, bytes, expected, grant.clone())
    }
}

fn run_managed(
    shutdown: Arc<AtomicBool>,
    requests: Receiver<SupervisorRequest>,
    ready: Arc<Readiness>,
    supplied: Arc<Mutex<Option<std::path::PathBuf>>>,
) -> Result<(), String> {
    run_managed_with(
        shutdown,
        requests,
        ready,
        move || {
            let supplied = supplied
                .lock()
                .map_err(|_| "clipboard endpoint lock poisoned".to_string())?
                .clone();
            let candidates =
                endpoint_candidates(environment_names_compositor(), supplied.as_deref());
            let (service, endpoint) = start_first(&candidates, |endpoint| {
                Service::start_at(Preference::Auto, endpoint.clone())
            })?;
            eprintln!(
                "CVB_SERVICE event=clipboard_endpoint endpoint={}",
                endpoint.describe()
            );
            Ok(service)
        },
        MIN_RETRY,
        MAX_RETRY,
        CHECK_INTERVAL,
    )
}

fn run_managed_with<S, F>(
    shutdown: Arc<AtomicBool>,
    requests: Receiver<SupervisorRequest>,
    ready: Arc<Readiness>,
    mut start: F,
    minimum_retry: Duration,
    maximum_retry: Duration,
    check_interval: Duration,
) -> Result<(), String>
where
    S: ManagedClipboard,
    F: FnMut() -> Result<S, String>,
{
    let mut retry = RetryBackoff::new(minimum_retry, maximum_retry);

    while !shutdown.load(Ordering::Acquire) {
        let target = ready.attempt_target();
        let attempt = start();
        if attempt.is_ok() {
            ready.set_ready(true)?;
        }
        ready.attempt_finished(target)?;
        match attempt {
            Ok(mut service) => {
                eprintln!("CVB_SERVICE event=clipboard_ready protocol=auto");
                retry.reset();
                // Recovery state is tied to this compositor connection only.
                let mut recovery = RecoveryTracker::default();

                while !shutdown.load(Ordering::Acquire) && !service.is_finished() {
                    match requests.recv_timeout(check_interval) {
                        Ok(SupervisorRequest::ReadText(reply)) => {
                            let _ = reply.send(service.read_text());
                        }
                        Ok(SupervisorRequest::WriteText(bytes, grant, reply)) => {
                            // The snapshot before publication preserves the
                            // selection-generation protection; the original
                            // authorization travels to the engine unchanged.
                            let snapshot = service.snapshot();
                            let result = match snapshot.as_ref() {
                                Ok(selection) => service.write_text_at_generation(
                                    bytes.clone(),
                                    selection.generation,
                                    &grant,
                                ),
                                Err(error) => Err(error.clone()),
                            };
                            if result.is_ok() {
                                recovery.record(&bytes, snapshot.ok());
                            }
                            let _ = reply.send(result);
                        }
                        Ok(SupervisorRequest::Restore(digest, grant, reply)) => {
                            let result = if recovery.eligible(digest) {
                                match service.snapshot() {
                                    Ok(selection) if selection.ours => {
                                        let previous =
                                            recovery.displaced.as_ref().unwrap().clone();
                                        // Recovery retains the original
                                        // authorization; it never mints a
                                        // fresh one.
                                        let result = service.write_text_at_generation(
                                            previous,
                                            selection.generation,
                                            &grant,
                                        );
                                        if result.is_ok() {
                                            recovery = RecoveryTracker::default();
                                        }
                                        result
                                    }
                                    Ok(_) => {
                                        recovery = RecoveryTracker::default();
                                        Ok(())
                                    }
                                    Err(error) => Err(error),
                                }
                            } else {
                                Ok(())
                            };
                            let _ = reply.send(result);
                        }
                        Ok(SupervisorRequest::Wake) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            if shutdown.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                }

                ready.set_ready(false)?;
                if shutdown.load(Ordering::Acquire) {
                    if let Err(error) = service.shutdown() {
                        // A compositor may disappear at the same moment as
                        // service shutdown. The supervisor is already stopping;
                        // report the condition without turning it into a fatal
                        // cvb-service failure.
                        eprintln!("CVB_SERVICE event=clipboard_shutdown_notice error={error}");
                    }
                    return Ok(());
                }

                if let Err(error) = service.join_finished() {
                    eprintln!("CVB_SERVICE event=clipboard_disconnected error={error}");
                } else {
                    eprintln!("CVB_SERVICE event=clipboard_stopped reason=owner_exited");
                }
                // Requests admitted just before readiness was revoked must
                // fail here, never survive a compositor reconnect.
                while let Ok(request) = requests.try_recv() {
                    match request {
                        SupervisorRequest::ReadText(reply) => {
                            let _ = reply.send(Err("clipboard owner disconnected".into()));
                        }
                        SupervisorRequest::WriteText(_, _, reply) => {
                            let _ = reply.send(Err("clipboard owner disconnected".into()));
                        }
                        SupervisorRequest::Restore(_, _, reply) => {
                            let _ = reply.send(Err("clipboard owner disconnected".into()));
                        }
                        SupervisorRequest::Wake => {}
                    }
                }
            }
            Err(error) => {
                eprintln!("CVB_SERVICE event=clipboard_unavailable error={error}");
            }
        }

        let retry_delay = retry.next_delay();
        let deadline = std::time::Instant::now() + retry_delay;
        while std::time::Instant::now() < deadline && !shutdown.load(Ordering::Acquire) {
            let interval =
                check_interval.min(deadline.saturating_duration_since(std::time::Instant::now()));
            match requests.recv_timeout(interval) {
                Ok(SupervisorRequest::ReadText(reply)) => {
                    let _ = reply.send(Err("clipboard owner is unavailable".into()));
                }
                Ok(SupervisorRequest::WriteText(_, _, reply)) => {
                    let _ = reply.send(Err("clipboard owner is unavailable".into()));
                }
                Ok(SupervisorRequest::Restore(_, _, reply)) => {
                    let _ = reply.send(Err("clipboard owner is unavailable".into()));
                }
                // A newly supplied endpoint: stop waiting and retry now.
                Ok(SupervisorRequest::Wake) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    Ok(())
}

pub(super) fn lifecycle_check(preference: Preference) -> Result<(), String> {
    let service = Service::start(preference)?;
    service.ping()?;
    service.shutdown()?;
    println!("Native clipboard service startup, request dispatch and shutdown passed");
    Ok(())
}

pub(super) fn serve(preference: Preference, bytes: Vec<u8>) -> Result<(), String> {
    let mut signal_set = unsafe { std::mem::zeroed::<libc::sigset_t>() };

    if unsafe { libc::sigemptyset(&mut signal_set) } != 0
        || unsafe { libc::sigaddset(&mut signal_set, libc::SIGINT) } != 0
    {
        return Err(format!(
            "clipboard signal configuration failed: {}",
            io::Error::last_os_error()
        ));
    }

    let mut previous_set = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let mask_result =
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signal_set, &mut previous_set) };
    if mask_result != 0 {
        return Err(format!(
            "clipboard SIGINT blocking failed: {}",
            io::Error::from_raw_os_error(mask_result)
        ));
    }

    let result = (|| {
        let service = Service::start(preference)?;
        service.write_text(bytes)?;

        eprintln!("CVB native clipboard serving selection; press Ctrl+C to stop");

        let mut received_signal = 0;
        let wait_result = unsafe { libc::sigwait(&signal_set, &mut received_signal) };
        if wait_result != 0 {
            return Err(format!(
                "clipboard signal wait failed: {}",
                io::Error::from_raw_os_error(wait_result)
            ));
        }

        service.shutdown()
    })();

    let restore_result =
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &previous_set, std::ptr::null_mut()) };

    if restore_result != 0 {
        return Err(format!(
            "clipboard signal mask restoration failed: {}",
            io::Error::from_raw_os_error(restore_result)
        ));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_tracker_keeps_displaced_text_across_own_reports() {
        let mut tracker = RecoveryTracker::default();
        tracker.record(
            b"first",
            Some(SelectionSnapshot {
                bytes: Some(b"echo original".to_vec()),
                generation: 1,
                ours: false,
            }),
        );
        tracker.record(
            b"second",
            Some(SelectionSnapshot {
                bytes: None,
                generation: 2,
                ours: true,
            }),
        );
        assert_eq!(
            tracker.displaced.as_deref(),
            Some(b"echo original".as_slice())
        );
        assert!(tracker.eligible(crate::clipboard_ipc::report_digest(b"second")));
        assert!(!tracker.eligible(crate::clipboard_ipc::report_digest(b"first")));
        tracker.record(b"third", None);
        assert!(tracker.displaced.is_none());
    }

    #[test]
    fn private_marker_is_unique_for_each_publication() {
        let marker = publication_marker().unwrap();
        assert!(marker.starts_with("application/x-cvb-owned-"));
        assert_ne!(marker, publication_marker().unwrap());
    }

    #[test]
    fn request_queue_is_bounded() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let (reply, _response) = mpsc::sync_channel(1);

        sender.try_send(Command::Ping(reply)).unwrap();

        let (reply, _response) = mpsc::sync_channel(1);
        assert!(matches!(
            sender.try_send(Command::Ping(reply)),
            Err(mpsc::TrySendError::Full(_))
        ));
    }

    #[test]
    fn wake_descriptor_can_be_notified_and_drained() {
        let wake = WakeFd::new().unwrap();
        wake.notify().unwrap();
        wake.drain().unwrap();
        wake.notify().unwrap();
        wake.drain().unwrap();
    }

    #[test]
    fn retry_backoff_grows_exponentially_and_caps() {
        let mut retry = RetryBackoff::default();

        assert_eq!(retry.next_delay(), Duration::from_secs(1));
        assert_eq!(retry.next_delay(), Duration::from_secs(2));
        assert_eq!(retry.next_delay(), Duration::from_secs(4));
        assert_eq!(retry.next_delay(), Duration::from_secs(8));
        assert_eq!(retry.next_delay(), Duration::from_secs(8));
        assert_eq!(retry.next_delay(), Duration::from_secs(8));
    }

    #[test]
    fn successful_connection_resets_retry_backoff() {
        let mut retry = RetryBackoff::default();

        assert_eq!(retry.next_delay(), Duration::from_secs(1));
        assert_eq!(retry.next_delay(), Duration::from_secs(2));
        assert_eq!(retry.next_delay(), Duration::from_secs(4));

        retry.reset();

        assert_eq!(retry.next_delay(), Duration::from_secs(1));
    }

    #[test]
    fn supervisor_revalidates_grants_at_the_boundary_after_the_queue() {
        let dir = std::env::temp_dir().join(format!(
            "cvb-supervisor-grant-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let mut registry = crate::focus::FocusRegistry::with_dir(
            dir.clone(),
            std::process::id(),
        )
        .unwrap();
        registry.handle(crate::focus::FocusEvent::In);
        let epoch = crate::focus::PublicationEpoch::observe(&dir, std::process::id()).unwrap();

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::sync_channel(4);
        let ready = Arc::new(Readiness::new());
        let boundary = Arc::new(Mutex::new(Vec::new()));

        let supervisor_shutdown = Arc::clone(&shutdown);
        let supervisor_ready = Arc::clone(&ready);
        let supervisor_boundary = Arc::clone(&boundary);
        let supervisor = thread::spawn(move || {
            let shutdowns = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&supervisor_boundary);
            run_managed_with(
                supervisor_shutdown,
                receiver,
                supervisor_ready,
                move || {
                    Ok(FakeClipboard {
                        finished: false,
                        shutdowns: Arc::clone(&shutdowns),
                        grants: Arc::clone(&observed),
                    })
                },
                Duration::from_millis(1),
                Duration::from_millis(2),
                Duration::from_millis(1),
            )
        });

        let state = ready
            .wait_for_pending_attempt(Duration::from_secs(5))
            .unwrap();
        assert!(state.ready, "the managed owner must be connected first");
        drop(state);

        // A deliberate action publishes through the queue: its grant is
        // bound to the session and stays valid without focus evidence.
        let explicit = PublicationGrant::new_explicit(7, Arc::new(AtomicBool::new(false)));
        let (reply, response) = mpsc::sync_channel(1);
        sender
            .send(SupervisorRequest::WriteText(
                b"deliberate".to_vec(),
                explicit,
                reply,
            ))
            .unwrap();
        let result = response.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(*boundary.lock().unwrap(), vec![true]);

        // An automatic publication whose focus generation ended while it
        // waited in the queue: the boundary rejects the stale grant, and
        // nothing refreshed it on the way through.
        let stale = PublicationGrant::new(
            7,
            Arc::new(AtomicBool::new(false)),
            epoch,
            dir.clone(),
        );
        registry.handle(crate::focus::FocusEvent::Out);
        assert!(!stale.remains_authorized());

        let (reply, response) = mpsc::sync_channel(1);
        sender
            .send(SupervisorRequest::WriteText(
                b"stale automatic".to_vec(),
                stale,
                reply,
            ))
            .unwrap();
        let result = response.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            result.is_err(),
            "a stale focus-generation grant must be rejected at the boundary"
        );
        assert_eq!(*boundary.lock().unwrap(), vec![true, false]);

        shutdown.store(true, Ordering::Release);
        supervisor.join().unwrap().unwrap();
        drop(sender);

        drop(registry);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FakeClipboard {
        finished: bool,
        shutdowns: Arc<AtomicUsize>,
        /// Grants observed at the publication boundary.
        grants: Arc<Mutex<Vec<bool>>>,
    }

    impl FakeClipboard {
        fn new(finished: bool, shutdowns: Arc<AtomicUsize>) -> Self {
            Self {
                finished,
                shutdowns,
                grants: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl ManagedClipboard for FakeClipboard {
        fn is_finished(&self) -> bool {
            self.finished
        }

        fn join_finished(&mut self) -> Result<(), String> {
            Err("simulated compositor disconnect".into())
        }

        fn shutdown(&mut self) -> Result<(), String> {
            self.shutdowns.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }

        fn snapshot(&self) -> Result<SelectionSnapshot, String> {
            Ok(SelectionSnapshot {
                bytes: None,
                generation: 1,
                ours: false,
            })
        }

        fn write_text_at_generation(
            &self,
            _bytes: Vec<u8>,
            _expected: u64,
            grant: &PublicationGrant,
        ) -> Result<(), String> {
            // Faithful to the engine contract: the grant is revalidated at
            // the selection boundary, and an owner that cannot validate it
            // rejects the publication.
            let authorized = grant.remains_authorized();
            self.grants.lock().unwrap().push(authorized);
            if authorized {
                Ok(())
            } else {
                Err(
                    "clipboard publication authorization was revoked or is no longer current"
                        .into(),
                )
            }
        }
    }

    #[test]
    fn supervisor_reconnects_after_clipboard_owner_disconnects() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let start_shutdown = Arc::clone(&shutdown);
        let start_attempts = Arc::clone(&attempts);
        let service_shutdowns = Arc::clone(&shutdowns);

        let (_request_sender, request_receiver) = mpsc::sync_channel(1);
        let ready = Arc::new(Readiness::new());
        run_managed_with(
            Arc::clone(&shutdown),
            request_receiver,
            ready,
            move || {
                let attempt = start_attempts.fetch_add(1, Ordering::AcqRel);
                if attempt == 0 {
                    Ok(FakeClipboard::new(true, Arc::clone(&service_shutdowns)))
                } else {
                    // Model a successful reconnect, then request supervisor
                    // shutdown while the replacement owner is healthy.
                    start_shutdown.store(true, Ordering::Release);
                    Ok(FakeClipboard::new(false, Arc::clone(&service_shutdowns)))
                }
            },
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_millis(1),
        )
        .unwrap();

        assert_eq!(attempts.load(Ordering::Acquire), 2);
        assert_eq!(shutdowns.load(Ordering::Acquire), 1);
    }

    #[test]
    fn service_environment_is_preferred_and_session_endpoint_is_the_fallback() {
        let supplied = std::path::Path::new("/run/user/1000/wayland-1");

        assert_eq!(
            endpoint_candidates(true, Some(supplied)),
            vec![
                Endpoint::Environment,
                Endpoint::Socket(supplied.to_path_buf())
            ]
        );
        assert_eq!(
            endpoint_candidates(false, Some(supplied)),
            vec![Endpoint::Socket(supplied.to_path_buf())]
        );
        assert_eq!(endpoint_candidates(true, None), vec![Endpoint::Environment]);
        assert!(endpoint_candidates(false, None).is_empty());
    }

    #[test]
    fn missing_endpoint_is_reported_without_a_connection_attempt() {
        let mut attempts = 0;
        let error = start_first::<(), _>(&[], |_| {
            attempts += 1;
            Ok(())
        })
        .unwrap_err();

        assert_eq!(attempts, 0);
        assert!(error.contains("no CVB session has supplied one"), "{error}");
    }

    #[test]
    fn failed_environment_falls_through_to_the_session_endpoint() {
        let supplied = std::path::PathBuf::from("/run/user/1000/wayland-1");
        let candidates = vec![Endpoint::Environment, Endpoint::Socket(supplied.clone())];

        let (value, endpoint) = start_first(&candidates, |endpoint| match endpoint {
            Endpoint::Environment => Err("Could not find wayland compositor".to_string()),
            Endpoint::Socket(_) => Ok(7),
        })
        .unwrap();

        assert_eq!(value, 7);
        assert_eq!(endpoint, Endpoint::Socket(supplied));
    }

    #[test]
    fn all_failed_endpoints_are_named_in_the_error() {
        let candidates = vec![
            Endpoint::Environment,
            Endpoint::Socket("/run/user/1000/wayland-1".into()),
        ];
        let error = start_first::<(), _>(&candidates, |_| Err("refused".to_string())).unwrap_err();

        assert!(error.contains("environment: refused"), "{error}");
        assert!(
            error.contains("session:/run/user/1000/wayland-1: refused"),
            "{error}"
        );
    }

    #[test]
    fn wake_request_cuts_the_retry_delay_short() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let start_shutdown = Arc::clone(&shutdown);
        let start_attempts = Arc::clone(&attempts);
        let service_shutdowns = Arc::clone(&shutdowns);

        let (request_sender, request_receiver) = mpsc::sync_channel(1);
        let ready = Arc::new(Readiness::new());
        // The first attempt fails and would wait a full minute. The wake
        // request queued below must end that wait at once.
        request_sender.send(SupervisorRequest::Wake).unwrap();
        let started = std::time::Instant::now();

        run_managed_with(
            Arc::clone(&shutdown),
            request_receiver,
            ready,
            move || {
                if start_attempts.fetch_add(1, Ordering::AcqRel) == 0 {
                    Err("no Wayland endpoint".to_string())
                } else {
                    start_shutdown.store(true, Ordering::Release);
                    Ok(FakeClipboard::new(false, Arc::clone(&service_shutdowns)))
                }
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_millis(1),
        )
        .unwrap();

        assert_eq!(attempts.load(Ordering::Acquire), 2);
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(request_sender);
    }

    #[test]
    fn supplying_an_endpoint_wakes_an_unavailable_supervisor_once() {
        let supervisor = Supervisor::start().unwrap();
        let path = std::path::PathBuf::from("/nonexistent/cvb-test-wayland-0");

        supervisor.supply_endpoint(path.clone());
        supervisor.supply_endpoint(path.clone());

        assert_eq!(
            supervisor.supplied.lock().unwrap().as_deref(),
            Some(path.as_path())
        );
        supervisor.shutdown().unwrap();
    }

    #[test]
    fn request_waits_for_the_pending_first_attempt_and_sees_its_success() {
        let readiness = Arc::new(Readiness::new());
        let supervisor = Arc::clone(&readiness);
        let attempt = thread::spawn(move || {
            let target = supervisor.attempt_target();
            thread::sleep(Duration::from_millis(100));
            supervisor.set_ready(true).unwrap();
            supervisor.attempt_finished(target).unwrap();
        });

        let started = std::time::Instant::now();
        let state = readiness
            .wait_for_pending_attempt(Duration::from_secs(5))
            .unwrap();
        assert!(state.ready);
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(state);
        attempt.join().unwrap();
    }

    #[test]
    fn request_does_not_wait_when_no_attempt_is_pending() {
        let readiness = Readiness::new();
        let target = readiness.attempt_target();
        readiness.attempt_finished(target).unwrap();

        let started = std::time::Instant::now();
        let state = readiness
            .wait_for_pending_attempt(Duration::from_secs(5))
            .unwrap();
        assert!(!state.ready);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn failed_attempt_releases_waiting_requests_promptly() {
        let readiness = Arc::new(Readiness::new());
        let supervisor = Arc::clone(&readiness);
        let attempt = thread::spawn(move || {
            let target = supervisor.attempt_target();
            thread::sleep(Duration::from_millis(50));
            supervisor.attempt_finished(target).unwrap();
        });

        let started = std::time::Instant::now();
        let state = readiness
            .wait_for_pending_attempt(Duration::from_secs(5))
            .unwrap();
        assert!(!state.ready);
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(state);
        attempt.join().unwrap();
    }

    #[test]
    fn endpoint_supplied_during_an_attempt_keeps_requests_waiting_for_the_next() {
        let readiness = Readiness::new();
        // An attempt starts without the endpoint...
        let first = readiness.attempt_target();
        // ...a session supplies one while it runs...
        assert!(readiness.request_attempt());
        // ...and the first attempt fails.
        readiness.attempt_finished(first).unwrap();

        let state = readiness.lock().unwrap();
        assert!(state.completed < state.requested);
        drop(state);

        let second = readiness.attempt_target();
        readiness.set_ready(true).unwrap();
        readiness.attempt_finished(second).unwrap();
        let state = readiness
            .wait_for_pending_attempt(Duration::from_secs(5))
            .unwrap();
        assert!(state.ready);
        drop(state);
        assert!(!readiness.request_attempt());
    }

    #[test]
    fn supervisor_answers_a_request_made_while_its_attempt_runs() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let start_shutdowns = Arc::clone(&shutdowns);
        let (_request_sender, request_receiver) = mpsc::sync_channel(1);
        let ready = Arc::new(Readiness::new());
        let waiter_ready = Arc::clone(&ready);
        let supervisor_shutdown = Arc::clone(&shutdown);

        let supervisor = thread::spawn(move || {
            run_managed_with(
                supervisor_shutdown,
                request_receiver,
                ready,
                move || {
                    // A slow but successful compositor connection.
                    thread::sleep(Duration::from_millis(150));
                    Ok(FakeClipboard::new(false, Arc::clone(&start_shutdowns)))
                },
                Duration::from_millis(1),
                Duration::from_millis(2),
                Duration::from_millis(1),
            )
        });

        let state = waiter_ready
            .wait_for_pending_attempt(Duration::from_secs(5))
            .unwrap();
        assert!(state.ready, "the request must see the connection, not fail");
        drop(state);

        shutdown.store(true, Ordering::Release);
        supervisor.join().unwrap().unwrap();
        assert_eq!(shutdowns.load(Ordering::Acquire), 1);
    }

    #[test]
    fn supervisor_starts_and_stops_without_synchronous_wayland_setup() {
        let supervisor = Supervisor::start().unwrap();
        supervisor.shutdown().unwrap();
    }
}
