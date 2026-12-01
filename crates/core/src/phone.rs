//! What's installed on the phone right now, and which of those apps this
//! tool manages. macOS asks Xcode's devicectl; Windows/Linux ask the phone's
//! installation_proxy over usbmuxd.

use anyhow::Result;
use serde::Serialize;

use crate::config::Config;
use crate::state::State;

#[derive(Debug, Clone, Serialize)]
pub struct PhoneApp {
    pub bundle_id: String,
    pub name: String,
    pub version: String,
    pub build: String,
    /// Name of the registered app that builds this bundle ID, if any.
    pub managed_by: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhoneListing {
    pub device_name: String,
    pub udid: String,
    pub transport: String,
    /// Sideloaded (developer-signed) apps only.
    pub apps: Vec<PhoneApp>,
}

/// Which registered app owns `bundle_id` (by what it last built, or what
/// detection read from the project).
pub fn manager_of(cfg: &Config, state: &State, bundle_id: &str) -> Option<String> {
    cfg.apps
        .iter()
        .find(|a| {
            state.apps.get(&a.name).and_then(|s| s.bundle_id.as_deref()) == Some(bundle_id) || a.bundle_id.as_deref() == Some(bundle_id)
        })
        .map(|a| a.name.clone())
}

/// (bundle id, name, version, build)
type RawApp = (String, String, String, String);

pub fn list(cfg: &Config, state: &State) -> Result<PhoneListing> {
    let (device_name, udid, transport, raw): (String, String, String, Vec<RawApp>) = if cfg!(target_os = "macos") {
        let d = crate::device::list().and_then(|ds| crate::device::select(&ds, &cfg.global.device))?;
        let apps = crate::device::devicectl::installed_apps(&d.udid)?;
        let transport = d.transport_label().to_string();
        (
            d.name,
            d.udid,
            transport,
            apps.into_iter().map(|a| (a.bundle_id, a.name, a.version, a.build)).collect(),
        )
    } else {
        let (d, apps) = crate::appleid::installed_apps(&cfg.global.device)?;
        (
            d.name,
            d.udid,
            d.transport,
            apps.into_iter()
                .filter(|a| a.developer_signed)
                .map(|a| (a.bundle_id, a.name, a.version, a.build))
                .collect(),
        )
    };
    let mut apps: Vec<PhoneApp> = raw
        .into_iter()
        .map(|(bundle_id, name, version, build)| PhoneApp {
            managed_by: manager_of(cfg, state, &bundle_id),
            bundle_id,
            name,
            version,
            build,
        })
        .collect();
    apps.sort_by_key(|a| a.name.to_lowercase());
    Ok(PhoneListing {
        device_name,
        udid,
        transport,
        apps,
    })
}
