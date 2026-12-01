use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};

use super::logging;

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
    let clipboard = crate::wayland_clipboard::start_supervisor()?;
    let service = super::ipc::Server::start()?;

    logging::event(
        "started",
        &format!("pid={} status=ready", std::process::id()),
    );

    let signal = signals
        .wait()
        .map_err(|error| format!("unable to wait for shutdown signal: {error}"))?;

    logging::event("stopping", &format!("signal={signal:?}"));

    service.shutdown()?;
    clipboard.shutdown()?;

    logging::event("stopped", "status=clean");

    Ok(())
}
