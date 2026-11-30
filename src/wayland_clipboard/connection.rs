use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, poll};
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct Global {
    pub name: u32,
    pub interface: String,
    pub version: u32,
}

#[derive(Default)]
struct Discovery {
    globals: Vec<Global>,
    complete: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Discovery {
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
            } => {
                state.globals.push(Global {
                    name,
                    interface,
                    version,
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Discovery {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.complete = true;
        }
    }
}

pub fn discover() -> Result<Vec<Global>, String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("Wayland connection failed: {error}"))?;
    let mut queue = connection.new_event_queue::<Discovery>();
    let handle = queue.handle();
    let display = connection.display();
    let _registry = display.get_registry(&handle, ());
    let _sync = display.sync(&handle, ());
    let mut state = Discovery::default();
    dispatch_until(
        &connection,
        &mut queue,
        &mut state,
        Instant::now() + DISCOVERY_TIMEOUT,
        |state| state.complete,
    )?;

    state.globals.sort_by_key(|global| global.name);
    Ok(state.globals)
}

pub(super) fn dispatch_until<State>(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    complete: impl Fn(&State) -> bool,
) -> Result<(), String> {
    loop {
        queue
            .dispatch_pending(state)
            .map_err(|error| format!("Wayland dispatch failed: {error}"))?;

        if complete(state) {
            return Ok(());
        }

        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| "Wayland event deadline exceeded".to_string())?;

        let Some(guard) = queue.prepare_read() else {
            continue;
        };

        let mut flags = PollFlags::POLLIN;
        match connection.flush() {
            Ok(()) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                flags |= PollFlags::POLLOUT;
            }
            Err(error) => {
                return Err(format!("Wayland flush failed: {error}"));
            }
        }

        let connection_fd = guard.connection_fd();
        let mut fds = [PollFd::new(connection_fd.as_fd(), flags)];
        let timeout = remaining.as_millis().clamp(1, u16::MAX as u128) as u16;

        match poll(&mut fds, timeout) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(format!("Wayland poll failed: {error}")),
        }

        let ready = fds[0].revents().unwrap_or_else(PollFlags::empty);

        if ready.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return Err("Wayland connection disconnected".into());
        }

        if ready.contains(PollFlags::POLLIN) {
            guard
                .read()
                .map_err(|error| format!("Wayland read failed: {error}"))?;
        }
    }
}
