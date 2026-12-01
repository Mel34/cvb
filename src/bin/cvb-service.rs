#[path = "../master/mod.rs"]
mod master;
#[path = "../wayland_clipboard/mod.rs"]
mod wayland_clipboard;

fn main() {
    if let Err(error) = master::run() {
        eprintln!("CVB_SERVICE event=fatal error={error}");
        std::process::exit(1);
    }
}
