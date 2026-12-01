//! Physical iOS devices: discovery, selection and install.
//!
//! macOS uses Xcode's `devicectl` ([`devicectl`]), which talks to phones over
//! USB or Wi-Fi alike. Windows/Linux reach the phone through usbmuxd instead
//! (see `refresher_appleid`), which [`crate::phone`] and the `ipa` path use.

pub mod devicectl;

use anyhow::{Result, bail};
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Device {
    pub udid: String,
    pub name: String,
    pub model: String,
    pub os_version: String,
    /// `wired`, `localNetwork`, or `None` when the device is only remembered
    /// and not reachable right now.
    pub transport: Option<String>,
    pub paired: bool,
    pub developer_mode: String,
}

impl Device {
    pub fn reachable(&self) -> bool {
        self.transport.is_some()
    }
    pub fn wired(&self) -> bool {
        self.transport.as_deref() == Some("wired")
    }
    pub fn transport_label(&self) -> &str {
        match self.transport.as_deref() {
            Some("wired") => "USB",
            Some("localNetwork") => "Wi-Fi",
            Some(other) => other,
            None => "unreachable",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledApp {
    pub bundle_id: String,
    pub name: String,
    pub version: String,
    pub build: String,
}

/// Pick the target device. `selector` is `auto`, a UDID or a device name.
/// `auto` takes the one reachable, paired phone, preferring USB over Wi-Fi.
pub fn select(devices: &[Device], selector: &str) -> Result<Device> {
    let auto = selector.trim().is_empty() || selector.eq_ignore_ascii_case("auto");
    let mut candidates: Vec<&Device> = if auto {
        devices.iter().filter(|d| d.reachable() && d.paired).collect()
    } else {
        devices.iter().filter(|d| d.udid == selector || d.name == selector).collect()
    };
    if candidates.is_empty() {
        let known = devices
            .iter()
            .map(|d| {
                format!(
                    "  {}  {}  ({}, {})",
                    d.name,
                    d.udid,
                    d.transport_label(),
                    if d.paired { "paired" } else { "unpaired" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "no iPhone {}.\n  Plug it in with a cable (or keep it unlocked on the same Wi-Fi), unlock it, and tap Trust if asked.{}",
            if auto {
                "is connected".to_string()
            } else {
                format!("matches '{selector}'")
            },
            if known.is_empty() {
                String::new()
            } else {
                format!("\n  Phones Xcode knows about:\n{known}")
            }
        );
    }
    candidates.sort_by_key(|d| !d.wired());
    let d = candidates[0].clone();
    if !d.paired {
        bail!("'{}' isn't paired with this computer. Unlock it and tap Trust.", d.name);
    }
    if !d.reachable() {
        bail!(
            "'{}' is paired but not reachable. Plug it in or wake and unlock it, then retry.",
            d.name
        );
    }
    if d.developer_mode != "enabled" {
        bail!(
            "Developer Mode is '{}' on '{}' — enable it in Settings → Privacy & Security → Developer Mode",
            d.developer_mode,
            d.name
        );
    }
    Ok(d)
}

/// Platform device backend.
pub fn list() -> Result<Vec<Device>> {
    if cfg!(target_os = "macos") {
        devicectl::list()
    } else {
        bail!("Xcode's devicectl is macOS-only; on this OS phones are reached through usbmuxd (`refresher devices`)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, transport: Option<&str>, paired: bool) -> Device {
        Device {
            udid: format!("udid-{name}"),
            name: name.into(),
            model: "iPhone".into(),
            os_version: "27.2".into(),
            transport: transport.map(str::to_string),
            paired,
            developer_mode: "enabled".into(),
        }
    }

    #[test]
    fn auto_prefers_wired() {
        let ds = [dev("wifi", Some("localNetwork"), true), dev("usb", Some("wired"), true)];
        assert_eq!(select(&ds, "auto").unwrap().name, "usb");
    }

    #[test]
    fn auto_skips_unreachable_and_unpaired() {
        let ds = [
            dev("gone", None, true),
            dev("stranger", Some("wired"), false),
            dev("ok", Some("localNetwork"), true),
        ];
        assert_eq!(select(&ds, "auto").unwrap().name, "ok");
    }

    #[test]
    fn explicit_unreachable_is_an_error() {
        let ds = [dev("gone", None, true)];
        let err = select(&ds, "gone").unwrap_err().to_string();
        assert!(err.contains("not reachable"), "{err}");
    }

    #[test]
    fn developer_mode_required() {
        let mut d = dev("p", Some("wired"), true);
        d.developer_mode = "disabled".into();
        assert!(select(&[d], "auto").is_err());
    }

    #[test]
    fn explicit_and_empty_selection() {
        let mut stranger = dev("stranger", Some("wired"), false);
        stranger.udid = "U2".into();
        let err = select(&[stranger], "U2").unwrap_err().to_string();
        assert!(err.contains("isn't paired"), "{err}");
        let err = select(&[], "auto").unwrap_err().to_string();
        assert!(err.contains("is connected") && !err.contains("knows about"), "{err}");
        let ds = [dev("a", Some("localNetwork"), true), dev("b", Some("wired"), true)];
        assert_eq!(select(&ds, "a").unwrap().name, "a", "by name");
        assert_eq!(select(&ds, "udid-b").unwrap().name, "b", "by UDID");
    }
}
