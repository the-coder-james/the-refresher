//! End-to-end checks of the `refresher` binary against a temporary config
//! folder (IOS_REFRESHER_HOME). Nothing here talks to Xcode or a device.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn refresher(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_refresher"))
        .args(args)
        .env("IOS_REFRESHER_HOME", home)
        .env("NO_COLOR", "1")
        .output()
        .expect("run refresher")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A config that never needs Xcode: `xcode_major` already pinned.
fn write_config(home: &Path, apps_toml: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!("[global]\nxcode_major = 1\nnotify = false\n\n{apps_toml}"),
    )
    .unwrap();
}

fn native_project(dir: &Path) -> PathBuf {
    let p = dir.join("demo-project");
    std::fs::create_dir_all(p.join("Demo.xcodeproj")).unwrap();
    std::fs::write(
        p.join("Demo.xcodeproj/project.pbxproj"),
        "PRODUCT_BUNDLE_IDENTIFIER = com.example.demo;\n",
    )
    .unwrap();
    p
}

#[test]
fn empty_home() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let o = refresher(&home, &["list"]);
    assert!(o.status.success());
    assert!(stdout(&o).contains("no apps registered"));
    let o = refresher(&home, &["config", "show"]);
    assert!(stdout(&o).contains("no config yet"));
    let o = refresher(&home, &["config", "path"]);
    assert_eq!(stdout(&o).trim(), home.join("config.toml").display().to_string());
}

#[test]
fn refresh_with_nothing_registered_fails_clearly() {
    let t = tempfile::tempdir().unwrap();
    let o = refresher(t.path(), &["refresh", "--no-notify"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("no apps registered"), "{}", stderr(&o));
}

#[test]
fn add_enable_disable_remove() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    write_config(&home, "");
    let project = native_project(t.path());
    let p = project.to_str().unwrap();

    let o = refresher(&home, &["add", p, "--dry-run"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("kind = \"native\"") && stdout(&o).contains("dry run"));
    assert!(
        !std::fs::read_to_string(home.join("config.toml")).unwrap().contains("demo-project"),
        "dry run saves nothing"
    );

    let o = refresher(&home, &["add", p]);
    assert!(o.status.success(), "{}", stderr(&o));
    let cfg = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(cfg.contains("name = \"demo-project\"") && cfg.contains("scheme = \"Demo\""));

    let o = refresher(&home, &["add", p]);
    assert!(!o.status.success() && stderr(&o).contains("already registered"));

    let o = refresher(&home, &["add", p, "--name", "../../escape"]);
    assert!(!o.status.success(), "unsafe names are refused");

    assert!(refresher(&home, &["disable", "demo-project"]).status.success());
    assert!(
        std::fs::read_to_string(home.join("config.toml"))
            .unwrap()
            .contains("enabled = false")
    );
    assert!(refresher(&home, &["enable", "demo-project"]).status.success());
    let o = refresher(&home, &["disable", "nope"]);
    assert!(!o.status.success() && stderr(&o).contains("no app named"));

    let o = refresher(&home, &["remove", "demo-project"]);
    assert!(o.status.success());
    assert!(stdout(&refresher(&home, &["list"])).contains("no apps registered"));
}

#[test]
fn status_shows_every_state() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let project = native_project(t.path());
    let p = project.display();
    write_config(
        &home,
        &format!(
            "[[apps]]\nname = \"fresh\"\npath = \"{p}\"\nkind = \"native\"\n\n[[apps]]\nname = \"old\"\npath = \"{p}\"\nkind = \"native\"\n\n[[apps]]\nname = \"never\"\npath = \"{p}\"\nkind = \"native\"\n"
        ),
    );
    let now = chrono::Utc::now();
    let ts = |d: chrono::Duration| (now + d).to_rfc3339();
    let state = format!(
        r#"{{"apps":{{
          "fresh":{{"installs":{{"U":{{"device_name":"Test iPhone","installed_at":"{}","expires_at":"{}","team_id":"T","fingerprint":"x"}}}}}},
          "old":{{"installs":{{"U":{{"device_name":"Test iPhone","installed_at":"{}","expires_at":"{}","team_id":"T","fingerprint":"x"}}}},
                  "last_run":{{"at":"{}","ok":false,"action":"rebuild","message":"build failed"}}}}
        }}}}"#,
        ts(chrono::Duration::zero()),
        ts(chrono::Duration::days(6)),
        ts(chrono::Duration::days(-9)),
        ts(chrono::Duration::days(-2)),
        ts(chrono::Duration::zero()),
    );
    std::fs::write(home.join("state.json"), state).unwrap();
    let o = refresher(&home, &["status"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("expires in 5d") || out.contains("expires in 6d"), "{out}");
    assert!(out.contains("expired 2d"), "{out}");
    assert!(out.contains("not installed by refresher yet"), "{out}");
    assert!(out.contains("failed"), "{out}");
}

#[test]
fn background_with_nothing_due_is_silent() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let project = native_project(t.path());
    write_config(
        &home,
        &format!("[[apps]]\nname = \"never\"\npath = \"{}\"\nkind = \"native\"\n", project.display()),
    );
    let o = refresher(&home, &["refresh", "--background"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).is_empty() && stderr(&o).is_empty(), "silent when nothing is due");
    let check = std::fs::read_to_string(home.join("background.json")).unwrap();
    assert!(check.contains("nothing due"));
    assert!(
        std::fs::read_dir(home.join("logs")).map(|d| d.count()).unwrap_or(0) == 0,
        "no run log written"
    );
}

#[test]
fn config_typos_are_reported() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "[global]\nrefresh_before_day = 1\n").unwrap();
    let o = refresher(&home, &["list"]);
    assert!(o.status.success());
    assert!(stderr(&o).contains("unknown key 'refresh_before_day'"), "{}", stderr(&o));
}
