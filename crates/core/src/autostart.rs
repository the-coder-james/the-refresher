//! Start the desktop app at login, hidden in the menu bar / system tray.
//!
//! - macOS: a LaunchAgent (`RunAtLoad`, no KeepAlive, so Quit stays quit).
//! - Windows: a value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//! - Linux: an XDG autostart `.desktop` file.
//!
//! The background refresh job is separate (see [`crate::schedule`]); it is a
//! LaunchAgent / scheduled task itself, so it also runs after login.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub const LABEL: &str = "com.theprojects.ios-app-refresher.login";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "iOS App Refresher";
/// Argument the app recognises: start hidden, only the menu bar icon.
pub const HIDDEN_ARG: &str = "--hidden";

use crate::util::{desktop_exec_quote, xml_escape};

pub fn launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

pub fn launchd_plist(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>{HIDDEN_ARG}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
        xml_escape(&exe.to_string_lossy())
    )
}

pub fn desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=iOS App Refresher\nExec={} {HIDDEN_ARG}\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n",
        desktop_exec_quote(&exe.to_string_lossy())
    )
}

fn linux_path(home: &Path) -> PathBuf {
    linux_path_in(home, std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
}

fn linux_path_in(home: &Path, xdg_config_home: Option<PathBuf>) -> PathBuf {
    xdg_config_home
        .unwrap_or_else(|| home.join(".config"))
        .join("autostart/ios-app-refresher.desktop")
}

/// Is "start at login" on?
pub fn enabled(home: &Path) -> bool {
    if cfg!(target_os = "macos") {
        launch_agent_path(home).exists()
    } else if cfg!(windows) {
        Command::new("reg")
            .args(["query", RUN_KEY, "/v", RUN_VALUE])
            .output()
            .is_ok_and(|o| o.status.success())
    } else {
        linux_path(home).exists()
    }
}

/// Turn "start at login" on for `exe` (the app binary).
pub fn enable(home: &Path, exe: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let path = launch_agent_path(home);
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        // Written, not loaded: it starts the app at the next login. Loading it
        // now would launch a second copy next to the one that's running.
        std::fs::write(&path, launchd_plist(exe)).with_context(|| format!("writing {}", path.display()))?;
    } else if cfg!(windows) {
        let cmd = format!("\"{}\" {HIDDEN_ARG}", exe.display());
        let out = Command::new("reg")
            .args(["add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &cmd, "/f"])
            .output()
            .context("running reg")?;
        if !out.status.success() {
            bail!("reg add failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
    } else {
        let path = linux_path(home);
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        std::fs::write(&path, desktop_entry(exe))?;
    }
    Ok(())
}

pub fn disable(home: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let path = launch_agent_path(home);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
    } else if cfg!(windows) {
        let _ = Command::new("reg").args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]).output();
    } else {
        let path = linux_path(home);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_starts_hidden_without_keepalive() {
        let xml = launchd_plist(Path::new("/Applications/iOS App Refresher.app/Contents/MacOS/ios-app-refresher"));
        let d = plist::Value::from_reader_xml(xml.as_bytes()).unwrap().into_dictionary().unwrap();
        assert_eq!(d.get("Label").unwrap().as_string(), Some(LABEL));
        let args: Vec<_> = d
            .get("ProgramArguments")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_string())
            .collect();
        assert_eq!(args[1], HIDDEN_ARG);
        assert!(args[0].ends_with("ios-app-refresher"));
        assert_eq!(d.get("RunAtLoad").unwrap().as_boolean(), Some(true));
        assert!(d.get("KeepAlive").is_none(), "Quit must stay quit");
    }

    #[test]
    fn desktop_entry_has_hidden_flag() {
        let e = desktop_entry(Path::new("/opt/app/ios-app-refresher"));
        assert!(e.contains("Exec=\"/opt/app/ios-app-refresher\" --hidden"));
    }

    #[test]
    fn macos_toggle_round_trip() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        assert!(!enabled(t.path()));
        enable(t.path(), Path::new("/x/app")).unwrap();
        assert!(enabled(t.path()));
        disable(t.path()).unwrap();
        assert!(!enabled(t.path()));
    }

    #[test]
    fn exec_line_is_escaped_per_the_desktop_spec() {
        let e = desktop_entry(Path::new("/opt/My $App/100%/a\"b"));
        assert!(e.contains(r#"Exec="/opt/My \$App/100%%/a\"b" --hidden"#), "{e}");
        assert_eq!(
            linux_path_in(Path::new("/h"), None),
            PathBuf::from("/h/.config/autostart/ios-app-refresher.desktop")
        );
        assert_eq!(
            linux_path_in(Path::new("/h"), Some("/x".into())),
            PathBuf::from("/x/autostart/ios-app-refresher.desktop")
        );
    }

    #[test]
    fn plist_escapes_the_app_path() {
        let xml = launchd_plist(Path::new("/Apps/A & B <1>/ios-app-refresher"));
        let d = plist::Value::from_reader_xml(xml.as_bytes()).unwrap().into_dictionary().unwrap();
        let args: Vec<_> = d
            .get("ProgramArguments")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_string())
            .collect();
        assert_eq!(args[0], "/Apps/A & B <1>/ios-app-refresher");
        assert_eq!(d.get("LimitLoadToSessionType").unwrap().as_string(), Some("Aqua"));
    }
}
