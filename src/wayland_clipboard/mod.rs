mod connection;
mod protocol;
mod publication;
mod selection;
mod service;
mod transfer;

use crate::focus::PublicationGrant;

pub struct Supervisor(service::Supervisor);

pub fn start_supervisor() -> Result<Supervisor, String> {
    service::Supervisor::start().map(Supervisor)
}

impl Supervisor {
    pub fn read_text(&self) -> Result<Option<Vec<u8>>, String> {
        self.0.read_text()
    }

    /// Authorized publication: the grant bound at IPC admission travels to
    /// the native engine unchanged and is revalidated at the selection
    /// boundary.
    pub fn write_text(&self, bytes: Vec<u8>, grant: PublicationGrant) -> Result<(), String> {
        self.0.write_text(bytes, grant)
    }

    /// Conditional recovery of displaced content under the restoring
    /// session's original authorization.
    pub fn restore_displaced(
        &self,
        digest: [u8; 32],
        grant: PublicationGrant,
    ) -> Result<(), String> {
        self.0.restore_displaced(digest, grant)
    }

    pub fn supply_endpoint(&self, path: std::path::PathBuf) {
        self.0.supply_endpoint(path)
    }

    pub fn shutdown(self) -> Result<(), String> {
        self.0.shutdown()
    }
}

pub fn run() -> Result<(), String> {
    use std::io::{Read, Write};

    let mut args = std::env::args().skip(1);
    let mut requested = protocol::Preference::Auto;
    let mut command = args.next();

    if command.as_deref() == Some("--protocol") {
        requested = match args.next().as_deref() {
            Some("auto") => protocol::Preference::Auto,
            Some("ext") => protocol::Preference::Ext,
            Some("wlr") => protocol::Preference::Wlr,
            _ => return Err("expected --protocol auto|ext|wlr".into()),
        };
        command = args.next();
    }

    if !matches!(
        command.as_deref(),
        Some(
            "info"
                | "types"
                | "read"
                | "write"
                | "service"
                | "service-read"
                | "service-write"
                | "service-serve"
        )
    ) || args.next().is_some()
    {
        return Err(
            "usage: clipboard_probe [--protocol auto|ext|wlr] info|types|read|write|service|service-read|service-write|service-serve".into(),
        );
    }

    if command.as_deref() == Some("service") {
        return service::lifecycle_check(requested);
    }

    if command.as_deref() == Some("service-read") {
        let service = service::Service::start(requested)?;
        let result = service.read_text()?;
        if let Some(bytes) = result {
            std::io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|error| format!("clipboard stdout write failed: {error}"))?;
        }
        return service.shutdown();
    }

    if command.as_deref() == Some("service-write") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("clipboard stdin read failed: {error}"))?;

        let service = service::Service::start(requested)?;
        service.write_text(bytes)?;
        return service.shutdown();
    }

    if command.as_deref() == Some("service-serve") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("clipboard stdin read failed: {error}"))?;

        return service::serve(requested, bytes);
    }

    if command.as_deref() == Some("write") {
        return selection::publish(requested);
    }

    if command.as_deref() == Some("types") {
        return selection::inspect(requested, false);
    }

    if command.as_deref() == Some("read") {
        return selection::inspect(requested, true);
    }

    let globals = connection::discover()?;

    for global in &globals {
        println!(
            "{} version={} name={}",
            global.interface, global.version, global.name
        );
    }

    let selected = protocol::select(&globals, requested)?;
    println!("Selected protocol: {}", selected.name());
    Ok(())
}
