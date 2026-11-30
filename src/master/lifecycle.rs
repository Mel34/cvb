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

    logging::event(
        "started",
        &format!("pid={} status=ready", std::process::id()),
    );

    let signal = signals
        .wait()
        .map_err(|error| format!("unable to wait for shutdown signal: {error}"))?;

    logging::event("stopping", &format!("signal={signal:?}"));

    // Future master-owned workers and IPC resources will be shut down here,
    // before reporting a clean exit.
    logging::event("stopped", "status=clean");

    Ok(())
}
