use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;

/// `config.toml`: global settings plus the registry of apps.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub global: Global,
    #[serde(default, rename = "apps")]
    pub apps: Vec<AppEntry>,
    /// Problems found while loading that didn't stop it, e.g. unknown or
    /// misspelled keys (they are ignored). Shown by `doctor`.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Global {
    /// Signing team. `auto` reads the free personal team from Xcode's account
    /// store, falling back to the OU of the "Apple Development" certificate.
    pub team_id: String,
    /// Target device: `auto` (the one connected, paired iPhone; wired is
    /// preferred over Wi-Fi), a UDID, or a device name.
    pub device: String,
    /// Refresh when the installed signature expires within this many days.
    pub refresh_before_days: u32,
    /// Xcode used for builds. Exported as `DEVELOPER_DIR` so nothing global
    /// (xcode-select) changes.
    pub developer_dir: PathBuf,
    /// Expected Xcode major version; `doctor` and every refresh check it.
    /// 0 disables the check.
    pub xcode_major: u32,
    /// Optional shared folder (iCloud Drive, Dropbox, SMB…) that receives a
    /// copy of each built `.ipa`, for the Windows/Linux Apple-ID installer.
    pub ipa_drop_dir: Option<PathBuf>,
    /// Extra directories prepended to PATH for build steps. Scheduled runs
    /// don't load your shell profile, so tools must be findable from here.
    pub extra_path: Vec<String>,
    /// Launch each app on the device after installing it.
    pub launch_after_install: bool,
    /// Desktop notification when a refresh finishes or fails.
    pub notify: bool,
    /// Warn when more than this many apps target one device. A free Apple
    /// ID can only have 3 sideloaded apps active at once.
    pub max_active_apps: usize,
    /// Apple ID used to sign `ipa` apps (set by `refresher login`; the
    /// password lives in the OS keychain, never in this file).
    pub apple_id: Option<String>,
    /// Anisette server for Apple ID sign-in (`ipa` apps). Unset = the
    /// isideload default (a third-party server; see README "Network").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anisette_url: Option<String>,
    /// A build/install step that runs longer than this is stopped, so a hung
    /// tool can't hold the refresh lock forever. 0 = no limit.
    pub step_timeout_minutes: u32,
}

impl Default for Global {
    fn default() -> Self {
        Self {
            team_id: "auto".into(),
            device: "auto".into(),
            refresh_before_days: 2,
            developer_dir: PathBuf::from("/Applications/Xcode.app/Contents/Developer"),
            xcode_major: 0,
            ipa_drop_dir: None,
            extra_path: vec![
                "/opt/homebrew/bin".into(),
                "/usr/local/bin".into(),
                "~/.cargo/bin".into(),
                "~/.shorebird/bin".into(),
            ],
            launch_after_install: false,
            notify: true,
            max_active_apps: 3,
            apple_id: None,
            anisette_url: None,
            step_timeout_minutes: 90,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AppKind {
    Flutter,
    Expo,
    Native,
    /// A prebuilt `.ipa` (e.g. one a Mac exported), signed and installed with
    /// an Apple ID — the Windows/Linux path. `path` is the `.ipa` file.
    Ipa,
}

impl AppKind {
    /// Built from source with Xcode (macOS only).
    pub fn from_source(self) -> bool {
        !matches!(self, AppKind::Ipa)
    }
}

impl std::fmt::Display for AppKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AppKind::Flutter => "flutter",
            AppKind::Expo => "expo",
            AppKind::Native => "native",
            AppKind::Ipa => "ipa",
        })
    }
}

/// One registered app and the recipe that builds it.
///
/// Every shell step runs in `path` under zsh with the app's `.nvmrc` applied
/// (when present) and `env_script` sourced (when set).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppEntry {
    pub name: String,
    pub path: PathBuf,
    pub kind: AppKind,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Informational; the real one is read from the built app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    /// Relative to `path`. Omit to pick the single `ios/*.xcworkspace` at
    /// build time (Expo generates it during prebuild).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Defaults to the workspace's file stem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(default = "release")]
    pub configuration: String,
    /// Sourced before every step (relative to `path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_script: Option<String>,
    /// Command prefix that wraps the xcodebuild step, e.g.
    /// `bash scripts/use-env.sh prod`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_wrapper: Option<String>,
    /// Steps run before xcodebuild on a full rebuild (skipped on a
    /// re-sign-only refresh).
    #[serde(default)]
    pub prepare: Vec<String>,
    /// Extra environment for every step.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

fn yes() -> bool {
    true
}
fn release() -> String {
    "Release".into()
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_file();
        if !file.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", file.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut cfg: Self = toml::from_str(text)?;
        cfg.validate()?;
        cfg.warnings = unknown_keys(text);
        Ok(cfg)
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        self.validate()?;
        paths.ensure()?;
        let header = "# ios-app-auto-refresher config. Edit freely; `refresher add <dir>` appends apps.\n\n";
        let body = toml::to_string_pretty(self)?;
        write_atomic(&paths.config_file(), format!("{header}{body}").as_bytes())
    }

    pub fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for app in &self.apps {
            validate_app_name(&app.name)?;
            if !seen.insert(app.name.as_str()) {
                bail!("app name '{}' is registered twice", app.name);
            }
            for key in app.env.keys() {
                if !is_env_key(key) {
                    bail!(
                        "app '{}': env key '{key}' isn't a valid variable name (letters, digits, _; not starting with a digit)",
                        app.name
                    );
                }
            }
            if let Some(script) = &app.env_script {
                let p = Path::new(script);
                if p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    bail!(
                        "app '{}': env_script must be a path inside the app folder (got '{script}')",
                        app.name
                    );
                }
            }
        }
        Ok(())
    }

    /// Record the installed Xcode's major version the first time an app is
    /// added, so a later Xcode switch is caught before a build fails oddly.
    pub fn pin_xcode_major(&mut self) {
        if self.global.xcode_major != 0 || !cfg!(target_os = "macos") {
            return;
        }
        let dir = Some(self.global.developer_dir.clone()).filter(|d| d.exists());
        if let Ok(v) = crate::build::xcode::version(dir.as_deref()) {
            self.global.xcode_major = v.split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
        }
    }

    /// `ipa_drop_dir` with `~` expanded.
    pub fn ipa_drop_dir(&self) -> Option<PathBuf> {
        self.global.ipa_drop_dir.as_deref().map(crate::paths::expand_tilde)
    }

    pub fn app(&self, name: &str) -> Option<&AppEntry> {
        self.apps.iter().find(|a| a.name == name)
    }

    pub fn app_by_path(&self, path: &Path) -> Option<&AppEntry> {
        self.apps.iter().find(|a| a.path == path)
    }

    /// `extra_path` with `~` expanded.
    pub fn extra_path(&self) -> Vec<String> {
        let home = crate::paths::home_dir().ok();
        self.global
            .extra_path
            .iter()
            .map(|p| match (p.strip_prefix("~/"), &home) {
                (Some(rest), Some(h)) => h.join(rest).to_string_lossy().into_owned(),
                _ => p.clone(),
            })
            .collect()
    }
}

/// App names become folder and file names (`derived/<name>`,
/// `artifacts/<name>.ipa`), so keep them to a safe character set.
pub fn validate_app_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!("app name '{name}' is invalid: use letters, digits, '-', '_' or '.', not starting with '.' (max 64)");
    }
    Ok(())
}

fn is_env_key(k: &str) -> bool {
    let mut chars = k.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

const GLOBAL_KEYS: &[&str] = &[
    "team_id",
    "device",
    "refresh_before_days",
    "developer_dir",
    "xcode_major",
    "ipa_drop_dir",
    "extra_path",
    "launch_after_install",
    "notify",
    "max_active_apps",
    "apple_id",
    "anisette_url",
    "step_timeout_minutes",
];
const APP_KEYS: &[&str] = &[
    "name",
    "path",
    "kind",
    "enabled",
    "bundle_id",
    "workspace",
    "scheme",
    "configuration",
    "env_script",
    "build_wrapper",
    "prepare",
    "env",
];

/// Keys serde silently ignores (typos such as `refresh_before_day`).
fn unknown_keys(text: &str) -> Vec<String> {
    let Ok(table) = text.parse::<toml::Table>() else { return vec![] };
    let mut out = vec![];
    for (k, v) in &table {
        match k.as_str() {
            "global" => {
                for gk in v.as_table().map(|t| t.keys().collect::<Vec<_>>()).unwrap_or_default() {
                    if !GLOBAL_KEYS.contains(&gk.as_str()) {
                        out.push(format!("unknown key '{gk}' in [global] (ignored)"));
                    }
                }
            }
            "apps" => {
                for (i, app) in v.as_array().into_iter().flatten().enumerate() {
                    for ak in app.as_table().map(|t| t.keys().collect::<Vec<_>>()).unwrap_or_default() {
                        if !APP_KEYS.contains(&ak.as_str()) {
                            out.push(format!("unknown key '{ak}' in [[apps]] #{} (ignored)", i + 1));
                        }
                    }
                }
            }
            other => out.push(format!("unknown top-level key '{other}' (ignored)")),
        }
    }
    out
}

/// Write via a unique temp file in the same folder + fsync + rename, so a
/// crash or a concurrent writer (CLI, app, background job) never leaves a
/// half-written file. Files are private to the user on Unix (0600).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).with_context(|| format!("creating a temp file in {}", dir.display()))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.persist(path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> AppEntry {
        AppEntry {
            name: "demo".into(),
            path: "/tmp/demo".into(),
            kind: AppKind::Expo,
            enabled: true,
            bundle_id: Some("com.example.demo".into()),
            workspace: None,
            scheme: None,
            configuration: "Release".into(),
            env_script: None,
            build_wrapper: Some("bash scripts/use-env.sh prod".into()),
            prepare: vec!["yarn install --frozen-lockfile".into()],
            env: BTreeMap::from([("EXPO_NO_GIT_STATUS".into(), "1".into())]),
        }
    }

    #[test]
    fn round_trip() {
        let cfg = Config {
            apps: vec![sample()],
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), cfg);
    }

    #[test]
    fn minimal_file_gets_defaults() {
        let cfg = Config::parse("[[apps]]\nname = \"a\"\npath = \"/x\"\nkind = \"native\"\n").unwrap();
        assert_eq!(cfg.global, Global::default());
        assert!(cfg.apps[0].enabled);
        assert_eq!(cfg.apps[0].configuration, "Release");
    }

    #[test]
    fn duplicate_names_rejected() {
        let cfg = Config {
            apps: vec![sample(), sample()],
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn app_names_are_restricted() {
        for bad in ["", "../x", "a/b", "a b", ".hidden", "x\"y", &"a".repeat(65)] {
            assert!(validate_app_name(bad).is_err(), "{bad:?} accepted");
        }
        for good in ["my-app", "My_App.2", "a"] {
            assert!(validate_app_name(good).is_ok(), "{good:?} rejected");
        }
        let mut a = sample();
        a.name = "../../escape".into();
        assert!(
            Config {
                apps: vec![a],
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn env_keys_and_env_script_are_validated() {
        let mut a = sample();
        a.env = BTreeMap::from([("BAD KEY".into(), "x".into())]);
        assert!(
            Config {
                apps: vec![a.clone()],
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        a.env = BTreeMap::from([("_OK1".into(), "x".into())]);
        a.env_script = Some("../outside.sh".into());
        assert!(
            Config {
                apps: vec![a.clone()],
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        a.env_script = Some("/etc/profile".into());
        assert!(
            Config {
                apps: vec![a.clone()],
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        a.env_script = Some("scripts/env.sh".into());
        assert!(
            Config {
                apps: vec![a],
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn unknown_keys_become_warnings() {
        let cfg =
            Config::parse("[global]\nrefresh_before_day = 1\n\n[[apps]]\nname = \"a\"\npath = \"/x\"\nkind = \"native\"\nshceme = \"X\"\n")
                .unwrap();
        assert_eq!(cfg.global.refresh_before_days, 2, "typo is ignored, default kept");
        assert_eq!(cfg.warnings.len(), 2, "{:?}", cfg.warnings);
        assert!(
            cfg.warnings.iter().any(|w| w.contains("'refresh_before_day' in [global]")),
            "{:?}",
            cfg.warnings
        );
        assert!(
            cfg.warnings.iter().any(|w| w.contains("'shceme' in [[apps]] #1")),
            "{:?}",
            cfg.warnings
        );
        assert!(Config::parse("[global]\nnotify = false\n").unwrap().warnings.is_empty());
    }

    #[test]
    fn older_configs_still_load() {
        // A config written before anisette_url / step_timeout_minutes /
        // apple_id / max_active_apps existed.
        let cfg = Config::parse("[global]\nteam_id = \"ABCDE12345\"\nrefresh_before_days = 1\n").unwrap();
        assert_eq!(cfg.global.team_id, "ABCDE12345");
        assert_eq!(cfg.global.refresh_before_days, 1);
        assert_eq!(cfg.global.step_timeout_minutes, 90);
        assert_eq!(cfg.global.max_active_apps, 3);
        assert!(cfg.global.apple_id.is_none() && cfg.global.anisette_url.is_none());
        assert!(Config::parse("").unwrap().apps.is_empty());
    }

    #[test]
    fn save_load_round_trip_is_atomic_and_private() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::at(t.path().to_path_buf());
        let cfg = Config {
            apps: vec![sample()],
            ..Default::default()
        };
        cfg.save(&paths).unwrap();
        assert_eq!(Config::load(&paths).unwrap(), cfg);
        let leftovers: Vec<_> = std::fs::read_dir(t.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".tmp") || n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(paths.config_file()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A duplicate name is refused and the previous file is untouched.
        let dup = Config {
            apps: vec![sample(), sample()],
            ..Default::default()
        };
        assert!(dup.save(&paths).is_err());
        assert_eq!(Config::load(&paths).unwrap(), cfg);
    }

    #[test]
    fn drop_dir_expands_tilde() {
        let mut cfg = Config::default();
        assert_eq!(cfg.ipa_drop_dir(), None);
        cfg.global.ipa_drop_dir = Some("~/Drop".into());
        let home = crate::paths::home_dir().unwrap();
        assert_eq!(cfg.ipa_drop_dir(), Some(home.join("Drop")));
        cfg.global.ipa_drop_dir = Some("/abs/x".into());
        assert_eq!(cfg.ipa_drop_dir(), Some(PathBuf::from("/abs/x")));
    }
}
