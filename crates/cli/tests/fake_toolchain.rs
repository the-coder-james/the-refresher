//! End-to-end refreshes against a fake Xcode toolchain (macOS only).
//!
//! `xcodebuild` and `xcrun devicectl` are small scripts first on PATH that
//! log their calls and produce a signed-looking `.app` for device FAKE-UDID.
//! HOME and the config folder point into a temp dir, so these tests can never
//! reach a real phone, Xcode account, provisioning profile or config.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::{Command, Output};

const XCODEBUILD: &str = r#"#!/bin/bash
if [[ " $* " == *" -version "* ]]; then echo "Xcode 27.0"; echo "Build version 27A1"; exit 0; fi
echo "xcodebuild $*" >> "$FAKE_LOG"
if [[ -n "$FAKE_ENOTEMPTY_FAILS" ]]; then
  n=$(cat "$FAKE_DIR/enotempty" 2>/dev/null || echo 0)
  if (( n < FAKE_ENOTEMPTY_FAILS )); then
    echo $((n+1)) > "$FAKE_DIR/enotempty"
    echo "Error: ENOTEMPTY, Directory not empty: 'Pods/x'"
    exit 65
  fi
fi
derived=""; config="Release"; scheme="App"
while [[ $# -gt 0 ]]; do
  case "$1" in
    -derivedDataPath) derived="$2"; shift ;;
    -configuration) config="$2"; shift ;;
    -scheme) scheme="$2"; shift ;;
  esac
  shift
done
app="$derived/Build/Products/$config-iphoneos/$scheme.app"
mkdir -p "$app"
cat > "$app/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.example.demo</string>
<key>CFBundleName</key><string>Demo</string>
<key>CFBundleShortVersionString</key><string>1.2.3</string>
<key>CFBundleVersion</key><string>7</string>
</dict></plist>
PLIST
device="FAKE-UDID"; [[ -n "$FAKE_PROFILE_NO_DEVICE" ]] && device="OTHER-UDID"
now=$(date -u +%Y-%m-%dT%H:%M:%SZ); exp=$(date -u -v+7d +%Y-%m-%dT%H:%M:%SZ)
printf '0\x82' > "$app/embedded.mobileprovision"
cat >> "$app/embedded.mobileprovision" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Name</key><string>Fake profile</string><key>UUID</key><string>FAKE-PROFILE</string>
<key>TeamIdentifier</key><array><string>TESTTEAM01</string></array>
<key>CreationDate</key><date>$now</date><key>ExpirationDate</key><date>$exp</date>
<key>ProvisionedDevices</key><array><string>$device</string></array>
<key>Entitlements</key><dict><key>application-identifier</key><string>TESTTEAM01.com.example.demo</string></dict>
</dict></plist>
PLIST
echo "** BUILD SUCCEEDED **"
"#;

const XCRUN: &str = r#"#!/bin/bash
echo "xcrun $*" >> "$FAKE_LOG"
[[ "$1" == "devicectl" ]] || exit 1
json=""; args=("$@")
for ((i=0; i<${#args[@]}; i++)); do [[ "${args[$i]}" == "--json-output" ]] && json="${args[$((i+1))]}"; done
case "$2 $3" in
  "list devices")
    echo '{"result":{"devices":[{"hardwareProperties":{"udid":"FAKE-UDID","reality":"physical","platform":"iOS","marketingName":"Fake iPhone"},"deviceProperties":{"name":"Fake iPhone","developerModeStatus":"enabled","osVersionNumber":"27.0"},"connectionProperties":{"transportType":"wired","pairingState":"paired"}}]}}' > "$json" ;;
  "device install")
    if [[ -n "$FAKE_INSTALL_FAIL" ]]; then
      echo '{"error":{"userInfo":{"NSLocalizedDescription":{"string":"Fake install refused"}}}}' > "$json"; exit 1
    fi
    echo '{"result":{}}' > "$json" ;;
  *) echo '{"result":{"apps":[]}}' > "$json" ;;
esac
"#;

struct Env {
    _t: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    log: PathBuf,
}

impl Env {
    fn new() -> Self {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().to_path_buf();
        let bin = root.join("fakebin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, body) in [("xcodebuild", XCODEBUILD), ("xcrun", XCRUN)] {
            let p = bin.join(name);
            std::fs::write(&p, body).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let project = root.join("demo");
        std::fs::create_dir_all(project.join("Demo.xcodeproj")).unwrap();
        std::fs::write(project.join("main.swift"), "print(1)").unwrap();
        let home = root.join("config");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                r#"[global]
team_id = "TESTTEAM01"
developer_dir = "/nonexistent"
xcode_major = 27
extra_path = ["{bin}"]
notify = false
refresh_before_days = 1

[[apps]]
name = "demo"
path = "{project}"
kind = "native"
workspace = "Demo.xcodeproj"
scheme = "Demo"
prepare = ["echo prepared >> \"$FAKE_LOG\""]
"#,
                bin = bin.display(),
                project = project.display()
            ),
        )
        .unwrap();
        let log = root.join("calls.log");
        std::fs::write(&log, "").unwrap();
        Self { _t: t, root, home, log }
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_refresher"));
        cmd.args(args)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.root.join("fakebin").display()),
            )
            .env("HOME", self.root.join("userhome"))
            .env("IOS_REFRESHER_HOME", &self.home)
            .env("FAKE_LOG", &self.log)
            .env("FAKE_DIR", &self.root)
            .env("NO_COLOR", "1");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn calls(&self, needle: &str) -> usize {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .filter(|l| l.contains(needle))
            .count()
    }

    fn state(&self) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(self.home.join("state.json")).unwrap()).unwrap()
    }

    /// Make the recorded install expire in one hour (inside the 1-day window).
    fn expire_soon(&self) {
        let mut st = self.state();
        let soon = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        st["apps"]["demo"]["installs"]["FAKE-UDID"]["expires_at"] = serde_json::Value::String(soon);
        std::fs::write(self.home.join("state.json"), serde_json::to_string(&st).unwrap()).unwrap();
    }
}

fn out(o: &Output) -> String {
    format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn full_rebuild_then_up_to_date_then_resign() {
    let e = Env::new();
    let o = e.run(&["refresh", "--no-notify"], &[]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("rebuilt"), "{}", out(&o));
    assert_eq!(e.calls("prepared"), 1);
    assert_eq!(e.calls("-scheme Demo"), 1);
    assert_eq!(e.calls("devicectl device install app --device FAKE-UDID"), 1);
    let st = e.state();
    let exp: chrono::DateTime<chrono::Utc> = st["apps"]["demo"]["installs"]["FAKE-UDID"]["expires_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let days = (exp - chrono::Utc::now()).num_hours() as f64 / 24.0;
    assert!((6.5..=7.1).contains(&days), "expiry {days} days away");
    assert!(e.home.join("artifacts/demo.ipa").is_file());

    // Nothing changed and not expiring: skipped without building.
    let o = e.run(&["refresh", "--no-notify"], &[]);
    assert!(o.status.success() && out(&o).contains("up to date"), "{}", out(&o));
    assert_eq!(e.calls("-scheme Demo"), 1);

    // Inside the window with unchanged source: re-sign only (no prepare).
    e.expire_soon();
    let o = e.run(&["refresh", "--no-notify"], &[]);
    assert!(o.status.success() && out(&o).contains("re-signed"), "{}", out(&o));
    assert_eq!(e.calls("prepared"), 1, "prepare steps skipped on re-sign");
    assert_eq!(e.calls("-scheme Demo"), 2);
}

#[test]
fn source_change_triggers_a_full_rebuild() {
    let e = Env::new();
    assert!(e.run(&["refresh", "--no-notify"], &[]).status.success());
    std::fs::write(e.root.join("demo/main.swift"), "print(2)").unwrap();
    let o = e.run(&["refresh", "--no-notify"], &[]);
    assert!(o.status.success() && out(&o).contains("rebuilt"), "{}", out(&o));
    assert_eq!(e.calls("prepared"), 2);
}

#[test]
fn transient_enotempty_is_retried() {
    let e = Env::new();
    let o = e.run(&["refresh", "--no-notify"], &[("FAKE_ENOTEMPTY_FAILS", "1")]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("transient ENOTEMPTY"), "{}", out(&o));

    let e = Env::new();
    let o = e.run(&["refresh", "--no-notify"], &[("FAKE_ENOTEMPTY_FAILS", "3")]);
    assert!(!o.status.success(), "gives up after 3 attempts: {}", out(&o));
}

#[test]
fn refused_install_is_reported_and_not_recorded() {
    let e = Env::new();
    let o = e.run(&["refresh", "--no-notify"], &[("FAKE_INSTALL_FAIL", "1")]);
    assert!(!o.status.success());
    let text = out(&o);
    assert!(text.contains("Fake install refused") && text.contains("Do NOT delete it"), "{text}");
    let st = e.state();
    assert!(st["apps"]["demo"]["installs"].as_object().is_none_or(|m| m.is_empty()));
    assert_eq!(st["apps"]["demo"]["last_run"]["ok"], serde_json::Value::Bool(false));
}

#[test]
fn profile_for_another_device_is_rejected() {
    let e = Env::new();
    let o = e.run(&["refresh", "--no-notify"], &[("FAKE_PROFILE_NO_DEVICE", "1")]);
    assert!(!o.status.success());
    assert!(out(&o).contains("device registration failed"), "{}", out(&o));
    assert_eq!(e.calls("device install"), 0, "never installs a profile that excludes the phone");
}

#[test]
fn background_refreshes_a_due_app() {
    let e = Env::new();
    assert!(e.run(&["refresh", "--no-notify"], &[]).status.success());
    e.expire_soon();
    let o = e.run(&["refresh", "--background"], &[]);
    assert!(o.status.success(), "{}", out(&o));
    let check = std::fs::read_to_string(e.home.join("background.json")).unwrap();
    assert!(check.contains("\"ok\": true") && check.contains("refreshed demo"), "{check}");
}

#[test]
fn dry_run_changes_nothing() {
    let e = Env::new();
    let o = e.run(&["refresh", "--dry-run", "--no-notify"], &[]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("would rebuild"), "{}", out(&o));
    assert!(!e.home.join("state.json").exists());
    assert_eq!(e.calls("-scheme Demo"), 0);
    assert_eq!(e.calls("prepared"), 0);
}
