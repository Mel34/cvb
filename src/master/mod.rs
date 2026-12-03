mod ipc;
mod lifecycle;
mod logging;

pub fn run() -> Result<(), String> {
    lifecycle::run()
}
