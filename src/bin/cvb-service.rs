#[path = "../master/mod.rs"]
mod master;

fn main() {
    if let Err(error) = master::run() {
        eprintln!("CVB_SERVICE event=fatal error={error}");
        std::process::exit(1);
    }
}
