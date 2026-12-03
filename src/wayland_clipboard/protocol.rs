use super::connection::Global;

const EXT: &str = "ext_data_control_manager_v1";
const WLR: &str = "zwlr_data_control_manager_v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preference {
    Auto,
    Ext,
    Wlr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Ext,
    Wlr,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ext => EXT,
            Self::Wlr => WLR,
        }
    }
}

pub fn select(globals: &[Global], preference: Preference) -> Result<Protocol, String> {
    let available = |interface: &str| {
        globals
            .iter()
            .any(|global| global.interface == interface && global.version >= 1)
    };

    match preference {
        Preference::Auto if available(EXT) => Ok(Protocol::Ext),
        Preference::Auto if available(WLR) => Ok(Protocol::Wlr),
        Preference::Ext if available(EXT) => Ok(Protocol::Ext),
        Preference::Wlr if available(WLR) => Ok(Protocol::Wlr),
        Preference::Ext => Err(format!("{EXT} is unavailable")),
        Preference::Wlr => Err(format!("{WLR} is unavailable")),
        Preference::Auto => Err("no supported data-control protocol".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global(interface: &str) -> Global {
        Global {
            name: 1,
            interface: interface.into(),
            version: 1,
        }
    }

    #[test]
    fn auto_prefers_ext() {
        let globals = [global(WLR), global(EXT)];
        assert_eq!(select(&globals, Preference::Auto), Ok(Protocol::Ext));
    }

    #[test]
    fn auto_falls_back_to_wlr() {
        assert_eq!(select(&[global(WLR)], Preference::Auto), Ok(Protocol::Wlr));
    }

    #[test]
    fn explicit_wlr_overrides_ext() {
        let globals = [global(EXT), global(WLR)];
        assert_eq!(select(&globals, Preference::Wlr), Ok(Protocol::Wlr));
    }

    #[test]
    fn explicit_protocol_never_silently_falls_back() {
        assert!(select(&[global(WLR)], Preference::Ext).is_err());
        assert!(select(&[global(EXT)], Preference::Wlr).is_err());
    }

    #[test]
    fn standard_data_device_is_not_a_fallback() {
        let globals = [global("wl_data_device_manager")];
        assert!(select(&globals, Preference::Auto).is_err());
    }
}
