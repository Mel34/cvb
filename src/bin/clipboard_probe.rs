// The shared bounded transfer definitions are also needed by the
// supervisor compiled into this diagnostic binary.
#[allow(dead_code)]
#[path = "../clipboard_ipc.rs"]
mod clipboard_ipc;

// The focus module provides the publication authorization type carried by
// the shared engine.
#[allow(dead_code)]
#[path = "../focus.rs"]
mod focus;

// The shared module also contains service-only supervisor entry points;
// the diagnostic binary intentionally uses the probe interface instead.
#[allow(dead_code)]
#[path = "../wayland_clipboard/mod.rs"]
mod wayland_clipboard;

fn main() {
    if let Err(error) = wayland_clipboard::run() {
        eprintln!("clipboard_probe: {error}");
        std::process::exit(1);
    }
}
