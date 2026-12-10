#[path = "../master/mod.rs"]
mod master;
// Shared transfer primitives are integrated into the server in Phase 2.
#[allow(dead_code)]
#[path = "../clipboard_ipc.rs"]
mod clipboard_ipc;
// The focus module defines the publication authorization the service owns
// and the native engine revalidates at the selection boundary.
#[allow(dead_code)]
#[path = "../focus.rs"]
mod focus;
// The shared module also contains probe-only entry points; the service binary
// intentionally uses only the managed supervisor and its production engine.
#[allow(dead_code)]
#[path = "../wayland_clipboard/mod.rs"]
mod wayland_clipboard;

fn main() {
    if let Err(error) = master::run() {
        eprintln!("CVB_SERVICE event=fatal error={error}");
        std::process::exit(1);
    }
}
