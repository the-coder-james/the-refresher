//! `state.json`: what was last built and what is installed where, with the
//! signature expiry of each install. Written only by the tool.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::write_atomic;
use crate::paths::Paths;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub apps: BTreeMap<String, AppState>,
    /// When the background job last warned that it couldn't refresh.
    #[serde(default)]
    pub background_warned_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppState {
    /// Source fingerprint the cached build was made from.
    pub fingerprint: Option<String>,
    pub built_at: Option<DateTime<Utc>>,
    pub app_path: Option<PathBuf>,
    pub ipa_path: Option<PathBuf>,
    pub bundle_id: Option<String>,
    pub version: Option<String>,
    /// Keyed by device UDID.
    #[serde(default)]
    pub installs: BTreeMap<String, Install>,
    pub last_run: Option<RunRecord>,
}

/// Missing fields (an older or hand-edited file) load as defaults instead of
/// making the whole `state.json` unreadable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Install {
    pub device_name: String,
    pub installed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub team_id: String,
    pub fingerprint: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunRecord {
    pub at: DateTime<Utc>,
    pub ok: bool,
    pub action: String,
    pub message: String,
}

impl State {
    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.state_file();
        if !file.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&file)?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", file.display()))
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        paths.ensure()?;
        write_atomic(&paths.state_file(), serde_json::to_string_pretty(self)?.as_bytes())
    }

    /// The install of an app on the device it was refreshed on most recently.
    /// Records left by a retired or second phone don't count, so they can't
    /// keep an app "due" forever.
    pub fn current_install(&self, app: &str) -> Option<(&str, &Install)> {
        self.apps
            .get(app)?
            .installs
            .iter()
            .max_by_key(|(_, i)| i.installed_at)
            .map(|(udid, i)| (udid.as_str(), i))
    }

    /// The soonest-expiring install of an app, across devices.
    pub fn next_expiry(&self, app: &str) -> Option<(&str, &Install)> {
        self.apps
            .get(app)?
            .installs
            .iter()
            .min_by_key(|(_, i)| i.expires_at)
            .map(|(udid, i)| (udid.as_str(), i))
    }
}

/// What the last background check did (`background.json`), for the app's
/// status panel. Written on every check, including "nothing due".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundCheck {
    pub at: DateTime<Utc>,
    pub ok: bool,
    pub summary: String,
    #[serde(default)]
    pub due: Vec<String>,
}

impl BackgroundCheck {
    pub fn load(paths: &Paths) -> Option<Self> {
        let text = std::fs::read_to_string(paths.root.join("background.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, paths: &Paths) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = write_atomic(&paths.root.join("background.json"), json.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_install_records_still_load() {
        // Regression (CR-12): one install missing fields used to make the whole
        // file fail to load.
        let json = r#"{"apps":{"a":{"installs":{"U1":{"expires_at":"2026-12-01T00:00:00Z"}},"last_run":{"ok":true}}}}"#;
        let st: State = serde_json::from_str(json).unwrap();
        let i = &st.apps["a"].installs["U1"];
        assert_eq!(i.expires_at.to_rfc3339(), "2026-12-01T00:00:00+00:00");
        assert!(i.device_name.is_empty() && i.fingerprint.is_empty());
        assert!(st.background_warned_at.is_none());
    }

    #[test]
    fn current_install_is_the_most_recent_device() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let mut a = AppState::default();
        a.installs.insert(
            "OLD".into(),
            Install {
                installed_at: at("2026-01-01T00:00:00Z"),
                expires_at: at("2026-01-08T00:00:00Z"),
                ..Default::default()
            },
        );
        a.installs.insert(
            "NEW".into(),
            Install {
                installed_at: at("2026-11-01T00:00:00Z"),
                expires_at: at("2026-11-08T00:00:00Z"),
                ..Default::default()
            },
        );
        let st = State {
            apps: BTreeMap::from([("a".into(), a)]),
            ..Default::default()
        };
        assert_eq!(st.current_install("a").unwrap().0, "NEW");
        assert_eq!(st.next_expiry("a").unwrap().0, "OLD", "soonest across devices");
        assert!(st.current_install("missing").is_none());
    }

    #[test]
    fn background_check_round_trip_and_tolerance() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::at(t.path().to_path_buf());
        assert!(BackgroundCheck::load(&paths).is_none());
        BackgroundCheck {
            at: Utc::now(),
            ok: true,
            summary: "nothing due".into(),
            due: vec![],
        }
        .save(&paths);
        assert_eq!(BackgroundCheck::load(&paths).unwrap().summary, "nothing due");
        std::fs::write(
            t.path().join("background.json"),
            r#"{"at":"2026-11-30T00:00:00Z","ok":false,"summary":"x"}"#,
        )
        .unwrap();
        assert!(BackgroundCheck::load(&paths).unwrap().due.is_empty());
        std::fs::write(t.path().join("background.json"), "garbage").unwrap();
        assert!(BackgroundCheck::load(&paths).is_none());
    }
}
