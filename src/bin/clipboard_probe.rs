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
