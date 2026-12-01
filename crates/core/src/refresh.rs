//! The refresh pipeline: decide → build/sign → install → record → report.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::build::{self, xcode};
use crate::config::{AppEntry, Config};
use crate::device::{self, Device, devicectl};
use crate::exec::{self, StepEnv};
use crate::lock::RunLock;
use crate::paths::Paths;
use crate::state::{AppState, Install, RunRecord, State};
use crate::team::{self, Team};
use crate::{artifacts, fingerprint, notify, provision};

#[derive(Clone, Default)]
pub struct RefreshOptions {
    /// App names; empty means every enabled app.
    pub apps: Vec<String>,
    /// Full rebuild even when nothing changed.
    pub force: bool,
    /// Only touch apps whose install expires within `refresh_before_days`
    /// (what the scheduled job runs). Source changes alone don't trigger it.
    pub only_expiring: bool,
    /// Overrides `global.device`.
    pub device: Option<String>,
    /// Print the plan and the exact scripts; change nothing.
    pub dry_run: bool,
    /// Overrides `global.launch_after_install`.
    pub launch: Option<bool>,
    /// Overrides `global.notify`.
    pub notify: Option<bool>,
    /// Build, sign and export the IPA, but leave the phone alone.
    pub no_install: bool,
    /// The scheduled job: only enabled apps that are installed and inside
    /// their expiry window; exit at once (no Xcode, no device query, no log)
    /// when none are; skip if another refresh is running; throttle warnings.
    pub background: bool,
    /// Answers Apple ID 2FA for `ipa` apps. None = fail instead of asking
    /// (scheduled runs, the GUI).
    pub two_factor: Option<crate::appleid::TwoFactorPrompt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// Installed build matches the source and isn't close to expiring.
    UpToDate,
    /// `--only-expiring` and the install still has time left.
    NotExpiring,
    /// Source unchanged: xcodebuild only (incremental) for a fresh profile.
    Resign,
    /// Prepare steps + xcodebuild.
    Rebuild,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::UpToDate => "up to date",
            Action::NotExpiring => "not expiring yet",
            Action::Resign => "re-signed",
            Action::Rebuild => "rebuilt",
        }
    }
    pub fn changes_device(self) -> bool {
        matches!(self, Action::Resign | Action::Rebuild)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AppOutcome {
    pub app: String,
    pub action: Action,
    pub ok: bool,
    pub message: String,
    pub version: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub duration_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub device: Option<Device>,
    pub team: Option<Team>,
    pub outcomes: Vec<AppOutcome>,
    pub log_file: Option<PathBuf>,
    pub dry_run: bool,
}

impl RunReport {
    pub fn all_ok(&self) -> bool {
        self.outcomes.iter().all(|o| o.ok)
    }
}

/// Progress sink. The CLI prints; the GUI forwards to the window.
pub trait Reporter: Send + Sync {
    /// A headline: the step about to run.
    fn phase(&self, app: &str, msg: &str);
    /// One line of tool output (xcodebuild, pod, yarn…).
    fn line(&self, app: &str, line: &str);
    fn warn(&self, msg: &str);
    fn finished(&self, outcome: &AppOutcome);
}

/// Reporter that discards everything.
pub struct Silent;
impl Reporter for Silent {
    fn phase(&self, _: &str, _: &str) {}
    fn line(&self, _: &str, _: &str) {}
    fn warn(&self, _: &str) {}
    fn finished(&self, _: &AppOutcome) {}
}

/// Mirrors everything the reporter sees into the run's log file.
struct Tee<'a> {
    inner: &'a dyn Reporter,
    file: Option<Mutex<File>>,
}

impl Tee<'_> {
    fn write(&self, s: &str) {
        if let Some(f) = &self.file
            && let Ok(mut f) = f.lock()
        {
            let _ = writeln!(f, "{s}");
        }
    }
    fn phase(&self, app: &str, msg: &str) {
        self.write(&format!("[{}] [{app}] ▸ {msg}", chrono::Local::now().format("%H:%M:%S")));
        self.inner.phase(app, msg);
    }
    fn line(&self, app: &str, line: &str) {
        self.write(&format!("[{app}] {line}"));
        self.inner.line(app, line);
    }
    fn warn(&self, msg: &str) {
        self.write(&format!("warning: {msg}"));
        self.inner.warn(msg);
    }
}

pub fn refresh(cfg: &Config, paths: &Paths, opts: &RefreshOptions, reporter: &dyn Reporter) -> Result<RunReport> {
    paths.ensure()?;
    if opts.background {
        return background(cfg, paths, opts, reporter);
    }
    let notify_on = opts.notify.unwrap_or(cfg.global.notify) && !opts.dry_run;
    match run(cfg, paths, opts, reporter) {
        Ok(report) => {
            if notify_on {
                notify_summary(&report);
            }
            Ok(report)
        }
        Err(e) => {
            if notify_on {
                notify::send("iOS refresh failed", format!("{e:#}").lines().next().unwrap_or_default());
            }
            Err(e)
        }
    }
}

impl RunReport {
    fn empty() -> Self {
        Self {
            device: None,
            team: None,
            outcomes: vec![],
            log_file: None,
            dry_run: false,
        }
    }
}

/// Enabled, installed apps whose soonest install expires within the window.
/// Never-installed apps are left for a manual first refresh.
pub fn due_apps(cfg: &Config, state: &State, now: DateTime<Utc>) -> Vec<String> {
    let window = Duration::days(cfg.global.refresh_before_days.into());
    cfg.apps
        .iter()
        .filter(|a| a.enabled)
        .filter(|a| state.current_install(&a.name).is_some_and(|(_, i)| i.expires_at <= now + window))
        .map(|a| a.name.clone())
        .collect()
}

/// Warn about an app we can't refresh only when it is close to expiring,
/// and at most every 6 hours, so a 30-minute check doesn't nag.
pub fn should_warn(soonest: DateTime<Utc>, last_warned: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    soonest - now <= Duration::hours(12) && last_warned.is_none_or(|l| now - l >= Duration::hours(6))
}

fn background(cfg: &Config, paths: &Paths, opts: &RefreshOptions, reporter: &dyn Reporter) -> Result<RunReport> {
    use crate::state::BackgroundCheck;
    let now = Utc::now();
    let record = |ok: bool, summary: String, due: &[String]| {
        BackgroundCheck {
            at: Utc::now(),
            ok,
            summary,
            due: due.to_vec(),
        }
        .save(paths)
    };
    let mut state = State::load(paths)?;
    let due = due_apps(cfg, &state, now);
    if due.is_empty() {
        record(true, "nothing due".into(), &[]);
        return Ok(RunReport::empty());
    }
    // A manual refresh is already on it. Otherwise keep the lock through
    // the run, so nothing can start in between.
    let lock = match RunLock::acquire(&paths.lock_file()) {
        Ok(lock) => lock,
        Err(_) => {
            record(true, "skipped — another refresh was running".into(), &due);
            return Ok(RunReport::empty());
        }
    };
    let soonest = due
        .iter()
        .filter_map(|n| state.current_install(n).map(|(_, i)| i.expires_at))
        .min()
        .unwrap_or(now);
    let notify_on = opts.notify.unwrap_or(cfg.global.notify);
    let sub = RefreshOptions {
        apps: due.clone(),
        only_expiring: true,
        background: false,
        ..opts.clone()
    };
    let result = run_locked(cfg, paths, &sub, reporter, Some(lock));

    let mut state = State::load(paths).unwrap_or(std::mem::take(&mut state));
    let failed: Vec<String> = match &result {
        Ok(r) => r.outcomes.iter().filter(|o| !o.ok).map(|o| o.app.clone()).collect(),
        Err(_) => due.clone(),
    };
    let why = match &result {
        Err(e) => format!("{e:#}").lines().next().unwrap_or_default().to_string(),
        Ok(_) => "the build or install failed — see the log".into(),
    };
    if failed.is_empty() {
        if notify_on && let Ok(r) = &result {
            notify_summary(r);
        }
        record(true, format!("refreshed {}", due.join(", ")), &due);
        state.background_warned_at = None;
    } else {
        record(false, format!("couldn't refresh {}: {why}", failed.join(", ")), &due);
        if notify_on && should_warn(soonest, state.background_warned_at, now) {
            notify::send(
                &format!(
                    "{} expires {}",
                    failed.join(", "),
                    crate::util::expiry_phrase(soonest).replace("expires ", "")
                ),
                &format!("Couldn't refresh: {why}. Unlock the iPhone on the Mac's Wi-Fi or plug it in."),
            );
            state.background_warned_at = Some(now);
        }
    }
    let _ = state.save(paths);
    result
}

fn run(cfg: &Config, paths: &Paths, opts: &RefreshOptions, reporter: &dyn Reporter) -> Result<RunReport> {
    run_locked(cfg, paths, opts, reporter, None)
}

/// `held`: a lock the caller already took (background mode).
fn run_locked(cfg: &Config, paths: &Paths, opts: &RefreshOptions, reporter: &dyn Reporter, held: Option<RunLock>) -> Result<RunReport> {
    let _lock = match held {
        Some(l) => Some(l),
        None if opts.dry_run => None,
        None => Some(RunLock::acquire(&paths.lock_file())?),
    };
    if !opts.dry_run {
        paths.prune(50);
    }

    let apps = select_apps(cfg, &opts.apps)?;
    let log_file = (!opts.dry_run).then(|| {
        paths
            .logs_dir()
            .join(format!("{}.log", chrono::Local::now().format("%Y%m%d-%H%M%S")))
    });
    let tee = Tee {
        inner: reporter,
        file: log_file.as_ref().and_then(|p| File::create(p).ok()).map(Mutex::new),
    };

    if apps.len() > cfg.global.max_active_apps {
        tee.warn(&format!(
            "{} apps target this device, but a free Apple ID allows only {} sideloaded apps at once",
            apps.len(),
            cfg.global.max_active_apps
        ));
    }

    // --- preflight, per backend ------------------------------------------
    // Source apps need Xcode + devicectl (macOS); ipa apps need an Apple ID
    // and usbmuxd. Each is checked only if a selected app needs it, and a
    // failed preflight fails only that backend's apps.
    let source_ctx = apps.iter().any(|a| a.kind.from_source()).then(|| source_preflight(cfg, opts, &tee));
    let ipa_ctx = apps.iter().any(|a| !a.kind.from_source()).then(|| ipa_preflight(cfg, opts, &tee));
    if !matches!(source_ctx, Some(Ok(_))) && !matches!(ipa_ctx, Some(Ok(_))) {
        // Nothing can run: surface the reason as the run's error (the
        // scheduled job turns it into a notification), and record it on
        // each app so `status` and the app cards show the failure.
        let err = match (source_ctx, ipa_ctx) {
            (Some(Err(e)), _) | (_, Some(Err(e))) => e,
            _ => anyhow::anyhow!("nothing to run"),
        };
        if !opts.dry_run {
            let mut state = State::load(paths).unwrap_or_default();
            let first = format!("{err:#}").lines().next().unwrap_or_default().to_string();
            for app in &apps {
                state.apps.entry(app.name.clone()).or_default().last_run = Some(RunRecord {
                    at: Utc::now(),
                    ok: false,
                    action: "not started".into(),
                    message: first.clone(),
                });
            }
            let _ = state.save(paths);
            tee.write(&format!("FAILED before any app could start — {err:#}"));
        }
        return Err(err);
    }

    let mut state = State::load(paths)?;
    let mut outcomes = vec![];
    for app in apps {
        let started = Instant::now();
        let (udid, result) = if app.kind.from_source() {
            match source_ctx.as_ref().expect("checked above") {
                Ok(c) => (
                    Some(c.device.udid.clone()),
                    refresh_app(
                        cfg,
                        paths,
                        opts,
                        &tee,
                        &mut state,
                        app,
                        &c.device,
                        &c.team,
                        c.developer_dir.as_deref(),
                    ),
                ),
                Err(e) => (None, Err((Action::Rebuild, anyhow::anyhow!("{e:#}")))),
            }
        } else {
            match ipa_ctx.as_ref().expect("checked above") {
                Ok(c) => (Some(c.udid.clone()), refresh_ipa(cfg, opts, &tee, &mut state, app, c)),
                Err(e) => (None, Err((Action::Resign, anyhow::anyhow!("{e:#}")))),
            }
        };
        let outcome = match result {
            Ok((action, version, expires_at, message)) => AppOutcome {
                app: app.name.clone(),
                action,
                ok: true,
                message,
                version,
                expires_at,
                duration_secs: started.elapsed().as_secs(),
            },
            Err((action, e)) => AppOutcome {
                app: app.name.clone(),
                action,
                ok: false,
                message: format!("{e:#}"),
                version: None,
                expires_at: udid.and_then(|u| state.apps.get(&app.name).and_then(|s| s.installs.get(&u)).map(|i| i.expires_at)),
                duration_secs: started.elapsed().as_secs(),
            },
        };
        if !opts.dry_run {
            let st = state.apps.entry(app.name.clone()).or_default();
            st.last_run = Some(RunRecord {
                at: Utc::now(),
                ok: outcome.ok,
                action: outcome.action.label().into(),
                message: outcome.message.lines().next().unwrap_or_default().to_string(),
            });
            state.save(paths)?;
        }
        tee.write(&format!(
            "[{}] {} — {}",
            outcome.app,
            if outcome.ok { "OK" } else { "FAILED" },
            outcome.message
        ));
        reporter.finished(&outcome);
        outcomes.push(outcome);
    }

    let (device, team) = match source_ctx {
        Some(Ok(c)) => (Some(c.device), Some(c.team)),
        _ => (None, None),
    };
    Ok(RunReport {
        device,
        team,
        outcomes,
        log_file,
        dry_run: opts.dry_run,
    })
}

struct SourceCtx {
    device: Device,
    team: Team,
    developer_dir: Option<PathBuf>,
}

fn source_preflight(cfg: &Config, opts: &RefreshOptions, tee: &Tee) -> Result<SourceCtx> {
    if !cfg!(target_os = "macos") {
        bail!(
            "building from source needs macOS + Xcode. On this computer, register the .ipa a Mac exports instead \
             (`refresher add path/to/app.ipa`) — see `ipa_drop_dir`"
        );
    }
    let developer_dir = Some(cfg.global.developer_dir.clone()).filter(|d| d.exists());
    let xcode_version = xcode::version(developer_dir.as_deref())?;
    if cfg.global.xcode_major > 0
        && !xcode_version.starts_with(&format!("{}.", cfg.global.xcode_major))
        && xcode_version != cfg.global.xcode_major.to_string()
    {
        bail!(
            "Xcode {xcode_version} at {} but config expects Xcode {}.x",
            cfg.global.developer_dir.display(),
            cfg.global.xcode_major
        );
    }
    tee.phase("-", &format!("Xcode {xcode_version}"));

    let selector = opts.device.as_deref().unwrap_or(&cfg.global.device);
    let device = match device::list().and_then(|ds| device::select(&ds, selector)) {
        Ok(d) => d,
        Err(e) if opts.dry_run => {
            tee.warn(&format!("{e:#}"));
            placeholder_device()
        }
        Err(e) => return Err(e),
    };
    tee.phase(
        "-",
        &format!(
            "device {} ({}, {}, iOS {})",
            device.name,
            device.udid,
            device.transport_label(),
            device.os_version
        ),
    );
    let team = team::resolve(&cfg.global.team_id)?;
    tee.phase(
        "-",
        &format!(
            "team {}{}",
            team.id,
            if team.name.is_empty() {
                String::new()
            } else {
                format!(" — {}", team.name)
            }
        ),
    );
    Ok(SourceCtx {
        device,
        team,
        developer_dir,
    })
}

struct IpaCtx {
    udid: String,
    device_name: String,
    email: String,
    password: String,
}

fn ipa_preflight(cfg: &Config, opts: &RefreshOptions, tee: &Tee) -> Result<IpaCtx> {
    let email = cfg
        .global
        .apple_id
        .clone()
        .filter(|e| !e.is_empty())
        .context("no Apple ID set for .ipa apps — run `refresher login` once")?;
    let password = match crate::appleid::load_password(&email)? {
        Some(p) => p,
        None if opts.dry_run => String::new(),
        None => bail!("no saved password for {email} — run `refresher login`"),
    };
    let selector = opts.device.as_deref().unwrap_or(&cfg.global.device);
    let devices = crate::appleid::list_devices();
    let picked = devices.and_then(|ds| {
        let auto = selector.is_empty() || selector.eq_ignore_ascii_case("auto");
        ds.into_iter()
            .find(|d| auto || d.udid == selector || d.name == selector)
            .with_context(|| {
                format!(
                    "no iPhone reachable through usbmuxd{}",
                    if auto { String::new() } else { format!(" matches '{selector}'") }
                )
            })
    });
    let (udid, device_name, transport) = match picked {
        Ok(d) => (d.udid, d.name, d.transport),
        Err(e) if opts.dry_run => {
            tee.warn(&format!("{e:#}"));
            ("<device-udid>".into(), "<device>".into(), "?".into())
        }
        Err(e) => return Err(e),
    };
    tee.phase("-", &format!("Apple ID {email} · device {device_name} ({udid}, {transport})"));
    Ok(IpaCtx {
        udid,
        device_name,
        email,
        password,
    })
}

/// Re-sign a prebuilt `.ipa` with the Apple ID and install it.
fn refresh_ipa(cfg: &Config, opts: &RefreshOptions, tee: &Tee, state: &mut State, app: &AppEntry, ctx: &IpaCtx) -> AppResult {
    let name = app.name.as_str();
    if !app.path.is_file() {
        return Err((
            Action::Resign,
            anyhow::anyhow!("{} is missing — has the Mac exported it yet?", app.path.display()),
        ));
    }
    let fp = fingerprint::fingerprint(app).map_err(|e| (Action::Resign, e))?;
    let action = decide(
        state.apps.get(name),
        &ctx.udid,
        Some(fp.as_str()),
        true,
        Duration::days(cfg.global.refresh_before_days.into()),
        opts.force,
        opts.only_expiring,
        Utc::now(),
    );
    if let Some(i) = (!action.changes_device())
        .then(|| state.apps.get(name).and_then(|s| s.installs.get(&ctx.udid)))
        .flatten()
    {
        tee.phase(name, &format!("{} — {}", action.label(), crate::util::expiry_phrase(i.expires_at)));
        return Ok((action, i.version.clone(), Some(i.expires_at), action.label().into()));
    }
    tee.phase(
        name,
        &format!(
            "{} → sign with Apple ID {} and install on {}",
            app.path.display(),
            ctx.email,
            ctx.device_name
        ),
    );
    if opts.dry_run {
        return Ok((action, None, None, "dry run: would re-sign the IPA and install it".into()));
    }
    if opts.no_install {
        return Ok((action, None, None, "skipped: an .ipa has nothing to build (--no-install)".into()));
    }
    let prompt = opts.two_factor.clone().unwrap_or_else(crate::appleid::non_interactive);
    let installed = crate::appleid::install_ipa(
        crate::appleid::InstallRequest {
            ipa: &app.path,
            anisette_url: cfg.global.anisette_url.as_deref(),
            email: &ctx.email,
            password: &ctx.password,
            team_id: Some(&cfg.global.team_id),
            device: &ctx.udid,
            prompt,
        },
        &|l: &str| tee.phase(name, l),
    )
    .map_err(|e| (action, e))?;

    let st = state.apps.entry(name.to_string()).or_default();
    st.fingerprint = Some(fp.clone());
    st.built_at = Some(Utc::now());
    st.app_path = Some(app.path.clone());
    st.bundle_id = Some(installed.bundle_id.clone());
    st.version = Some(installed.version.clone());
    st.installs.insert(
        installed.udid.clone(),
        Install {
            device_name: installed.device_name.clone(),
            installed_at: Utc::now(),
            expires_at: installed.expires,
            team_id: installed.team_id.clone(),
            fingerprint: fp,
            version: Some(installed.version.clone()),
        },
    );
    Ok((
        action,
        Some(installed.version),
        Some(installed.expires),
        format!(
            "{} — expires {}",
            action.label(),
            installed.expires.with_timezone(&chrono::Local).format("%a %b %-d %H:%M")
        ),
    ))
}

fn select_apps<'a>(cfg: &'a Config, names: &[String]) -> Result<Vec<&'a AppEntry>> {
    if cfg.apps.is_empty() {
        bail!("no apps registered — run `refresher add <dir>` first");
    }
    if names.is_empty() {
        return Ok(cfg.apps.iter().filter(|a| a.enabled).collect());
    }
    names
        .iter()
        .map(|n| cfg.app(n).with_context(|| format!("no app named '{n}' (see `refresher list`)")))
        .collect()
}

fn placeholder_device() -> Device {
    Device {
        udid: "<device-udid>".into(),
        name: "<device>".into(),
        model: String::new(),
        os_version: "?".into(),
        transport: None,
        paired: false,
        developer_mode: "unknown".into(),
    }
}

type AppResult = std::result::Result<(Action, Option<String>, Option<DateTime<Utc>>, String), (Action, anyhow::Error)>;

/// Decide what an app needs. Pure, so it is unit-tested.
#[allow(clippy::too_many_arguments)]
pub fn decide(
    state: Option<&AppState>,
    udid: &str,
    fingerprint_now: Option<&str>,
    workspace_ready: bool,
    refresh_before: Duration,
    force: bool,
    only_expiring: bool,
    now: DateTime<Utc>,
) -> Action {
    if force {
        return Action::Rebuild;
    }
    let install = state.and_then(|s| s.installs.get(udid));
    let expiring = install.is_none_or(|i| i.expires_at <= now + refresh_before);
    let installed_current = install.is_some_and(|i| Some(i.fingerprint.as_str()) == fingerprint_now);
    if installed_current && !expiring {
        return Action::UpToDate;
    }
    if only_expiring && install.is_some() && !expiring {
        return Action::NotExpiring;
    }
    let built_current = state.is_some_and(|s| {
        s.fingerprint.as_deref() == fingerprint_now && fingerprint_now.is_some() && s.app_path.as_ref().is_some_and(|p| p.exists())
    });
    if built_current && workspace_ready {
        Action::Resign
    } else {
        Action::Rebuild
    }
}

#[allow(clippy::too_many_arguments)]
fn refresh_app(
    cfg: &Config,
    paths: &Paths,
    opts: &RefreshOptions,
    tee: &Tee,
    state: &mut State,
    app: &AppEntry,
    device: &Device,
    team: &Team,
    developer_dir: Option<&Path>,
) -> AppResult {
    let name = app.name.as_str();
    if !app.path.is_dir() {
        return Err((
            Action::Rebuild,
            anyhow::anyhow!("source directory {} is missing", app.path.display()),
        ));
    }
    let fp_now = fingerprint::fingerprint(app)
        .map_err(|e| tee.warn(&format!("{name}: fingerprint failed: {e:#}")))
        .ok();
    let workspace_ready = xcode::resolve_container(app).is_ok();
    let action = decide(
        state.apps.get(name),
        &device.udid,
        fp_now.as_deref(),
        workspace_ready,
        Duration::days(cfg.global.refresh_before_days.into()),
        opts.force,
        opts.only_expiring,
        Utc::now(),
    );

    let current = state.apps.get(name).and_then(|s| s.installs.get(&device.udid));
    if !action.changes_device() {
        let install = current.expect("skip implies an install record");
        tee.phase(
            name,
            &format!("{} — {}", action.label(), crate::util::expiry_phrase(install.expires_at)),
        );
        return Ok((action, install.version.clone(), Some(install.expires_at), action.label().into()));
    }
    tee.phase(
        name,
        &match action {
            Action::Resign => "source unchanged → re-sign only (xcodebuild, no prepare steps)".to_string(),
            _ if opts.force => "forced full rebuild".to_string(),
            _ if current.is_none() => "not installed by this tool yet → full build".to_string(),
            _ => "source changed → full rebuild".to_string(),
        },
    );

    let step_env = StepEnv {
        cwd: app.path.clone(),
        extra_path: cfg.extra_path(),
        developer_dir: developer_dir.map(Path::to_path_buf),
        env_script: app.env_script.clone(),
        env: app.env.clone(),
        timeout: (cfg.global.step_timeout_minutes > 0)
            .then(|| std::time::Duration::from_secs(60 * u64::from(cfg.global.step_timeout_minutes))),
    };
    let derived = paths.derived_dir(name);
    let fail = |e: anyhow::Error| (action, e);

    // Make xcodebuild fetch a fresh 7-day profile instead of reusing a
    // cached one that is about to lapse.
    let deadline = Utc::now() + Duration::days(cfg.global.refresh_before_days.into());
    let bundle_hint = state
        .apps
        .get(name)
        .and_then(|s| s.bundle_id.clone())
        .or_else(|| app.bundle_id.clone());
    if let Some(bundle) = &bundle_hint {
        for (path, p) in provision::expiring_cached_profiles(&team.id, bundle, deadline) {
            if opts.dry_run {
                tee.phase(name, &format!("would move aside cached profile {} (expires {})", p.uuid, p.expires));
                continue;
            }
            let backup = paths.profile_backup_dir();
            let _ = std::fs::create_dir_all(&backup);
            let target = backup.join(path.file_name().unwrap_or_default());
            match std::fs::rename(&path, &target) {
                Ok(()) => tee.phase(name, &format!("moved expiring cached profile {} aside", p.uuid)),
                Err(e) => tee.warn(&format!("{name}: could not move {}: {e}", path.display())),
            }
        }
    }

    let mut on_line = |l: &str| tee.line(name, l);
    if action == Action::Rebuild {
        for step in &app.prepare {
            tee.phase(name, &format!("$ {step}"));
            if opts.dry_run {
                for l in step_env.render_redacted(step).lines() {
                    tee.line(name, &format!("    {l}"));
                }
                continue;
            }
            exec::run(&step_env, step, &mut on_line).map_err(fail)?;
        }
    }

    // In a dry run prebuild hasn't generated the workspace yet.
    let (container, scheme) = match xcode::resolve_container(app) {
        Ok(c) => c,
        Err(_) if opts.dry_run => (
            PathBuf::from("ios/<generated>.xcworkspace"),
            app.scheme.clone().unwrap_or_else(|| "<scheme>".into()),
        ),
        Err(e) => return Err(fail(e)),
    };
    let build_cmd = xcode::command(&xcode::XcodebuildArgs {
        container: &container,
        scheme: &scheme,
        configuration: &app.configuration,
        udid: &device.udid,
        team_id: &team.id,
        derived: &derived,
        wrapper: app.build_wrapper.as_deref(),
    });
    tee.phase(
        name,
        &format!("xcodebuild {} ({}) — signing with team {}", scheme, app.configuration, team.id),
    );
    if opts.dry_run {
        for l in step_env.render_redacted(&build_cmd).lines() {
            tee.line(name, &format!("    {l}"));
        }
        tee.phase(name, &format!("would install on {} and record the new expiry", device.name));
        return Ok((
            action,
            None,
            None,
            format!("dry run: would {}", if action == Action::Resign { "re-sign" } else { "rebuild" }),
        ));
    }
    // React Native's build phases delete Pods/ folders with Node's rmSync,
    // which loses a race when something re-creates .DS_Store files mid-delete
    // (ENOTEMPTY). That's transient, so retry the build a couple of times.
    let mut attempt = 0;
    loop {
        attempt += 1;
        let saw_race = std::cell::Cell::new(false);
        let result = exec::run(&step_env, &build_cmd, &mut |l: &str| {
            if l.contains("ENOTEMPTY") {
                saw_race.set(true);
            }
            on_line(l);
        });
        match result {
            Ok(()) => break,
            Err(e) if saw_race.get() && attempt < 3 => {
                tee.warn(&format!(
                    "{name}: build hit a transient ENOTEMPTY file race (attempt {attempt}/3) — retrying: {}",
                    e.to_string().lines().next().unwrap_or_default()
                ));
            }
            Err(e) => return Err(fail(e)),
        }
    }

    let app_path = xcode::find_app(&derived, &app.configuration, &scheme).map_err(fail)?;
    let built = build::read_app_info(&app_path).map_err(fail)?;
    let profile = provision::parse_file(&app_path.join("embedded.mobileprovision"))
        .context("the build has no embedded provisioning profile — was it signed?")
        .map_err(fail)?;
    if !profile.devices.is_empty() && !profile.devices.iter().any(|d| d == &device.udid) {
        return Err(fail(anyhow::anyhow!(
            "the profile doesn't include {} — device registration failed",
            device.name
        )));
    }
    let fp_after = fingerprint::fingerprint(app).ok().or(fp_now);

    {
        let st = state.apps.entry(name.to_string()).or_default();
        st.fingerprint = fp_after.clone();
        st.built_at = Some(Utc::now());
        st.app_path = Some(app_path.clone());
        st.bundle_id = Some(built.bundle_id.clone());
        st.version = Some(format!("{} ({})", built.version, built.build));
    }
    let version = format!("{} ({})", built.version, built.build);
    tee.phase(
        name,
        &format!(
            "signed {} {version}, profile valid until {}",
            built.bundle_id,
            profile.expires.with_timezone(&chrono::Local).format("%a %b %-d %H:%M")
        ),
    );

    let drop: Vec<PathBuf> = cfg.ipa_drop_dir().into_iter().collect();
    match artifacts::export_ipa(&app_path, name, &paths.artifacts_dir(), &drop) {
        Ok(ipa) => {
            tee.phase(name, &format!("exported {}", ipa.display()));
            state.apps.entry(name.to_string()).or_default().ipa_path = Some(ipa);
        }
        Err(e) => tee.warn(&format!("{name}: IPA export failed: {e:#}")),
    }

    if opts.no_install {
        return Ok((
            action,
            Some(version),
            None,
            format!(
                "{} — not installed (--no-install)",
                if action == Action::Resign { "re-signed" } else { "built" }
            ),
        ));
    }

    tee.phase(name, &format!("installing on {} via {}", device.name, device.transport_label()));
    devicectl::install(&device.udid, &app_path).map_err(fail)?;

    let st = state.apps.entry(name.to_string()).or_default();
    st.installs.insert(
        device.udid.clone(),
        Install {
            device_name: device.name.clone(),
            installed_at: Utc::now(),
            expires_at: profile.expires,
            team_id: profile.team_id.clone(),
            fingerprint: fp_after.unwrap_or_default(),
            version: Some(version.clone()),
        },
    );

    if opts.launch.unwrap_or(cfg.global.launch_after_install)
        && let Err(e) = devicectl::launch(&device.udid, &built.bundle_id)
    {
        tee.warn(&format!(
            "{name}: installed but not launched ({e:#}). On a first install from this team, trust it on the phone: \
                 Settings → General → VPN & Device Management"
        ));
    }

    Ok((
        action,
        Some(version),
        Some(profile.expires),
        format!(
            "{} — expires {}",
            action.label(),
            profile.expires.with_timezone(&chrono::Local).format("%a %b %-d %H:%M")
        ),
    ))
}

fn notify_summary(report: &RunReport) {
    let changed = report.outcomes.iter().any(|o| o.action.changes_device() || !o.ok);
    if !changed {
        return;
    }
    let failed = report.outcomes.iter().filter(|o| !o.ok).count();
    let title = if failed == 0 {
        "iOS apps refreshed".to_string()
    } else {
        format!("iOS refresh: {failed} failed")
    };
    let body = report
        .outcomes
        .iter()
        .map(|o| {
            if o.ok {
                format!(
                    "✓ {} ({})",
                    o.app,
                    o.expires_at.map(crate::util::countdown).unwrap_or_else(|| o.action.label().into())
                )
            } else {
                format!("✗ {}", o.app)
            }
        })
        .collect::<Vec<_>>()
        .join("  ");
    notify::send(&title, &body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const UDID: &str = "U";

    fn now() -> DateTime<Utc> {
        "2026-11-09T12:00:00Z".parse().unwrap()
    }

    fn state(fp_built: &str, fp_installed: &str, expires_in_days: i64, app_dir: &Path) -> AppState {
        AppState {
            fingerprint: Some(fp_built.into()),
            app_path: Some(app_dir.to_path_buf()),
            installs: BTreeMap::from([(
                UDID.to_string(),
                Install {
                    device_name: "phone".into(),
                    installed_at: now(),
                    expires_at: now() + Duration::days(expires_in_days),
                    team_id: "T".into(),
                    fingerprint: fp_installed.into(),
                    version: None,
                },
            )]),
            ..Default::default()
        }
    }

    fn d(st: Option<&AppState>, fp: &str, force: bool, only_expiring: bool) -> Action {
        decide(st, UDID, Some(fp), true, Duration::days(2), force, only_expiring, now())
    }

    #[test]
    fn decisions() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();

        assert_eq!(d(None, "a", false, false), Action::Rebuild, "never built");
        assert_eq!(
            d(None, "a", false, true),
            Action::Rebuild,
            "scheduled run installs a never-installed app"
        );

        let fresh = state("a", "a", 6, dir);
        assert_eq!(d(Some(&fresh), "a", false, false), Action::UpToDate);
        assert_eq!(d(Some(&fresh), "a", true, false), Action::Rebuild, "force");
        assert_eq!(d(Some(&fresh), "b", false, false), Action::Rebuild, "source changed");
        assert_eq!(
            d(Some(&fresh), "b", false, true),
            Action::NotExpiring,
            "scheduled run ignores edits"
        );

        let expiring = state("a", "a", 1, dir);
        assert_eq!(d(Some(&expiring), "a", false, false), Action::Resign);
        assert_eq!(d(Some(&expiring), "a", false, true), Action::Resign);
        assert_eq!(
            d(Some(&expiring), "b", false, true),
            Action::Rebuild,
            "expiring + changed → rebuild"
        );

        let built_not_installed = AppState {
            installs: BTreeMap::new(),
            ..state("a", "a", 6, dir)
        };
        assert_eq!(
            d(Some(&built_not_installed), "a", false, false),
            Action::Resign,
            "install the cached build"
        );

        let missing_app = AppState {
            app_path: Some(dir.join("gone.app")),
            ..expiring.clone()
        };
        assert_eq!(d(Some(&missing_app), "a", false, false), Action::Rebuild, "cached .app was deleted");

        assert_eq!(
            decide(Some(&expiring), UDID, Some("a"), false, Duration::days(2), false, false, now()),
            Action::Rebuild,
            "workspace gone (e.g. ios/ deleted) → needs prepare"
        );
    }
}

#[cfg(test)]
mod background_tests {
    use super::*;
    use crate::config::{AppKind, Global};
    use std::collections::BTreeMap;

    fn now() -> DateTime<Utc> {
        "2026-11-27T12:00:00Z".parse().unwrap()
    }

    fn app(name: &str, enabled: bool) -> AppEntry {
        AppEntry {
            name: name.into(),
            path: "/x".into(),
            kind: AppKind::Native,
            enabled,
            bundle_id: None,
            workspace: None,
            scheme: None,
            configuration: "Release".into(),
            env_script: None,
            build_wrapper: None,
            prepare: vec![],
            env: BTreeMap::new(),
        }
    }

    fn installed(hours_left: i64) -> AppState {
        AppState {
            installs: BTreeMap::from([(
                "U".to_string(),
                Install {
                    device_name: "phone".into(),
                    installed_at: now(),
                    expires_at: now() + Duration::hours(hours_left),
                    team_id: "T".into(),
                    fingerprint: "f".into(),
                    version: None,
                },
            )]),
            ..Default::default()
        }
    }

    #[test]
    fn only_installed_enabled_apps_inside_the_window_are_due() {
        let cfg = Config {
            global: Global {
                refresh_before_days: 1,
                ..Global::default()
            },
            apps: vec![
                app("soon", true),
                app("later", true),
                app("expired", true),
                app("off", false),
                app("never", true),
            ],
            ..Default::default()
        };
        let state = State {
            apps: BTreeMap::from([
                ("soon".into(), installed(20)),
                ("later".into(), installed(30)),
                ("expired".into(), installed(-72)),
                ("off".into(), installed(1)),
            ]),
            ..Default::default()
        };
        assert_eq!(due_apps(&cfg, &state, now()), vec!["soon", "expired"]);
    }

    #[test]
    fn warnings_are_urgent_and_throttled() {
        let n = now();
        assert!(!should_warn(n + Duration::hours(20), None, n), "not urgent yet");
        assert!(should_warn(n + Duration::hours(10), None, n));
        assert!(should_warn(n - Duration::hours(5), None, n), "already expired");
        assert!(
            !should_warn(n + Duration::hours(10), Some(n - Duration::hours(2)), n),
            "warned recently"
        );
        assert!(should_warn(n + Duration::hours(10), Some(n - Duration::hours(7)), n));
    }

    // ---- background mode / lock, against a temp config folder ------------

    fn temp_home() -> (tempfile::TempDir, Paths) {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::at(t.path().join("home"));
        paths.ensure().unwrap();
        (t, paths)
    }

    fn quiet(background: bool) -> RefreshOptions {
        RefreshOptions {
            background,
            notify: Some(false),
            ..Default::default()
        }
    }

    fn due_state(name: &str) -> State {
        let mut st = installed(1);
        st.installs.get_mut("U").unwrap().expires_at = Utc::now() + Duration::hours(1);
        st.installs.get_mut("U").unwrap().installed_at = Utc::now();
        State {
            apps: BTreeMap::from([(name.to_string(), st)]),
            ..Default::default()
        }
    }

    #[test]
    fn nothing_registered_is_an_error_and_releases_the_lock() {
        let (_t, paths) = temp_home();
        let err = refresh(&Config::default(), &paths, &quiet(false), &Silent).unwrap_err();
        assert!(err.to_string().contains("no apps registered"));
        assert!(RunLock::acquire(&paths.lock_file()).is_ok(), "lock released");
    }

    #[test]
    fn a_held_lock_blocks_a_manual_refresh() {
        let (_t, paths) = temp_home();
        let cfg = Config {
            apps: vec![app("a", true)],
            ..Default::default()
        };
        let _held = RunLock::acquire(&paths.lock_file()).unwrap();
        let err = refresh(&cfg, &paths, &quiet(false), &Silent).unwrap_err();
        assert!(err.to_string().contains("another refresh is already running"), "{err}");
    }

    #[test]
    fn background_with_nothing_due_records_and_writes_no_log() {
        let (_t, paths) = temp_home();
        let cfg = Config {
            apps: vec![app("a", true)],
            ..Default::default()
        };
        let r = refresh(&cfg, &paths, &quiet(true), &Silent).unwrap();
        assert!(r.outcomes.is_empty());
        let c = crate::state::BackgroundCheck::load(&paths).unwrap();
        assert!(c.ok && c.summary == "nothing due" && c.due.is_empty());
        assert_eq!(std::fs::read_dir(paths.logs_dir()).unwrap().count(), 0);
        assert!(RunLock::acquire(&paths.lock_file()).is_ok(), "never held");
    }

    #[test]
    fn background_skips_while_another_refresh_runs() {
        let (_t, paths) = temp_home();
        let cfg = Config {
            apps: vec![app("a", true)],
            ..Default::default()
        };
        due_state("a").save(&paths).unwrap();
        let _held = RunLock::acquire(&paths.lock_file()).unwrap();
        let r = refresh(&cfg, &paths, &quiet(true), &Silent).unwrap();
        assert!(r.outcomes.is_empty());
        let c = crate::state::BackgroundCheck::load(&paths).unwrap();
        assert!(c.ok && c.summary.starts_with("skipped"), "{}", c.summary);
        assert_eq!(c.due, vec!["a"]);
    }

    #[test]
    fn background_records_a_failure_that_stops_every_app() {
        // A due .ipa app with no Apple ID fails before any keychain/network use.
        let (t, paths) = temp_home();
        let ipa = t.path().join("a.ipa");
        std::fs::write(&ipa, "zip").unwrap();
        let mut a = app("a", true);
        a.kind = AppKind::Ipa;
        a.path = ipa;
        let cfg = Config {
            apps: vec![a],
            ..Default::default()
        };
        due_state("a").save(&paths).unwrap();
        let err = refresh(&cfg, &paths, &quiet(true), &Silent).unwrap_err();
        assert!(err.to_string().contains("no Apple ID"), "{err}");
        let c = crate::state::BackgroundCheck::load(&paths).unwrap();
        assert!(!c.ok && c.summary.contains("no Apple ID"), "{}", c.summary);
        // Regression (CR-27): the app's card / status shows why.
        let st = State::load(&paths).unwrap();
        let last = st.apps["a"].last_run.as_ref().unwrap();
        assert!(!last.ok && last.message.contains("no Apple ID"));
        assert!(RunLock::acquire(&paths.lock_file()).is_ok(), "lock released after the run");
    }

    #[test]
    fn due_follows_the_current_device_not_a_stale_one() {
        // Regression (CR-04): an old phone's expired record kept the app due.
        let cfg = Config {
            apps: vec![app("a", true)],
            ..Default::default()
        };
        let mut st = installed(5 * 24); // current device: 5 days left
        st.installs.get_mut("U").unwrap().installed_at = now();
        st.installs.insert(
            "OLD".into(),
            Install {
                device_name: "old phone".into(),
                installed_at: now() - Duration::days(60),
                expires_at: now() - Duration::days(53),
                ..Default::default()
            },
        );
        let state = State {
            apps: BTreeMap::from([("a".into(), st)]),
            ..Default::default()
        };
        assert!(due_apps(&cfg, &state, now()).is_empty());
    }

    #[test]
    fn decide_edges() {
        let t = tempfile::tempdir().unwrap();
        let st = |hours: i64| {
            let mut s = installed(hours);
            s.fingerprint = Some("f".into());
            s.app_path = Some(t.path().to_path_buf());
            s
        };
        let d = |s: Option<&AppState>, fp: Option<&str>, ready: bool, only: bool| {
            decide(s, "U", fp, ready, Duration::days(2), false, only, now())
        };
        assert_eq!(
            d(Some(&st(48)), Some("f"), true, false),
            Action::Resign,
            "exactly at the window edge counts as due"
        );
        assert_eq!(
            d(Some(&st(49)), Some("f"), true, false),
            Action::UpToDate,
            "just outside the window"
        );
        assert_eq!(d(Some(&st(120)), None, true, false), Action::Rebuild, "unknown fingerprint");
        assert_eq!(d(Some(&st(24)), Some("f"), false, false), Action::Rebuild, "workspace missing");
        assert_eq!(d(None, Some("f"), true, true), Action::Rebuild, "never installed");
        assert!(Action::Resign.changes_device() && Action::Rebuild.changes_device());
        assert!(!Action::UpToDate.changes_device() && !Action::NotExpiring.changes_device());
        assert!(RunReport::empty().all_ok());
    }

    #[test]
    fn warning_throttle_edges() {
        let n = now();
        assert!(should_warn(n + Duration::hours(12), None, n), "exactly 12 h left");
        assert!(
            should_warn(n + Duration::hours(1), Some(n - Duration::hours(6)), n),
            "exactly 6 h since the last warning"
        );
        assert!(!should_warn(n + Duration::hours(1), Some(n - Duration::minutes(359)), n));
    }
}
