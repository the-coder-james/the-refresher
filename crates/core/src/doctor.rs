//! Environment checks behind `refresher doctor` (and the GUI's health panel).

use serde::Serialize;

use crate::build::xcode;
use crate::config::{AppKind, Config};
use crate::exec::{self, StepEnv};
use crate::paths::Paths;
use crate::{device, schedule, team};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
}

fn check(name: impl Into<String>, level: Level, detail: impl Into<String>) -> Check {
    Check {
        name: name.into(),
        level,
        detail: detail.into(),
    }
}

pub fn run(cfg: &Config, paths: &Paths) -> Vec<Check> {
    let mut out = vec![];
    let g = &cfg.global;

    let has_source = cfg.apps.iter().any(|a| a.kind.from_source());
    let has_ipa = cfg.apps.iter().any(|a| a.kind == AppKind::Ipa);
    if !cfg!(target_os = "macos") || has_ipa {
        out.extend(apple_id_checks(cfg));
    }
    if !cfg!(target_os = "macos") {
        if has_source {
            out.push(check(
                "platform",
                Level::Warn,
                "source apps build only on macOS — on this computer register the .ipa files a Mac exports",
            ));
        }
        for app in cfg.apps.iter().filter(|a| a.kind == AppKind::Ipa) {
            out.push(app_tools(cfg, app));
        }
        out.push(check("config", Level::Ok, paths.config_file().display().to_string()));
        for w in &cfg.warnings {
            out.push(check("config", Level::Warn, w.clone()));
        }
        return out;
    }

    let dev_dir = Some(g.developer_dir.clone()).filter(|d| d.exists());
    match xcode::version(dev_dir.as_deref()) {
        Ok(v) if g.xcode_major > 0 && !v.starts_with(&format!("{}.", g.xcode_major)) && v != g.xcode_major.to_string() => out.push(check(
            "xcode",
            Level::Fail,
            format!("Xcode {v}, config expects {}.x", g.xcode_major),
        )),
        Ok(v) => out.push(check("xcode", Level::Ok, format!("Xcode {v} ({})", g.developer_dir.display()))),
        Err(e) => out.push(check("xcode", Level::Fail, format!("{e:#}"))),
    }

    match team::resolve(&g.team_id) {
        Ok(t) => out.push(check("team", Level::Ok, format!("{} {}", t.id, t.name))),
        Err(e) => out.push(check("team", Level::Fail, format!("{e:#}"))),
    }

    match exec::capture("security", &["find-identity", "-v", "-p", "codesigning"], None) {
        Ok(s) if s.contains("Apple Development") => {
            let n = s.lines().filter(|l| l.contains("Apple Development")).count();
            out.push(check(
                "signing identity",
                Level::Ok,
                format!("{n} Apple Development certificate(s) in the keychain"),
            ))
        }
        Ok(_) => out.push(check(
            "signing identity",
            Level::Warn,
            "no Apple Development certificate yet — xcodebuild creates one on the first build if Xcode is signed in",
        )),
        Err(e) => out.push(check("signing identity", Level::Warn, format!("{e:#}"))),
    }

    match device::list() {
        Ok(ds) => match device::select(&ds, &g.device) {
            Ok(d) => out.push(check(
                "device",
                Level::Ok,
                format!(
                    "{} ({}, {}, iOS {}, Developer Mode on)",
                    d.name,
                    d.model,
                    d.transport_label(),
                    d.os_version
                ),
            )),
            Err(e) => out.push(check("device", Level::Fail, format!("{e:#}"))),
        },
        Err(e) => out.push(check("device", Level::Fail, format!("{e:#}"))),
    }

    let enabled = cfg.apps.iter().filter(|a| a.enabled).count();
    out.push(check(
        "free-account limit",
        if enabled > g.max_active_apps { Level::Warn } else { Level::Ok },
        format!(
            "{enabled} enabled app(s); a free Apple ID allows {} active sideloaded apps",
            g.max_active_apps
        ),
    ));

    for app in &cfg.apps {
        out.push(app_tools(cfg, app));
    }

    out.push(match schedule::status(&crate::paths::home_dir().unwrap_or_default()) {
        Some(s) => check("schedule", Level::Ok, s),
        None => check(
            "schedule",
            Level::Warn,
            "no daily job — `refresher schedule install` keeps apps from expiring",
        ),
    });
    out.push(check("config", Level::Ok, paths.config_file().display().to_string()));
    for w in &cfg.warnings {
        out.push(check("config", Level::Warn, w.clone()));
    }
    out
}

/// Check an app's tools inside the same shell environment its build uses
/// (PATH, nvm + .nvmrc), so "works in my terminal" vs "fails in the job"
/// shows up here.
fn app_tools(cfg: &Config, app: &crate::config::AppEntry) -> Check {
    let name = format!("app {}", app.name);
    if app.kind != AppKind::Ipa && !app.path.is_dir() {
        return check(name, Level::Fail, format!("{} is missing", app.path.display()));
    }
    if app.kind == AppKind::Ipa {
        return if app.path.is_file() {
            let age = std::fs::metadata(&app.path)
                .and_then(|m| m.modified())
                .ok()
                .map(chrono::DateTime::<chrono::Utc>::from);
            check(
                name,
                Level::Ok,
                format!(
                    "ipa {}{}",
                    app.path.display(),
                    age.map(|t| format!(", exported {}", t.with_timezone(&chrono::Local).format("%b %-d %H:%M")))
                        .unwrap_or_default()
                ),
            )
        } else {
            check(name, Level::Fail, format!("{} is missing", app.path.display()))
        };
    }
    let mut tools = vec!["git"];
    match app.kind {
        AppKind::Flutter => tools.extend(["flutter", "pod"]),
        AppKind::Expo => {
            tools.extend(["node", "pod"]);
            if app.prepare.iter().any(|s| s.starts_with("yarn")) {
                tools.push("yarn");
            } else if app.prepare.iter().any(|s| s.starts_with("pnpm")) {
                tools.push("pnpm");
            } else if app.prepare.iter().any(|s| s.starts_with("bun")) {
                tools.push("bun");
            } else {
                tools.push("npm");
            }
        }
        AppKind::Native => {
            if app.prepare.iter().any(|s| s.contains("pod install")) {
                tools.push("pod");
            }
        }
        AppKind::Ipa => unreachable!("handled above"),
    }
    let script = format!(
        "missing=''; for t in {}; do command -v $t >/dev/null 2>&1 || missing=\"$missing $t\"; done; \
         if [ -n \"$missing\" ]; then echo \"missing:$missing\"; exit 1; fi; \
         command -v node >/dev/null 2>&1 && echo \"node $(node -v)\" || true",
        tools.join(" ")
    );
    // Only the shell setup matters here; skip sourcing env_script (it may
    // print secrets or need network).
    let env = StepEnv {
        cwd: app.path.clone(),
        extra_path: cfg.extra_path(),
        developer_dir: Some(cfg.global.developer_dir.clone()).filter(|d| d.exists()),
        env_script: None,
        env: app.env.clone(),
        timeout: Some(std::time::Duration::from_secs(60)),
    };
    let mut lines = vec![];
    match exec::run(&env, &script, &mut |l| lines.push(l.to_string())) {
        Ok(()) => check(
            name,
            Level::Ok,
            format!(
                "{} — {} found{}",
                app.kind,
                tools.join(", "),
                lines.last().map(|l| format!(", {l}")).unwrap_or_default()
            ),
        ),
        Err(_) => check(name, Level::Fail, lines.join(" ").trim().to_string()),
    }
}

/// Apple ID + usbmuxd, for `ipa` apps.
fn apple_id_checks(cfg: &Config) -> Vec<Check> {
    let mut out = vec![];
    match cfg.global.apple_id.as_deref().filter(|e| !e.is_empty()) {
        None => out.push(check("apple id", Level::Fail, "not signed in — run `refresher login`")),
        Some(email) => match crate::appleid::load_password(email) {
            Ok(Some(_)) => out.push(check("apple id", Level::Ok, format!("{email} (password in the OS keychain)"))),
            Ok(None) => out.push(check(
                "apple id",
                Level::Fail,
                format!("no saved password for {email} — run `refresher login`"),
            )),
            Err(e) => out.push(check("apple id", Level::Fail, format!("keychain: {e:#}"))),
        },
    }
    match crate::appleid::list_devices() {
        Ok(ds) if ds.is_empty() => out.push(check("usbmuxd", Level::Warn, "running, but no iPhone connected")),
        Ok(ds) => out.push(check(
            "usbmuxd",
            Level::Ok,
            ds.iter()
                .map(|d| format!("{} ({})", d.name, d.transport))
                .collect::<Vec<_>>()
                .join(", "),
        )),
        Err(e) => out.push(check("usbmuxd", Level::Fail, format!("{e:#}"))),
    }
    out
}
