use std::collections::HashMap;
use std::io::Write;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

use super::connection::{Global, dispatch_until};
use super::protocol::{Preference, Protocol, select};
use super::publication::Publication;
use super::transfer;

pub(super) use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as ext_device, ext_data_control_manager_v1 as ext_manager,
    ext_data_control_offer_v1 as ext_offer, ext_data_control_source_v1 as ext_source,
};

pub(super) use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device, zwlr_data_control_manager_v1 as wlr_manager,
    zwlr_data_control_offer_v1 as wlr_offer, zwlr_data_control_source_v1 as wlr_source,
};

const TEXT_MIME_TYPES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
];

#[derive(Default)]
struct State {
    globals: Vec<Global>,
    synced: bool,
    selection_received: bool,
    selection: Option<ObjectId>,
    offers: HashMap<ObjectId, Vec<String>>,
    finished: bool,
    cancelled: bool,
    publication: Option<Publication>,
    source: Option<ClipboardSource>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push(Global {
                name,
                interface,
                version,
            }),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(State: ignore ext_manager::ExtDataControlManagerV1);
wayland_client::delegate_noop!(State: ignore wlr_manager::ZwlrDataControlManagerV1);

macro_rules! selection_dispatch {
    ($device:ident, $device_type:ident, $offer:ident, $offer_type:ident) => {
        impl Dispatch<$device::$device_type, ()> for State {
            fn event(
                state: &mut Self,
                _: &$device::$device_type,
                event: $device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device::Event::DataOffer { id } => {
                        state.offers.entry(id.id()).or_default();
                    }
                    $device::Event::Selection { id } => {
                        state.selection_received = true;
                        state.selection = id.as_ref().map(Proxy::id);
                    }
                    $device::Event::Finished => {
                        state.finished = true;
                    }
                    _ => {}
                }
            }

            wayland_client::event_created_child!(State, $device::$device_type, [
                0 => ($offer::$offer_type, ())
            ]);
        }

        impl Dispatch<$offer::$offer_type, ()> for State {
            fn event(
                state: &mut Self,
                proxy: &$offer::$offer_type,
                event: $offer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer::Event::Offer { mime_type } = event {
                    let types = state.offers.entry(proxy.id()).or_default();
                    if !types.contains(&mime_type) {
                        types.push(mime_type);
                    }
                }
            }
        }
    };
}

selection_dispatch!(
    ext_device,
    ExtDataControlDeviceV1,
    ext_offer,
    ExtDataControlOfferV1
);
selection_dispatch!(
    wlr_device,
    ZwlrDataControlDeviceV1,
    wlr_offer,
    ZwlrDataControlOfferV1
);

macro_rules! source_dispatch {
    ($source:ident, $source_type:ident) => {
        impl Dispatch<$source::$source_type, ()> for State {
            fn event(
                state: &mut Self,
                _proxy: &$source::$source_type,
                event: $source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source::Event::Send { mime_type, fd } => {
                        if let Some(publication) = state.publication.as_ref() {
                            publication.send(&mime_type, fd);
                        }
                    }
                    $source::Event::Cancelled => {
                        state.cancelled = true;
                        if let Some(source) = state.source.take() {
                            source.destroy();
                        }
                    }
                    _ => {}
                }
            }
        }
    };
}

source_dispatch!(ext_source, ExtDataControlSourceV1);
source_dispatch!(wlr_source, ZwlrDataControlSourceV1);

enum ClipboardSource {
    Ext(ext_source::ExtDataControlSourceV1),
    Wlr(wlr_source::ZwlrDataControlSourceV1),
}

impl ClipboardSource {
    fn destroy(self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }
}

pub(super) fn inspect(preference: Preference, read: bool) -> Result<(), String> {
    operate(preference, read, None)
}

pub(super) fn publish(preference: Preference) -> Result<(), String> {
    let publication = Publication::from_stdin()?;
    operate(preference, false, Some(publication))
}

fn operate(
    preference: Preference,
    read: bool,
    publication: Option<Publication>,
) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("Wayland connection failed: {error}"))?;
    let mut queue = connection.new_event_queue::<State>();
    let handle = queue.handle();
    let display = connection.display();
    let registry = display.get_registry(&handle, ());
    let _sync = display.sync(&handle, ());
    let mut state = State {
        publication,
        ..State::default()
    };

    dispatch_until(
        &connection,
        &mut queue,
        &mut state,
        Instant::now() + Duration::from_secs(2),
        |state| state.synced,
    )?;

    let protocol = select(&state.globals, preference)?;
    let mut seats = state
        .globals
        .iter()
        .filter(|global| global.interface == "wl_seat" && global.version >= 1);
    let seat_global = seats.next().ok_or("no Wayland seat available")?;
    if seats.next().is_some() {
        return Err("multiple Wayland seats; explicit seat selection required".into());
    }

    let manager_global = state
        .globals
        .iter()
        .find(|global| global.interface == protocol.name() && global.version >= 1)
        .ok_or("data-control manager unavailable")?;

    let seat: wl_seat::WlSeat = registry.bind(seat_global.name, 1, &handle, ());

    // Keep the selected manager and device alive for the entire operation.
    let mut ext = None;
    let mut wlr = None;

    match protocol {
        Protocol::Ext => {
            let manager: ext_manager::ExtDataControlManagerV1 =
                registry.bind(manager_global.name, 1, &handle, ());
            let device = manager.get_data_device(&seat, &handle, ());
            ext = Some((manager, device));
        }
        Protocol::Wlr => {
            let manager: wlr_manager::ZwlrDataControlManagerV1 =
                registry.bind(manager_global.name, 1, &handle, ());
            let device = manager.get_data_device(&seat, &handle, ());
            wlr = Some((manager, device));
        }
    }

    dispatch_until(
        &connection,
        &mut queue,
        &mut state,
        Instant::now() + Duration::from_secs(2),
        |state| state.selection_received || state.finished,
    )?;

    if state.finished {
        return Err("data-control device finished".into());
    }

    if state.publication.is_some() {
        match protocol {
            Protocol::Ext => {
                let (manager, device) = ext.as_ref().ok_or("EXT device unavailable")?;
                let source = manager.create_data_source(&handle, ());
                for mime_type in super::publication::MIME_TYPES {
                    source.offer((*mime_type).to_owned());
                }
                device.set_selection(Some(&source));
                state.source = Some(ClipboardSource::Ext(source));
            }
            Protocol::Wlr => {
                let (manager, device) = wlr.as_ref().ok_or("WLR device unavailable")?;
                let source = manager.create_data_source(&handle, ());
                for mime_type in super::publication::MIME_TYPES {
                    source.offer((*mime_type).to_owned());
                }
                device.set_selection(Some(&source));
                state.source = Some(ClipboardSource::Wlr(source));
            }
        }

        state.synced = false;
        let _sync = display.sync(&handle, ());
        dispatch_until(
            &connection,
            &mut queue,
            &mut state,
            Instant::now() + Duration::from_secs(2),
            |state| state.synced || state.cancelled || state.finished,
        )?;

        if state.cancelled || state.finished {
            return Err("clipboard ownership lost during publication".into());
        }

        eprintln!("clipboard_probe: serving clipboard selection");

        while !state.cancelled && !state.finished {
            queue
                .blocking_dispatch(&mut state)
                .map_err(|error| format!("clipboard dispatch failed: {error}"))?;
        }

        if let Some(publication) = state.publication.take() {
            publication.finish();
        }

        if state.finished {
            return Err("data-control device finished".into());
        }

        return Ok(());
    }

    let Some(selection) = state.selection.as_ref() else {
        return Err("no clipboard selection".into());
    };

    let types = state
        .offers
        .get(selection)
        .ok_or("selection references an unknown offer")?;

    if read {
        let mime_type = preferred_text_type(types)
            .ok_or("clipboard selection has no supported text MIME type")?
            .to_owned();

        let (reader, writer) = transfer::pipe()?;
        let deadline = Instant::now() + transfer::TIMEOUT;

        match protocol {
            Protocol::Ext => {
                let offer =
                    ext_offer::ExtDataControlOfferV1::from_id(&connection, selection.clone())
                        .map_err(|error| format!("invalid EXT offer: {error}"))?;
                offer.receive(mime_type, writer.as_fd());
            }
            Protocol::Wlr => {
                let offer =
                    wlr_offer::ZwlrDataControlOfferV1::from_id(&connection, selection.clone())
                        .map_err(|error| format!("invalid WLR offer: {error}"))?;
                offer.receive(mime_type, writer.as_fd());
            }
        }

        drop(writer);
        transfer::flush(&connection, deadline)?;
        let bytes = transfer::read(reader, deadline)?;

        std::io::stdout()
            .lock()
            .write_all(&bytes)
            .map_err(|error| format!("stdout write failed: {error}"))?;

        return Ok(());
    }

    for mime_type in types {
        println!("{mime_type}");
    }

    if preferred_text_type(types).is_none() {
        eprintln!("clipboard selection has no supported text MIME type");
    }

    Ok(())
}

pub(super) fn preferred_text_type(types: &[String]) -> Option<&str> {
    TEXT_MIME_TYPES.iter().find_map(|preferred| {
        types
            .iter()
            .find(|offered| offered.as_str() == *preferred)
            .map(String::as_str)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_explicit_utf8() {
        let types = vec!["text/plain".into(), "text/plain;charset=utf-8".into()];
        assert_eq!(
            preferred_text_type(&types),
            Some("text/plain;charset=utf-8")
        );
    }

    #[test]
    fn accepts_plain_text() {
        let types = vec!["text/plain".into()];
        assert_eq!(preferred_text_type(&types), Some("text/plain"));
    }

    #[test]
    fn rejects_non_text_selection() {
        let types = vec!["image/png".into(), "text/uri-list".into()];
        assert_eq!(preferred_text_type(&types), None);
    }

    #[test]
    fn rejects_empty_offer_list() {
        assert_eq!(preferred_text_type(&[]), None);
    }
}
