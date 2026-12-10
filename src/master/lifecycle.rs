use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};

use super::logging;
use crate::focus::PublicationGrant;

impl super::ipc::ClipboardOperations for crate::wayland_clipboard::Supervisor {
    fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
        crate::wayland_clipboard::Supervisor::read_text(self)
    }

    fn write_text(&self, bytes: Vec<u8>, grant: PublicationGrant) -> Result<(), String> {
        crate::wayland_clipboard::Supervisor::write_text(self, bytes, grant)
    }

    fn restore_displaced(
        &self,
        digest: [u8; 32],
        grant: PublicationGrant,
    ) -> Result<(), String> {
        crate::wayland_clipboard::Supervisor::restore_displaced(self, digest, grant)
    }

    fn supply_endpoint(&self, path: std::path::PathBuf) {
        crate::wayland_clipboard::Supervisor::supply_endpoint(self, path)
    }
}

pub(super) fn run() -> Result<(), String> {
    // Block termination signals before starting any worker threads. Waiting
    // synchronously avoids asynchronous signal-handler cleanup.
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGINT);
    signals.add(Signal::SIGTERM);

    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&signals), None)
        .map_err(|error| format!("unable to block shutdown signals: {error}"))?;

    // Clipboard availability is optional: its supervisor reconnects in the
    // background and must never prevent authenticated session IPC startup.
    let clipboard = std::sync::Arc::new(crate::wayland_clipboard::start_supervisor()?);
    let service = super::ipc::Server::start(clipboard.clone())?;

    logging::event(
        "started",
        &format!("pid={} status=ready", std::process::id()),
    );

    let signal = signals
        .wait()
        .map_err(|error| format!("unable to wait for shutdown signal: {error}"))?;

    logging::event("stopping", &format!("signal={signal:?}"));

    service.shutdown()?;
    std::sync::Arc::try_unwrap(clipboard)
        .map_err(|_| "clipboard supervisor still has active IPC references".to_string())?
        .shutdown()?;

    logging::event("stopped", "status=clean");

    Ok(())
}
