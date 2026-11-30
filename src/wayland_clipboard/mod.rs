mod connection;
mod protocol;
mod publication;
mod selection;
mod service;
mod transfer;

pub fn run() -> Result<(), String> {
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
        Some("info" | "types" | "read" | "write" | "service")
    ) || args.next().is_some()
    {
        return Err(
            "usage: clipboard_probe [--protocol auto|ext|wlr] info|types|read|write|service".into(),
        );
    }

    if command.as_deref() == Some("service") {
        return service::lifecycle_check(requested);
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
