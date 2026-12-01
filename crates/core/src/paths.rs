use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

/// Where the tool keeps its config, state, logs and build outputs.
///
/// Defaults to the OS config dir (`~/Library/Application Support/...` on macOS,
/// `%APPDATA%\...` on Windows, `$XDG_CONFIG_HOME/...` on Linux). Set
/// `IOS_REFRESHER_HOME` to relocate everything, which tests and portable
/// installs use.
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

pub const HOME_ENV: &str = "IOS_REFRESHER_HOME";

impl Paths {
    pub fn resolve() -> Result<Self> {
        if let Some(dir) = std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            return Ok(Self::at(PathBuf::from(dir)));
        }
        let dirs = directories::ProjectDirs::from("com", "theprojects", "ios-app-auto-refresher")
            .ok_or_else(|| anyhow!("could not determine the user's config directory"))?;
        Ok(Self::at(dirs.config_dir().to_path_buf()))
    }

    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn state_file(&self) -> PathBuf {
        self.root.join("state.json")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn artifacts_dir(&self) -> PathBuf {
        self.root.join("artifacts")
    }
    /// Per-app xcodebuild DerivedData. Kept between runs so a re-sign-only
    /// refresh is an incremental build.
    pub fn derived_dir(&self, app: &str) -> PathBuf {
        self.root.join("derived").join(app)
    }
    /// Expiring Xcode-cached provisioning profiles are moved here (never
    /// deleted) so xcodebuild fetches a fresh 7-day one.
    pub fn profile_backup_dir(&self) -> PathBuf {
        self.root.join("profile-backup")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.root.join("refresh.lock")
    }

    pub fn ensure(&self) -> Result<()> {
        for dir in [self.root.clone(), self.logs_dir(), self.artifacts_dir()] {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        // State, logs and IPAs carry device IDs, the Apple ID and full build
        // output: keep the folder private to the user on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    /// Keep the newest `keep` run logs (`logs/<timestamp>.log`) and the
    /// newest `keep` backed-up profiles; trim launchd's appended
    /// `scheduled.*.log` files once they pass 1 MB.
    pub fn prune(&self, keep: usize) {
        fn newest_first(dir: &Path, filter: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
            let mut v: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| filter(p))
                .filter_map(|p| Some((std::fs::metadata(&p).and_then(|m| m.modified()).ok()?, p)))
                .collect();
            v.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
            v.into_iter().map(|(_, p)| p).collect()
        }
        let is_run_log = |p: &Path| {
            p.extension().is_some_and(|x| x == "log") && !p.file_name().unwrap_or_default().to_string_lossy().starts_with("scheduled")
        };
        for old in newest_first(&self.logs_dir(), is_run_log).into_iter().skip(keep) {
            let _ = std::fs::remove_file(old);
        }
        for old in newest_first(&self.profile_backup_dir(), |p| p.is_file()).into_iter().skip(keep) {
            let _ = std::fs::remove_file(old);
        }
        for name in ["scheduled.out.log", "scheduled.err.log"] {
            let p = self.logs_dir().join(name);
            if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1_000_000) {
                let _ = std::fs::write(&p, b"");
            }
        }
    }
}

/// `~` expansion and absolutising for paths the user types.
pub fn absolutize(p: &Path) -> Result<PathBuf> {
    let s = p.to_string_lossy();
    let expanded = if let Some(rest) = s.strip_prefix("~/") {
        home_dir()?.join(rest)
    } else if s == "~" {
        home_dir()?
    } else {
        p.to_path_buf()
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };
    Ok(abs.canonicalize().unwrap_or(abs))
}

/// `~` / `~/x` → the home directory; anything else unchanged.
pub fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    match (s.strip_prefix("~/"), s == "~", home_dir()) {
        (Some(rest), _, Ok(h)) => h.join(rest),
        (None, true, Ok(h)) => h,
        _ => p.to_path_buf(),
    }
}

pub fn home_dir() -> Result<PathBuf> {
    directories::BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .ok_or_else(|| anyhow!("could not determine the home directory"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_expansion() {
        let h = home_dir().unwrap();
        assert_eq!(expand_tilde(Path::new("~/a/b")), h.join("a/b"));
        assert_eq!(expand_tilde(Path::new("~")), h);
        assert_eq!(expand_tilde(Path::new("/abs")), PathBuf::from("/abs"));
        assert_eq!(expand_tilde(Path::new("~other/x")), PathBuf::from("~other/x"));
    }

    #[test]
    fn prune_keeps_newest_logs_and_spares_scheduled_logs() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::at(t.path().to_path_buf());
        paths.ensure().unwrap();
        let now = std::time::SystemTime::now();
        for i in 0..5u64 {
            let p = paths.logs_dir().join(format!("2026010{i}-000000.log"));
            std::fs::write(&p, "x").unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - std::time::Duration::from_secs(100 - i)).unwrap();
        }
        std::fs::write(paths.logs_dir().join("scheduled.out.log"), "keep me").unwrap();
        paths.prune(2);
        let mut left: Vec<String> = std::fs::read_dir(paths.logs_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["20260103-000000.log", "20260104-000000.log", "scheduled.out.log"]);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_makes_the_folder_private() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::at(t.path().join("home"));
        paths.ensure().unwrap();
        assert_eq!(std::fs::metadata(&paths.root).unwrap().permissions().mode() & 0o777, 0o700);
    }
}
