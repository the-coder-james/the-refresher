//! iOS App Refresher — native desktop app (macOS + Windows) on top of
//! `refresher_core`. Pure Rust (egui/eframe), no web view.
//!
//! Tabs: registered apps, apps installed on the phone, health checks,
//! settings. Anything slow (device queries, git fingerprints, builds) runs on
//! a worker thread and reports back over a channel, so the window never
//! blocks.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
mod macos;
mod tray;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use chrono::Utc;
use eframe::egui::{self, Color32, RichText};
use refresher_core::config::{AppEntry, Config, Global};
use refresher_core::doctor::{Check, Level};
use refresher_core::phone::PhoneListing;
use refresher_core::util::expiry_phrase;
use refresher_core::{AppOutcome, Paths, RefreshOptions, Reporter, State, detect, schedule};

const SEVEN_DAYS: f32 = 7.0 * 86_400.0;

fn main() -> eframe::Result {
    #[cfg(target_os = "macos")]
    {
        if std::env::var_os("IOS_REFRESHER_SELFTEST_NOGUARD").is_none() {
            macos::install_touchbar_guard();
        }
        if std::env::var_os("IOS_REFRESHER_SELFTEST_TOUCHBAR").is_some() {
            println!("{}", macos::touchbar_selftest());
            return Ok(());
        }
    }
    let hidden = std::env::args().any(|a| a == refresher_core::autostart::HIDDEN_ARG);
    let paths = match Paths::resolve().and_then(|p| p.ensure().map(|_| p)) {
        Ok(p) => p,
        Err(e) => {
            // No console in a GUI app: tell the user instead of panicking.
            rfd::MessageDialog::new()
                .set_title("iOS App Refresher")
                .set_description(format!("Can't open the settings folder:\n{e:#}"))
                .set_level(rfd::MessageLevel::Error)
                .show();
            return Ok(());
        }
    };
    // One copy at a time: a second launch asks the running one to show its
    // window, then exits. The OS lock is released when a copy exits or
    // crashes, so a leftover file never blocks.
    let lock_path = paths.root.join("app.lock");
    let instance = match refresher_core::lock::RunLock::acquire(&lock_path) {
        Ok(lock) => lock,
        Err(_) => {
            let _ = std::fs::write(show_request_file(&paths), b"show");
            return Ok(());
        }
    };
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../icons/icon.png")).expect("bundled icon");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_visible(!hidden)
            .with_title("iOS App Refresher")
            .with_inner_size([980.0, 740.0])
            .with_min_inner_size([640.0, 480.0])
            .with_icon(std::sync::Arc::new(icon)),
        // Started hidden (at login): menu bar only, no Dock icon. Set before
        // launch — winit applies its own policy when the app finishes launching.
        #[cfg(target_os = "macos")]
        event_loop_builder: hidden.then(|| -> eframe::EventLoopBuilderHook {
            Box::new(|b| {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                b.with_activation_policy(ActivationPolicy::Accessory);
            })
        }),
        ..Default::default()
    };
    eframe::run_native(
        "iOS App Refresher",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, paths, hidden, instance)))),
    )
}

fn show_request_file(paths: &Paths) -> PathBuf {
    paths.root.join("show.request")
}

// ------------------------------------------------------------- messages ----

/// Results coming back from worker threads.
enum Msg {
    Overview(Result<Box<Overview>, String>),
    Device(String),
    Phone(Result<PhoneListing, String>),
    Doctor(Vec<Check>),
    Run(RunEvent),
    Toast(String),
    /// A folder was detected for "Add app" / "Manage…".
    Detected(Result<AppEntry, String>, Option<String>),
    /// A menu bar / tray click, or a request to show the window.
    Tray(tray::TrayCmd),
}

enum RunEvent {
    Phase(String, String),
    Line(String),
    Warn(String),
    Finished(AppOutcome),
    Done(bool, Option<PathBuf>),
    Error(String),
}

/// Everything the Apps tab shows, loaded off the UI thread (fingerprints run git).
struct Overview {
    cfg: Config,
    state: State,
    /// App name → source changed since its install (None: never installed).
    changed: HashMap<String, Option<bool>>,
    schedule: Option<String>,
    /// The background job (None: not installed) and its last check.
    job: Option<schedule::JobInfo>,
    last_check: Option<refresher_core::state::BackgroundCheck>,
    /// While a background run is in progress: what it's doing.
    bg_progress: Option<BgProgress>,
    logs_dir: PathBuf,
    /// PID holding the refresh lock: some refresh (app, CLI or background) is
    /// building or installing right now. Only one runs at a time.
    lock_holder: Option<u32>,
}

/// Progress of the running background job, read from its run log.
struct BgProgress {
    /// Last step headline, e.g. "[my-app] xcodebuild MyApp (Release)".
    step: String,
    started: std::time::SystemTime,
    last_output: std::time::SystemTime,
}

/// The newest run log's last step, when a background run is in progress.
fn bg_progress(paths: &Paths) -> Option<BgProgress> {
    let newest = std::fs::read_dir(paths.logs_dir())
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .filter(|p| !p.file_name().unwrap_or_default().to_string_lossy().starts_with("scheduled"))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())?;
    let md = std::fs::metadata(&newest).ok()?;
    let text = std::fs::read_to_string(&newest).ok()?;
    let step = text
        .lines()
        .rev()
        .find(|l| l.contains("] ▸ ") && !l.contains("[-]"))
        .map(|l| {
            // "[hh:mm:ss] [app] ▸ msg" → "app — msg"
            let l = l.split_once("] ").map(|(_, r)| r).unwrap_or(l);
            l.replacen("] ▸ ", " — ", 1).trim_start_matches('[').to_string()
        })
        .unwrap_or_else(|| "starting".into());
    Some(BgProgress {
        step,
        started: md.created().or_else(|_| md.modified()).ok()?,
        last_output: md.modified().ok()?,
    })
}

fn load_overview(paths: &Paths) -> Result<Overview, String> {
    let cfg = Config::load(paths).map_err(|e| format!("{e:#}"))?;
    let state = State::load(paths).map_err(|e| format!("{e:#}"))?;
    let changed = cfg
        .apps
        .iter()
        .map(|a| {
            let installed = state.current_install(&a.name).map(|(_, i)| i.fingerprint.clone());
            let now = refresher_core::fingerprint::fingerprint(a).ok();
            (a.name.clone(), installed.map(|fp| Some(fp) != now))
        })
        .collect();
    let home = refresher_core::paths::home_dir().ok();
    let schedule = home.as_deref().and_then(schedule::status);
    let job = home.as_deref().and_then(schedule::job_info);
    let last_check = refresher_core::state::BackgroundCheck::load(paths);
    let lock_holder = refresher_core::lock::holder(&paths.lock_file());
    // Progress for any refresh this window didn't start (background or CLI).
    let bg_progress = lock_holder.and_then(|_| bg_progress(paths));
    Ok(Overview {
        cfg,
        state,
        changed,
        schedule,
        job,
        last_check,
        bg_progress,
        lock_holder,
        logs_dir: paths.logs_dir(),
    })
}

/// Forwards pipeline progress to the window.
struct ChannelReporter {
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl ChannelReporter {
    fn send(&self, e: RunEvent) {
        let _ = self.tx.send(Msg::Run(e));
        self.ctx.request_repaint();
    }
}

impl Reporter for ChannelReporter {
    fn phase(&self, app: &str, msg: &str) {
        self.send(RunEvent::Phase(app.into(), msg.into()));
    }
    fn line(&self, app: &str, line: &str) {
        let _ = app;
        self.send(RunEvent::Line(line.into()));
    }
    fn warn(&self, msg: &str) {
        self.send(RunEvent::Warn(msg.into()));
    }
    fn finished(&self, outcome: &AppOutcome) {
        self.send(RunEvent::Finished(outcome.clone()));
    }
}

// ------------------------------------------------------------------ app ----

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Apps,
    Phone,
    Health,
    Settings,
}

#[derive(Clone, Copy)]
enum LogKind {
    Phase,
    Line,
    Warn,
    Ok,
    Bad,
}

struct AddDialog {
    entry: AppEntry,
    name: String,
    note: Option<String>,
}

/// Things a button asked for; applied after drawing (immediate mode).
enum Action {
    Refresh(Vec<String>, bool),
    Add,
    Manage(String),
    Toggle(String, bool),
    AskRemove(String),
    Remove(String),
    Reveal(PathBuf),
    ReloadPhone,
    RunDoctor,
    SaveSettings,
    InstallSchedule,
    /// Turn the background refresh on with the recommended 30-minute check.
    EnableBackground,
    RunCheckNow,
    RemoveSchedule,
}

struct App {
    paths: Paths,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    tab: Tab,

    overview: Option<Result<Overview, String>>,
    device_line: String,
    last_device_poll: Instant,
    last_overview_poll: Instant,
    phone: Option<Result<PhoneListing, String>>,
    phone_loading: bool,
    checks: Option<Vec<Check>>,
    checks_loading: bool,

    running: bool,
    run_status: String,
    progress: HashMap<String, String>,
    /// App the window's own refresh is working on right now.
    current_app: Option<String>,
    log: Vec<(LogKind, String)>,
    show_build_output: bool,
    last_log: Option<PathBuf>,

    add_dialog: Option<AddDialog>,
    confirm_remove: Option<String>,
    settings: Option<Global>,
    /// The config as it was when the form was filled in (three-way merge).
    settings_base: Option<Global>,
    schedule_time: String,
    /// true: check every `schedule_minutes`; false: daily at `schedule_time`.
    schedule_interval: bool,
    schedule_minutes: u32,
    toast: Option<(String, Instant)>,
    /// Developer hook: `IOS_REFRESHER_SCREENSHOT=out.png` saves a PNG of the
    /// window once it has settled, then quits (optionally
    /// `IOS_REFRESHER_SCREENSHOT_TAB=apps|phone|health|settings`).
    screenshot: Option<(PathBuf, Instant, bool)>,

    /// Menu bar / tray icon (None if the OS refused to create one).
    tray: Option<tray::Tray>,
    /// The window is shown; shared with the watcher thread.
    visible: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Quit was chosen: let the close through instead of hiding.
    quitting: bool,
    login_enabled: bool,
    _instance: refresher_core::lock::RunLock,
}

impl App {
    fn new(cc: &eframe::CreationContext, paths: Paths, hidden: bool, instance: refresher_core::lock::RunLock) -> Self {
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        cc.egui_ctx.set_style(style);

        let (tx, rx) = channel();
        let mut app = Self {
            paths,
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            tab: Tab::Apps,
            overview: None,
            device_line: "Looking for your iPhone…".into(),
            last_device_poll: Instant::now(),
            last_overview_poll: Instant::now(),
            phone: None,
            phone_loading: false,
            checks: None,
            checks_loading: false,
            running: false,
            run_status: "Idle".into(),
            progress: HashMap::new(),
            current_app: None,
            log: vec![],
            show_build_output: false,
            last_log: None,
            add_dialog: None,
            confirm_remove: None,
            settings: None,
            settings_base: None,
            schedule_time: "10:00".into(),
            schedule_interval: true,
            schedule_minutes: 30,
            toast: None,
            tray: None,
            visible: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(!hidden)),
            quitting: false,
            login_enabled: refresher_core::paths::home_dir().is_ok_and(|h| refresher_core::autostart::enabled(&h)),
            _instance: instance,
            screenshot: cfg!(debug_assertions)
                .then(|| std::env::var_os("IOS_REFRESHER_SCREENSHOT"))
                .flatten()
                .map(|p| (PathBuf::from(p), Instant::now(), false)),
        };
        let tab_hook = if cfg!(debug_assertions) {
            std::env::var("IOS_REFRESHER_SCREENSHOT_TAB").ok()
        } else {
            None
        };
        match tab_hook.as_deref() {
            Some("phone") => {
                app.tab = Tab::Phone;
                app.reload_phone();
            }
            Some("health") => {
                app.tab = Tab::Health;
                app.apply(Action::RunDoctor);
            }
            Some("settings") => app.tab = Tab::Settings,
            _ => {}
        }
        app.reload();
        app.poll_device();
        app.start_tray(hidden);
        app
    }

    /// Menu bar icon + the watcher that turns "show me" requests (a second
    /// launch, or on macOS re-activating the app from Finder) into Open.
    fn start_tray(&mut self, hidden: bool) {
        match tray::Tray::new() {
            Ok(t) => self.tray = Some(t),
            Err(e) => eprintln!("note: no menu bar icon: {e}"),
        }
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        tray::on_command(move |cmd| {
            let _ = tx.send(Msg::Tray(cmd));
            ctx.request_repaint();
        });
        #[cfg(target_os = "macos")]
        if hidden && self.tray.is_some() {
            macos::set_dock_visible(false);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = hidden;
        // Developer hook: IOS_REFRESHER_TRAY_SELFTEST=1 closes the window, then
        // sends Open and Quit through the same path as menu clicks.
        if cfg!(debug_assertions) && std::env::var_os("IOS_REFRESHER_TRAY_SELFTEST").is_some() {
            let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
            std::thread::spawn(move || {
                let step = |msg: &str| println!("[tray-selftest] {msg}");
                std::thread::sleep(Duration::from_secs(3));
                step("close window");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
                std::thread::sleep(Duration::from_secs(4));
                step("menu: Open");
                let _ = tx.send(Msg::Tray(tray::TrayCmd::Open));
                ctx.request_repaint();
                std::thread::sleep(Duration::from_secs(4));
                step("menu: Quit");
                let _ = tx.send(Msg::Tray(tray::TrayCmd::Quit));
                ctx.request_repaint();
            });
        }
        let (tx, ctx, visible) = (self.tx.clone(), self.ctx.clone(), self.visible.clone());
        let request = show_request_file(&self.paths);
        let _ = std::fs::remove_file(&request);
        std::thread::spawn(move || {
            // Only macOS re-activation needs to know whether the window is shown.
            #[cfg(not(target_os = "macos"))]
            drop(visible);
            #[cfg(target_os = "macos")]
            let mut was_active = macos::is_active();
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let show = std::fs::remove_file(&request).is_ok();
                // macOS turns "open the app again" into activating this copy.
                #[cfg(target_os = "macos")]
                let show = {
                    let active = macos::is_active();
                    let reopened = active && !was_active && !visible.load(std::sync::atomic::Ordering::Relaxed);
                    was_active = active;
                    show || reopened
                };
                if show {
                    let _ = tx.send(Msg::Tray(tray::TrayCmd::Open));
                    ctx.request_repaint();
                }
            }
        });
    }

    fn show_window(&mut self) {
        self.visible.store(true, std::sync::atomic::Ordering::Relaxed);
        #[cfg(target_os = "macos")]
        macos::set_dock_visible(true);
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.ctx.request_repaint();
    }

    fn hide_window(&mut self) {
        self.visible.store(false, std::sync::atomic::Ordering::Relaxed);
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        #[cfg(target_os = "macos")]
        macos::set_dock_visible(false);
    }

    fn toggle_login(&mut self) {
        let Ok(home) = refresher_core::paths::home_dir() else { return };
        let result = if self.login_enabled {
            refresher_core::autostart::disable(&home).map(|_| "Won't start at login".to_string())
        } else {
            std::env::current_exe()
                .map_err(anyhow::Error::from)
                .and_then(|exe| refresher_core::autostart::enable(&home, &exe))
                .map(|_| "Starts at login in the menu bar".to_string())
        };
        match result {
            Ok(msg) => {
                self.login_enabled = refresher_core::autostart::enabled(&home);
                // Starting at login is only useful with the background check on.
                let job_missing = self
                    .overview
                    .as_ref()
                    .and_then(|o| o.as_ref().ok())
                    .is_some_and(|o| o.job.is_none());
                if self.login_enabled && job_missing {
                    self.apply(Action::EnableBackground);
                }
                self.toast(msg);
            }
            Err(e) => self.toast(format!("{e:#}")),
        }
    }

    fn handle_tray(&mut self, cmd: tray::TrayCmd) {
        use tray::TrayCmd;
        match cmd {
            TrayCmd::Open => self.show_window(),
            TrayCmd::RefreshAll => self.apply(Action::Refresh(vec![], false)),
            TrayCmd::Refresh(n) => self.apply(Action::Refresh(vec![n], false)),
            TrayCmd::Rebuild(n) => self.apply(Action::Refresh(vec![n], true)),
            TrayCmd::RunCheck => self.apply(Action::RunCheckNow),
            TrayCmd::ToggleLogin => self.toggle_login(),
            TrayCmd::Quit => {
                self.quitting = true;
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// The app being refreshed right now, by this window or by another
    /// process (background job / terminal), if any.
    fn refreshing_app(&self) -> Option<String> {
        if self.running {
            return self.current_app.clone();
        }
        let o = self.overview.as_ref()?.as_ref().ok()?;
        o.lock_holder?;
        // bg_progress.step is "app — step".
        o.bg_progress
            .as_ref()
            .and_then(|p| p.step.split_once(" — ").map(|(a, _)| a.trim().to_string()))
    }

    /// What the menu bar icon shows, from the same data as the window.
    fn tray_view(&self) -> tray::TrayView {
        let mut v = tray::TrayView {
            device: self.device_line.clone(),
            login: self.login_enabled,
            ..Default::default()
        };
        let Some(Ok(o)) = &self.overview else {
            v.background = "Loading…".into();
            return v;
        };
        let now = Utc::now();
        let window = chrono::Duration::days(o.cfg.global.refresh_before_days.into());
        let refreshing = self.refreshing_app();
        let mut worst: Option<(i64, String)> = None; // (seconds left, short text) of apps needing attention
        for a in &o.cfg.apps {
            let st = o.state.apps.get(&a.name);
            let failed = st.and_then(|s| s.last_run.as_ref()).is_some_and(|r| !r.ok);
            let (status, mark) = match o.state.current_install(&a.name) {
                None => ("not installed yet".to_string(), "·"),
                Some((_, i)) => {
                    let left = i.expires_at - now;
                    let c = refresher_core::util::countdown(i.expires_at);
                    if left <= chrono::Duration::zero() {
                        worst = Some((i64::MIN, "expired".into()));
                        (c, "✗")
                    } else if left <= window {
                        if worst.as_ref().is_none_or(|(s, _)| left.num_seconds() < *s) {
                            worst = Some((left.num_seconds(), c.split(' ').next().unwrap_or_default().to_string()));
                        }
                        (format!("expires in {c}"), "⚠")
                    } else {
                        (format!("{c} left"), "✓")
                    }
                }
            };
            v.apps.push(tray::AppLine {
                name: a.name.clone(),
                status: if refreshing.as_deref() == Some(a.name.as_str()) {
                    "refreshing…".to_string()
                } else if failed {
                    format!("{status} · last refresh failed")
                } else {
                    status
                },
                mark: if refreshing.as_deref() == Some(a.name.as_str()) {
                    "↻"
                } else if failed {
                    "✗"
                } else {
                    mark
                },
                enabled: a.enabled,
                can_rebuild: a.kind.from_source(),
            });
        }
        v.busy = if self.running {
            Some(
                match (&self.current_app, self.current_app.as_ref().and_then(|a| self.progress.get(a))) {
                    (Some(app), Some(step)) => format!("{app}: {}", step.chars().take(56).collect::<String>()),
                    _ => self.run_status.clone(),
                },
            )
        } else if o.lock_holder.is_some() || o.job.as_ref().is_some_and(|j| j.running) {
            Some(match &o.bg_progress {
                Some(p) => format!("Background: {}", p.step.chars().take(56).collect::<String>()),
                None => "A refresh is running…".into(),
            })
        } else {
            None
        };
        v.background_on = o.job.is_some();
        v.background = match (&o.job, &o.last_check) {
            (None, _) => "Background refresh: off".into(),
            (Some(j), Some(c)) => format!(
                "Background: {} · last check {} {}",
                j.trigger.map(|t| t.to_string()).unwrap_or_else(|| "on".into()),
                local(c.at),
                if c.ok { "✓" } else { "⚠" }
            ),
            (Some(j), None) => format!("Background: {}", j.trigger.map(|t| t.to_string()).unwrap_or_else(|| "on".into())),
        };
        v.title = if v.busy.is_some() {
            String::new() // the icon spins instead
        } else {
            match worst {
                Some((s, _)) if s == i64::MIN => "✗ expired".into(),
                Some((_, short)) => format!("⚠ {short}"),
                None => String::new(),
            }
        };
        v.tooltip = std::iter::once("iOS App Refresher".to_string())
            .chain(v.apps.iter().map(|a| format!("{}: {}", a.name, a.status)))
            .collect::<Vec<_>>()
            .join("\n");
        v
    }

    /// Run `f` on a worker thread and deliver its message.
    fn spawn(&self, f: impl FnOnce() -> Msg + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(f());
            ctx.request_repaint();
        });
    }

    fn reload(&self) {
        let paths = self.paths.clone();
        self.spawn(move || Msg::Overview(load_overview(&paths).map(Box::new)));
    }

    fn poll_device(&mut self) {
        self.last_device_poll = Instant::now();
        let paths = self.paths.clone();
        self.spawn(move || Msg::Device(device_line(&paths)));
    }

    fn reload_phone(&mut self) {
        self.phone_loading = true;
        let paths = self.paths.clone();
        self.spawn(move || {
            let r = Config::load(&paths)
                .and_then(|cfg| State::load(&paths).map(|st| (cfg, st)))
                .and_then(|(cfg, st)| refresher_core::phone::list(&cfg, &st));
            Msg::Phone(r.map_err(|e| format!("{e:#}")))
        });
    }

    /// A background check is executing right now (it holds the run lock).
    /// Some other refresh (background job or terminal) holds the lock. Apps
    /// are built one at a time, so our refresh buttons wait for it.
    fn bg_running(&self) -> bool {
        !self.running
            && self
                .overview
                .as_ref()
                .and_then(|o| o.as_ref().ok())
                .is_some_and(|o| o.lock_holder.is_some() || o.job.as_ref().is_some_and(|j| j.running))
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn cfg(&self) -> Option<&Config> {
        self.overview.as_ref()?.as_ref().ok().map(|o| &o.cfg)
    }

    /// Load, change and save the config; then refresh the view.
    fn edit_config(&mut self, f: impl FnOnce(&mut Config) -> Result<(), String>) {
        let result = Config::load(&self.paths).map_err(|e| format!("{e:#}")).and_then(|mut cfg| {
            f(&mut cfg)?;
            cfg.save(&self.paths).map_err(|e| format!("{e:#}"))
        });
        if let Err(e) = result {
            self.toast(e);
        }
        self.reload();
        if self.phone.is_some() {
            self.reload_phone();
        }
    }

    /// Apps are refreshed one at a time: nothing starts while this window,
    /// the background job or a terminal is refreshing.
    fn can_start_refresh(&self) -> bool {
        !self.running && !self.bg_running()
    }

    fn start_refresh(&mut self, apps: Vec<String>, force: bool) {
        if !self.can_start_refresh() {
            self.toast("A refresh is already running — apps are refreshed one at a time");
            return;
        }
        self.running = true;
        self.progress.clear();
        self.log.clear();
        self.last_log = None;
        self.run_status = if apps.is_empty() {
            "Refreshing all apps…".into()
        } else {
            format!("Refreshing {}…", apps.join(", "))
        };
        let paths = self.paths.clone();
        let rep = ChannelReporter {
            tx: self.tx.clone(),
            ctx: self.ctx.clone(),
        };
        std::thread::spawn(move || {
            let opts = RefreshOptions {
                apps,
                force,
                ..Default::default()
            };
            let result = Config::load(&paths).and_then(|cfg| refresher_core::refresh::refresh(&cfg, &paths, &opts, &rep));
            match result {
                Ok(r) => rep.send(RunEvent::Done(r.all_ok(), r.log_file)),
                Err(e) => rep.send(RunEvent::Error(format!("{e:#}"))),
            }
        });
    }

    /// Pick a folder (or .ipa) and detect how to build it. `bundle_hint` is
    /// set when coming from the phone list, to check it's the right project.
    fn pick_and_detect(&mut self, bundle_hint: Option<String>) {
        let mut dialog = rfd::FileDialog::new().set_title(match &bundle_hint {
            Some(b) => format!("Choose the source folder for {b}"),
            None => "Choose the app's source folder".into(),
        });
        if let Some(home) = refresher_core::paths::home_dir()
            .ok()
            .map(|h| h.join("Develop"))
            .filter(|d| d.is_dir())
        {
            dialog = dialog.set_directory(home);
        }
        let Some(dir) = dialog.pick_folder() else { return };
        self.spawn(move || Msg::Detected(detect::detect(&dir, None).map_err(|e| format!("{e:#}")), bundle_hint));
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Refresh(apps, force) => self.start_refresh(apps, force),
            Action::Add => self.pick_and_detect(None),
            Action::Manage(bundle) => self.pick_and_detect(Some(bundle)),
            Action::Toggle(name, enabled) => self.edit_config(|cfg| {
                let app = cfg.apps.iter_mut().find(|a| a.name == name).ok_or("no such app")?;
                app.enabled = enabled;
                Ok(())
            }),
            Action::AskRemove(name) => self.confirm_remove = Some(name),
            Action::Remove(name) => {
                self.edit_config(|cfg| {
                    cfg.apps.retain(|a| a.name != name);
                    Ok(())
                });
                self.toast("Removed. The app on your phone is untouched.");
            }
            Action::Reveal(path) => reveal(&path),
            Action::ReloadPhone => self.reload_phone(),
            Action::RunDoctor => {
                self.checks_loading = true;
                let paths = self.paths.clone();
                self.spawn(move || {
                    let cfg = Config::load(&paths).unwrap_or_default();
                    Msg::Doctor(refresher_core::doctor::run(&cfg, &paths))
                });
            }
            Action::SaveSettings => {
                if let (Some(edited), Some(base)) = (self.settings.clone(), self.settings_base.clone()) {
                    let mut saved = None;
                    self.edit_config(|cfg| {
                        merge_settings(&mut cfg.global, &base, &edited);
                        saved = Some(cfg.global.clone());
                        Ok(())
                    });
                    // The form now reflects what's on disk (including changes
                    // made elsewhere, e.g. `refresher login`).
                    if let Some(g) = saved {
                        self.settings = Some(g.clone());
                        self.settings_base = Some(g);
                    }
                    self.toast("Settings saved");
                }
            }
            Action::InstallSchedule => {
                let paths = self.paths.clone();
                let trigger = if self.schedule_interval {
                    Ok(schedule::Trigger::Every {
                        minutes: self.schedule_minutes,
                    })
                } else {
                    schedule::parse_time(&self.schedule_time)
                        .map(|(hour, minute)| schedule::Trigger::Daily { hour, minute })
                        .map_err(|e| format!("{e:#}"))
                };
                self.spawn(move || {
                    Msg::Toast(match trigger.and_then(|t| install_schedule(&paths, t)) {
                        Ok(what) => format!("Installed {what}"),
                        Err(e) => e,
                    })
                });
                self.reload();
            }
            Action::EnableBackground => {
                self.schedule_interval = true;
                self.schedule_minutes = 30;
                self.apply(Action::InstallSchedule);
            }
            Action::RunCheckNow => self.spawn(|| {
                Msg::Toast(match schedule::run_now() {
                    Ok(()) => "Background check started".into(),
                    Err(e) => format!("{e:#}"),
                })
            }),
            Action::RemoveSchedule => self.spawn(|| {
                Msg::Toast(match refresher_core::paths::home_dir().and_then(|h| schedule::uninstall(&h)) {
                    Ok(()) => "Background refresh removed".into(),
                    Err(e) => format!("{e:#}"),
                })
            }),
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Overview(o) => {
                    let o = o.map(|b| *b);
                    if let Ok(o) = &o
                        && self.settings.is_none()
                    {
                        self.settings = Some(o.cfg.global.clone());
                        self.settings_base = Some(o.cfg.global.clone());
                    }
                    self.overview = Some(o);
                }
                Msg::Device(line) => self.device_line = capitalize(&line),
                Msg::Phone(p) => {
                    self.phone_loading = false;
                    self.phone = Some(p);
                }
                Msg::Doctor(c) => {
                    self.checks_loading = false;
                    self.checks = Some(c);
                }
                Msg::Toast(t) => {
                    self.toast(t);
                    self.reload();
                }
                Msg::Detected(Err(e), _) => self.toast(e),
                Msg::Detected(Ok(entry), hint) => {
                    let mut note = None;
                    if let Some(cfg) = self.cfg()
                        && cfg.app_by_path(&entry.path).is_some()
                    {
                        self.toast(format!("{} is already registered", entry.path.display()));
                        continue;
                    }
                    if let Some(hint) = &hint {
                        match &entry.bundle_id {
                            Some(b) if b != hint => {
                                note = Some(format!("This project builds {b}, not {hint} — it would install as a separate app."))
                            }
                            None => note = Some(format!("Couldn't read this project's bundle ID; make sure it builds {hint}.")),
                            _ => {}
                        }
                    }
                    self.add_dialog = Some(AddDialog {
                        name: entry.name.clone(),
                        entry,
                        note,
                    });
                }
                Msg::Run(ev) => self.handle_run_event(ev),
                Msg::Tray(cmd) => self.handle_tray(cmd),
            }
        }
    }

    fn handle_run_event(&mut self, ev: RunEvent) {
        match ev {
            RunEvent::Phase(app, text) => {
                self.log.push((
                    LogKind::Phase,
                    if app == "-" {
                        format!("• {text}")
                    } else {
                        format!("▸ [{app}] {text}")
                    },
                ));
                if app != "-" {
                    self.current_app = Some(app.clone());
                    self.progress.insert(app, text);
                }
            }
            RunEvent::Line(text) => {
                if self.show_build_output {
                    self.log.push((LogKind::Line, format!("  {text}")));
                }
            }
            RunEvent::Warn(text) => self.log.push((LogKind::Warn, format!("warning: {text}"))),
            RunEvent::Finished(o) => {
                if o.ok {
                    self.log.push((LogKind::Ok, format!("✔ {} — {}", o.app, o.message)));
                    self.progress.insert(o.app.clone(), o.message.clone());
                } else {
                    self.log.push((LogKind::Bad, format!("✖ {} failed\n{}", o.app, o.message)));
                    self.progress.insert(o.app.clone(), "Failed — see the log below".into());
                }
                self.reload();
            }
            RunEvent::Done(ok, log) => {
                self.running = false;
                self.current_app = None;
                self.last_log = log;
                self.run_status = if ok {
                    "Done — all apps OK".into()
                } else {
                    "Done — some apps failed".into()
                };
                self.reload();
                if self.phone.is_some() {
                    self.reload_phone();
                }
            }
            RunEvent::Error(text) => {
                self.running = false;
                self.current_app = None;
                self.log.push((LogKind::Bad, format!("error: {text}")));
                self.run_status = "Refresh couldn't start".into();
                self.reload();
            }
        }
        const MAX_LOG: usize = 5000;
        if self.log.len() > MAX_LOG {
            self.log.drain(..self.log.len() - MAX_LOG);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_messages();
        // Closing the window keeps the app in the menu bar; Quit really quits.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window();
        }
        let view = self.tray_view();
        if let Some(t) = &mut self.tray
            && t.update(&view)
        {
            // Spinning: next frame in ~100 ms (only while something refreshes).
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.last_device_poll.elapsed() > Duration::from_secs(30) {
            self.poll_device();
        }
        // Background runs change state.json behind our back; poll faster
        // while one is in progress.
        let bg_running = self.bg_running();
        if self.last_overview_poll.elapsed() > Duration::from_secs(if bg_running { 5 } else { 30 }) {
            self.last_overview_poll = Instant::now();
            self.reload();
        }
        if bg_running {
            ctx.request_repaint_after(Duration::from_secs(5));
        }
        // Keep countdowns and the device line fresh.
        ctx.request_repaint_after(Duration::from_secs(30));

        let mut actions = vec![];
        self.header(ctx, &mut actions);
        self.log_panel(ctx, &mut actions);
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| match self.tab {
                Tab::Apps => self.apps_tab(ui, &mut actions),
                Tab::Phone => self.phone_tab(ui, &mut actions),
                Tab::Health => self.health_tab(ui, &mut actions),
                Tab::Settings => self.settings_tab(ui, &mut actions),
            });
        });
        self.dialogs(ctx, &mut actions);
        self.toast_overlay(ctx);

        for a in actions {
            self.apply(a);
        }
        self.screenshot_hook(ctx);
    }
}

impl App {
    fn screenshot_hook(&mut self, ctx: &egui::Context) {
        let Some((path, started, requested)) = &mut self.screenshot else {
            return;
        };
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = image {
            let [w, h] = img.size;
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            if let Err(e) = image::save_buffer(&*path, &bytes, w as u32, h as u32, image::ExtendedColorType::Rgba8) {
                eprintln!("screenshot failed: {e}");
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let busy = self.phone_loading || self.checks_loading || self.overview.is_none();
        if !*requested && started.elapsed() > Duration::from_secs(4) && (!busy || started.elapsed() > Duration::from_secs(40)) {
            *requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        ctx.request_repaint_after(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------- views ----

impl App {
    fn header(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("iOS App Refresher").size(18.0).strong());
                    ui.label(RichText::new(&self.device_line).weak());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let has_apps = self.cfg().is_some_and(|c| !c.apps.is_empty());
                    let can_refresh = !self.running && !self.bg_running() && has_apps;
                    // Bold only when clickable, so a disabled button looks disabled.
                    let label = if can_refresh {
                        RichText::new("Refresh all").strong()
                    } else {
                        RichText::new("Refresh all")
                    };
                    if ui
                        .add_enabled(can_refresh, egui::Button::new(label))
                        .on_disabled_hover_text("A refresh is running — apps are refreshed one at a time")
                        .clicked()
                    {
                        actions.push(Action::Refresh(vec![], false));
                    }
                    if ui.add_enabled(!self.running, egui::Button::new("Add app…")).clicked() {
                        actions.push(Action::Add);
                    }
                    if self.running {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                for (tab, label) in [
                    (Tab::Apps, "Apps"),
                    (Tab::Phone, "On iPhone"),
                    (Tab::Health, "Health"),
                    (Tab::Settings, "Settings"),
                ] {
                    if ui.selectable_label(self.tab == tab, label).clicked() {
                        self.tab = tab;
                        if tab == Tab::Phone && self.phone.is_none() && !self.phone_loading {
                            actions.push(Action::ReloadPhone);
                        }
                    }
                }
            });
            ui.add_space(4.0);
        });
    }

    fn apps_tab(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let refreshing = self.refreshing_app();
        let Some(overview) = &self.overview else {
            ui.spinner();
            return;
        };
        let o = match overview {
            Ok(o) => o,
            Err(e) => {
                ui.colored_label(Color32::RED, e);
                return;
            }
        };
        background_card(ui, o, actions);
        if o.cfg.apps.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label("No apps yet.");
                ui.label(
                    RichText::new("Add an app's source folder (Flutter, Expo or Xcode project), or pick one from the On iPhone tab.")
                        .weak(),
                );
                if ui.button("Add app…").clicked() {
                    actions.push(Action::Add);
                }
            });
            return;
        }
        let threshold = o.cfg.global.refresh_before_days as f32 * 86_400.0;
        for app in &o.cfg.apps {
            let st = o.state.apps.get(&app.name);
            let next = o.state.current_install(&app.name);
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    if refreshing.as_deref() == Some(app.name.as_str()) {
                        ui.spinner();
                    }
                    ui.label(RichText::new(&app.name).size(16.0).strong());
                    ui.label(RichText::new(app.kind.to_string()).weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (text, color) = match next {
                            _ if st.and_then(|s| s.last_run.as_ref()).is_some_and(|r| !r.ok) => {
                                ("Last run failed", Color32::from_rgb(220, 70, 70))
                            }
                            None => ("Not installed by refresher", Color32::GRAY),
                            Some((_, i)) => {
                                let left = (i.expires_at - Utc::now()).num_seconds() as f32;
                                if left <= 0.0 {
                                    ("Expired", Color32::from_rgb(220, 70, 70))
                                } else if left <= threshold {
                                    ("Expiring soon", Color32::from_rgb(210, 150, 30))
                                } else {
                                    ("Signed", Color32::from_rgb(60, 170, 90))
                                }
                            }
                        };
                        ui.label(RichText::new(text).color(color).strong());
                        if !app.enabled {
                            ui.label(RichText::new("disabled").weak());
                        }
                    });
                });
                let mut meta = vec![];
                if let Some(v) = st.and_then(|s| s.version.as_deref()) {
                    meta.push(v.to_string());
                }
                if let Some(b) = st.and_then(|s| s.bundle_id.as_deref()).or(app.bundle_id.as_deref()) {
                    meta.push(b.to_string());
                }
                if !meta.is_empty() {
                    ui.label(RichText::new(meta.join(" · ")).weak());
                }
                ui.label(RichText::new(app.path.display().to_string()).weak().small());
                if o.changed.get(&app.name).copied().flatten() == Some(true) {
                    ui.label(
                        RichText::new("Source changed since the last install")
                            .color(Color32::from_rgb(210, 150, 30))
                            .small(),
                    );
                }

                match next {
                    Some((_, i)) => {
                        let left = (i.expires_at - Utc::now()).num_seconds() as f32;
                        let color = if left <= 0.0 {
                            Color32::from_rgb(220, 70, 70)
                        } else if left <= threshold {
                            Color32::from_rgb(210, 150, 30)
                        } else {
                            Color32::from_rgb(60, 170, 90)
                        };
                        let label = format!(
                            "{} · {} · {}",
                            capitalize(&expiry_phrase(i.expires_at)),
                            i.expires_at.with_timezone(&chrono::Local).format("%a %b %-d %H:%M"),
                            i.device_name
                        );
                        ui.add(egui::ProgressBar::new((left / SEVEN_DAYS).clamp(0.0, 1.0)).fill(color).text(label));
                    }
                    None => {
                        ui.add(egui::ProgressBar::new(0.0).text("Not installed by refresher yet"));
                    }
                }
                if let Some(p) = self.progress.get(&app.name) {
                    ui.label(RichText::new(p).color(ui.visuals().hyperlink_color).small());
                }
                if let Some(r) = st.and_then(|s| s.last_run.as_ref()) {
                    ui.label(
                        RichText::new(format!(
                            "Last run {} — {}: {}",
                            r.at.with_timezone(&chrono::Local).format("%b %-d %H:%M"),
                            if r.ok { "ok" } else { "failed" },
                            r.message
                        ))
                        .weak()
                        .small(),
                    );
                }
                ui.horizontal(|ui| {
                    let enabled = !self.running && !self.bg_running() && app.enabled;
                    if ui.add_enabled(enabled, egui::Button::new("Refresh")).clicked() {
                        actions.push(Action::Refresh(vec![app.name.clone()], false));
                    }
                    if ui
                        .add_enabled(enabled && app.kind.from_source(), egui::Button::new("Rebuild"))
                        .on_hover_text("Full rebuild even if nothing changed")
                        .clicked()
                    {
                        actions.push(Action::Refresh(vec![app.name.clone()], true));
                    }
                    if ui
                        .add_enabled(!self.running, egui::Button::new(if app.enabled { "Disable" } else { "Enable" }))
                        .clicked()
                    {
                        actions.push(Action::Toggle(app.name.clone(), !app.enabled));
                    }
                    if ui.button("Show folder").clicked() {
                        actions.push(Action::Reveal(app.path.clone()));
                    }
                    if let Some(ipa) = st.and_then(|s| s.ipa_path.clone())
                        && ui.button("Show IPA").clicked()
                    {
                        actions.push(Action::Reveal(ipa));
                    }
                    if ui
                        .add_enabled(
                            !self.running,
                            egui::Button::new(RichText::new("Remove").color(Color32::from_rgb(220, 70, 70))),
                        )
                        .clicked()
                    {
                        actions.push(Action::AskRemove(app.name.clone()));
                    }
                });
            });
        }
    }

    fn phone_tab(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.heading("Sideloaded apps on your iPhone");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!self.phone_loading, egui::Button::new("Reload")).clicked() {
                    actions.push(Action::ReloadPhone);
                }
                if self.phone_loading {
                    ui.spinner();
                }
            });
        });
        match &self.phone {
            None => {
                ui.spinner();
            }
            Some(Err(e)) => {
                ui.add_space(6.0);
                ui.colored_label(Color32::from_rgb(210, 150, 30), capitalize(e));
                ui.label(RichText::new("Connect the phone, then press Reload.").weak());
            }
            Some(Ok(p)) => {
                ui.label(RichText::new(format!("{} · {} · {} app(s)", p.device_name, p.transport, p.apps.len())).weak());
                ui.add_space(6.0);
                if p.apps.is_empty() {
                    ui.label("No sideloaded apps on this phone.");
                    return;
                }
                egui::Grid::new("phone-apps")
                    .striped(true)
                    .num_columns(5)
                    .spacing([16.0, 8.0])
                    .show(ui, |ui| {
                        for h in ["App", "Bundle ID", "Version", "Status", ""] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for a in &p.apps {
                            ui.label(&a.name);
                            ui.label(RichText::new(&a.bundle_id).monospace());
                            ui.label(if a.build.is_empty() || a.build == a.version {
                                a.version.clone()
                            } else {
                                format!("{} ({})", a.version, a.build)
                            });
                            match &a.managed_by {
                                Some(name) => {
                                    ui.label(RichText::new(format!("Managed as {name}")).color(Color32::from_rgb(60, 170, 90)));
                                    if ui.add_enabled(self.can_start_refresh(), egui::Button::new("Refresh")).clicked() {
                                        actions.push(Action::Refresh(vec![name.clone()], false));
                                    }
                                }
                                None => {
                                    ui.label(RichText::new("Not managed").weak());
                                    if ui
                                        .add_enabled(!self.running, egui::Button::new("Manage…"))
                                        .on_hover_text("Pick this app's source folder so it gets refreshed")
                                        .clicked()
                                    {
                                        actions.push(Action::Manage(a.bundle_id.clone()));
                                    }
                                }
                            }
                            ui.end_row();
                        }
                    });
            }
        }
    }

    fn health_tab(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.heading("Environment");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!self.checks_loading, egui::Button::new("Run checks")).clicked() {
                    actions.push(Action::RunDoctor);
                }
                if self.checks_loading {
                    ui.spinner();
                }
            });
        });
        let Some(checks) = &self.checks else {
            ui.label(RichText::new("Run checks to verify Xcode, signing, the phone and each app's tools.").weak());
            return;
        };
        egui::Grid::new("checks")
            .striped(true)
            .num_columns(3)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                for c in checks {
                    let (mark, color) = match c.level {
                        Level::Ok => ("✔", Color32::from_rgb(60, 170, 90)),
                        Level::Warn => ("!", Color32::from_rgb(210, 150, 30)),
                        Level::Fail => ("✖", Color32::from_rgb(220, 70, 70)),
                    };
                    ui.label(RichText::new(mark).color(color).strong());
                    ui.label(RichText::new(&c.name).strong());
                    ui.label(&c.detail);
                    ui.end_row();
                }
            });
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let config_path = self.paths.config_file();
        let schedule_status = self.overview.as_ref().and_then(|o| o.as_ref().ok()).map(|o| o.schedule.clone());
        let Some(g) = &mut self.settings else {
            ui.spinner();
            return;
        };
        card(ui, |ui| {
            ui.heading("Refreshing");
            egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Refresh when fewer than");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut g.refresh_before_days).range(0..=30));
                    ui.label("days remain");
                });
                ui.end_row();
                ui.label("Device");
                ui.add(egui::TextEdit::singleline(&mut g.device).hint_text("auto, a UDID, or a device name"));
                ui.end_row();
                ui.label("Signing team");
                ui.add(egui::TextEdit::singleline(&mut g.team_id).hint_text("auto"));
                ui.end_row();
                ui.label("");
                ui.checkbox(&mut g.launch_after_install, "Launch apps after installing");
                ui.end_row();
                ui.label("");
                ui.checkbox(&mut g.notify, "Desktop notifications");
                ui.end_row();
                ui.label("Copy built IPAs to");
                ui.horizontal(|ui| {
                    let mut s = g.ipa_drop_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                    if ui
                        .add(egui::TextEdit::singleline(&mut s).hint_text("optional shared folder for Windows"))
                        .changed()
                    {
                        g.ipa_drop_dir = (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()));
                    }
                    if ui.button("Browse…").clicked()
                        && let Some(d) = rfd::FileDialog::new().pick_folder()
                    {
                        g.ipa_drop_dir = Some(d);
                    }
                });
                ui.end_row();
                if cfg!(target_os = "macos") {
                    ui.label("Xcode developer dir");
                    let mut s = g.developer_dir.display().to_string();
                    if ui.text_edit_singleline(&mut s).changed() {
                        g.developer_dir = PathBuf::from(s);
                    }
                    ui.end_row();
                    ui.label("Expected Xcode version");
                    ui.add(egui::DragValue::new(&mut g.xcode_major).range(0..=99));
                    ui.end_row();
                }
                ui.label("Apple ID (.ipa apps)");
                ui.label(match &g.apple_id {
                    Some(e) => format!("{e} — change with `refresher login`"),
                    None => "not set — run `refresher login` in a terminal".into(),
                });
                ui.end_row();
            });
            ui.add_space(6.0);
            if ui.button(RichText::new("Save settings").strong()).clicked() {
                actions.push(Action::SaveSettings);
            }
        });
        card(ui, |ui| {
            ui.heading("Background refresh");
            let mut login = self.login_enabled;
            if ui
                .checkbox(&mut login, "Start at login (menu bar icon + background refresh)")
                .on_hover_text("Opens hidden in the menu bar at login; closing the window keeps it there")
                .changed()
            {
                self.toggle_login();
            }
            match self.overview.as_ref().and_then(|o| o.as_ref().ok()) {
                Some(o) => background_status_lines(ui, o, actions),
                None => {
                    ui.label(match schedule_status.flatten() {
                        Some(s) => format!("Installed: {s}"),
                        None => "Not installed.".into(),
                    });
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.schedule_interval, true, "Check every");
                ui.add_enabled(
                    self.schedule_interval,
                    egui::DragValue::new(&mut self.schedule_minutes).range(5..=1440).suffix(" min"),
                );
                ui.label(RichText::new("(recommended)").weak());
            });
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.schedule_interval, false, "Once a day at");
                ui.add_enabled(
                    !self.schedule_interval,
                    egui::TextEdit::singleline(&mut self.schedule_time).desired_width(60.0),
                );
            });
            ui.horizontal(|ui| {
                if ui.button("Install").clicked() {
                    actions.push(Action::InstallSchedule);
                }
                if ui.button("Remove").clicked() {
                    actions.push(Action::RemoveSchedule);
                }
            });
            ui.label(
                RichText::new(
                    "Each check is instant unless an app is inside its expiry window; then it refreshes as soon as \
                     the phone is reachable over USB or Wi-Fi. You're only notified when something is refreshed, \
                     or when an app is about to expire and the phone can't be reached.",
                )
                .weak()
                .small(),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("Config: {}", config_path.display())).weak().small());
            if ui.small_button("Show").clicked() {
                actions.push(Action::Reveal(config_path.clone()));
            }
        });
    }

    fn log_panel(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .default_height(120.0)
            .min_height(36.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&self.run_status).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(log) = self.last_log.clone()
                            && ui.small_button("Open log").clicked()
                        {
                            actions.push(Action::Reveal(log));
                        }
                        ui.checkbox(&mut self.show_build_output, "Build output");
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        let dark = ui.visuals().dark_mode;
                        for (kind, text) in &self.log {
                            let color = match kind {
                                LogKind::Phase => ui.visuals().hyperlink_color,
                                LogKind::Line => ui.visuals().weak_text_color(),
                                LogKind::Warn => Color32::from_rgb(210, 150, 30),
                                LogKind::Ok => Color32::from_rgb(60, 170, 90),
                                LogKind::Bad => Color32::from_rgb(220, 70, 70),
                            };
                            ui.label(RichText::new(text).monospace().size(12.0).color(color));
                        }
                        if self.log.is_empty() {
                            ui.label(RichText::new("Refresh output appears here.").weak().color(if dark {
                                Color32::GRAY
                            } else {
                                Color32::DARK_GRAY
                            }));
                        }
                    });
            });
    }

    fn dialogs(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        // Add / Manage
        let mut close_add = false;
        let mut save: Option<AppEntry> = None;
        if let Some(d) = &mut self.add_dialog {
            let modal = egui::Modal::new(egui::Id::new("add-app")).show(ctx, |ui| {
                ui.set_width(520.0);
                ui.heading("Add app");
                ui.label(RichText::new(format!("{} · {}", d.entry.kind, d.entry.path.display())).weak());
                if let Some(note) = &d.note {
                    ui.colored_label(Color32::from_rgb(210, 150, 30), note);
                }
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut d.name);
                });
                let e = &d.entry;
                let mut lines = vec![];
                if let Some(b) = &e.bundle_id {
                    lines.push(format!("bundle id   {b}"));
                }
                if e.kind.from_source() {
                    lines.push(format!(
                        "build       {} · {} · {}",
                        e.workspace
                            .as_ref()
                            .map(|w| w.display().to_string())
                            .unwrap_or_else(|| "ios/*.xcworkspace (generated)".into()),
                        e.scheme.as_deref().unwrap_or("(workspace name)"),
                        e.configuration
                    ));
                }
                if let Some(s) = &e.env_script {
                    lines.push(format!("env         . {s}"));
                }
                if let Some(w) = &e.build_wrapper {
                    lines.push(format!("wrapper     {w}"));
                }
                for p in &e.prepare {
                    lines.push(format!("prepare     $ {p}"));
                }
                egui::Frame::NONE
                    .fill(ui.visuals().extreme_bg_color)
                    .inner_margin(8.0)
                    .corner_radius(6.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(lines.join("\n")).monospace().size(12.0));
                    });
                ui.label(
                    RichText::new("You can fine-tune the recipe later in the config file.")
                        .weak()
                        .small(),
                );
                ui.horizontal(|ui| {
                    let valid = !d.name.trim().is_empty() && d.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                    if ui.add_enabled(valid, egui::Button::new(RichText::new("Add").strong())).clicked() {
                        let mut entry = d.entry.clone();
                        entry.name = d.name.trim().to_string();
                        save = Some(entry);
                    }
                    if ui.button("Cancel").clicked() {
                        close_add = true;
                    }
                });
            });
            if modal.should_close() {
                close_add = true;
            }
        }
        if let Some(entry) = save {
            let name = entry.name.clone();
            self.add_dialog = None;
            self.edit_config(|cfg| {
                if cfg.app(&entry.name).is_some() {
                    return Err(format!("an app named '{}' already exists", entry.name));
                }
                cfg.pin_xcode_major();
                cfg.apps.push(entry);
                Ok(())
            });
            self.tab = Tab::Apps;
            self.toast(format!("Added {name}. Refresh it to build and install."));
        } else if close_add {
            self.add_dialog = None;
        }

        // Remove confirmation
        if let Some(name) = self.confirm_remove.clone() {
            let modal = egui::Modal::new(egui::Id::new("remove-app")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.heading(format!("Remove {name}?"));
                ui.label("It stops being refreshed. The app on your phone, and its data, are not touched.");
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Remove").color(Color32::from_rgb(220, 70, 70))).clicked() {
                        actions.push(Action::Remove(name.clone()));
                        self.confirm_remove = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_remove = None;
                    }
                });
            });
            if modal.should_close() {
                self.confirm_remove = None;
            }
        }
    }

    fn toast_overlay(&mut self, ctx: &egui::Context) {
        let Some((msg, at)) = &self.toast else { return };
        if at.elapsed() > Duration::from_secs(5) {
            self.toast = None;
            return;
        }
        egui::Area::new(egui::Id::new("toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -24.0])
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).inner_margin(10.0).show(ui, |ui| {
                    ui.set_max_width(520.0);
                    ui.label(msg);
                });
            });
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

// -------------------------------------------------------------- helpers ----

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let r = egui::Frame::group(ui.style())
        .inner_margin(12.0)
        .corner_radius(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner;
    ui.add_space(8.0);
    r
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// One-line description of the phone, for the header.
fn device_line(paths: &Paths) -> String {
    let selector = Config::load(paths).map(|c| c.global.device).unwrap_or_else(|_| "auto".into());
    if cfg!(target_os = "macos") {
        match refresher_core::device::list() {
            Ok(ds) => match refresher_core::device::select(&ds, &selector) {
                Ok(d) => format!("{} · {} · iOS {} · {}", d.name, d.model, d.os_version, d.transport_label()),
                Err(_) if ds.is_empty() => "No paired iPhone".into(),
                Err(e) => format!("{e:#}").lines().next().unwrap_or_default().to_string(),
            },
            Err(e) => format!("{e:#}"),
        }
    } else {
        match refresher_core::appleid::list_devices() {
            Ok(ds) if ds.is_empty() => "No iPhone connected — plug it in and tap Trust".into(),
            Ok(ds) => ds
                .iter()
                .map(|d| format!("{} · {}", d.name, d.transport))
                .collect::<Vec<_>>()
                .join("   "),
            Err(e) => format!("{e:#}"),
        }
    }
}

/// Show a file or folder in Finder / Explorer.
fn reveal(path: &Path) {
    let _ = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg("-R").arg(path).spawn()
    } else if cfg!(windows) {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()
    } else {
        std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn()
    };
}

/// The scheduled job runs the CLI: bundled next to this app, or the
/// workspace / cargo build.
fn cli_binary() -> Option<PathBuf> {
    let name = if cfg!(windows) { "refresher.exe" } else { "refresher" };
    let mut candidates = vec![];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(name));
    }
    // Development builds also look in this checkout's target/release.
    if cfg!(debug_assertions) {
        candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/release").join(name));
    }
    if let Ok(home) = refresher_core::paths::home_dir() {
        candidates.push(home.join(".cargo/bin").join(name));
    }
    candidates.into_iter().find(|p| p.is_file()).and_then(|p| p.canonicalize().ok())
}

fn install_schedule(paths: &Paths, trigger: schedule::Trigger) -> Result<String, String> {
    let cfg = Config::load(paths).map_err(|e| format!("{e:#}"))?;
    let cli = cli_binary().ok_or("the refresher CLI isn't next to this app — build it with `make build`")?;
    schedule::install_for(&cfg, paths, trigger, &cli)
        .map(|(what, _)| what)
        .map_err(|e| format!("{e:#}"))
}

// ------------------------------------------------------- background job ----

const GREEN: Color32 = Color32::from_rgb(60, 170, 90);
const AMBER: Color32 = Color32::from_rgb(210, 150, 30);
const RED: Color32 = Color32::from_rgb(220, 70, 70);

fn local(t: chrono::DateTime<Utc>) -> String {
    let t = t.with_timezone(&chrono::Local);
    if t.date_naive() == chrono::Local::now().date_naive() {
        t.format("today %H:%M").to_string()
    } else {
        t.format("%a %b %-d %H:%M").to_string()
    }
}

/// When the next app enters its refresh window, and which app.
fn next_due(o: &Overview) -> Option<(chrono::DateTime<Utc>, String)> {
    let window = chrono::Duration::days(o.cfg.global.refresh_before_days.into());
    o.cfg
        .apps
        .iter()
        .filter(|a| a.enabled)
        .filter_map(|a| {
            o.state
                .current_install(&a.name)
                .map(|(_, i)| (i.expires_at - window, a.name.clone()))
        })
        .min()
}

/// Status card at the top of the Apps tab.
fn background_card(ui: &mut egui::Ui, o: &Overview, actions: &mut Vec<Action>) {
    card(ui, |ui| {
        ui.label(RichText::new("Background refresh").strong());
        background_status_lines(ui, o, actions);
    });
}

fn background_status_lines(ui: &mut egui::Ui, o: &Overview, actions: &mut Vec<Action>) {
    let Some(job) = &o.job else {
        ui.horizontal(|ui| {
            status_dot(ui, AMBER);
            ui.label(RichText::new("Off").color(AMBER).strong());
            ui.label("Apps expire after 7 days unless you refresh them by hand.");
            if ui
                .button("Turn on")
                .on_hover_text("Check every 30 minutes and refresh over USB or Wi-Fi near expiry")
                .clicked()
            {
                actions.push(Action::EnableBackground);
            }
        });
        return;
    };
    ui.horizontal(|ui| {
        let trigger = job.trigger.map(|t| t.to_string()).unwrap_or_else(|| "installed".into());
        if !job.running && o.lock_holder.is_some() {
            ui.spinner();
            ui.label(
                RichText::new("A refresh started elsewhere is running")
                    .color(ui.visuals().hyperlink_color)
                    .strong(),
            );
            ui.label(RichText::new(format!("· checks {trigger}")).weak());
        } else if job.running {
            ui.spinner();
            ui.label(RichText::new("Checking now…").color(ui.visuals().hyperlink_color).strong());
            ui.label(RichText::new(format!("· {trigger}")).weak());
        } else if !job.loaded {
            status_dot(ui, RED);
            ui.label(RichText::new("Installed but not loaded").color(RED).strong());
            ui.label(RichText::new("— reinstall it below or with `make schedule`").weak());
        } else {
            status_dot(ui, GREEN);
            ui.label(RichText::new("On").color(GREEN).strong());
            ui.label(RichText::new(format!("· checks {trigger}")).weak());
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("View log").clicked() {
                actions.push(Action::Reveal(o.logs_dir.join("scheduled.out.log")));
            }
            if ui
                .add_enabled(
                    !job.running && job.loaded && o.lock_holder.is_none(),
                    egui::Button::new("Run check now").small(),
                )
                .clicked()
            {
                actions.push(Action::RunCheckNow);
            }
        });
    });
    if let Some(p) = &o.bg_progress {
        let ago = |t: std::time::SystemTime| t.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        let fmt = |s: u64| {
            if s >= 3600 {
                format!("{}h {}m", s / 3600, (s % 3600) / 60)
            } else if s >= 60 {
                format!("{} min", s / 60)
            } else {
                format!("{s} s")
            }
        };
        let quiet = ago(p.last_output);
        ui.label(RichText::new(&p.step).color(ui.visuals().hyperlink_color).small());
        ui.label(
            RichText::new(format!(
                "Running for {} · last output {} ago{}",
                fmt(ago(p.started)),
                fmt(quiet),
                if quiet > 600 { " — this looks stuck; check the log" } else { "" }
            ))
            .color(if quiet > 600 { AMBER } else { ui.visuals().weak_text_color() })
            .small(),
        );
        ui.label(
            RichText::new("A full rebuild (after source changes) can take 5–15 minutes.")
                .weak()
                .small(),
        );
    }
    match &o.last_check {
        Some(c) => {
            let color = if c.ok { ui.visuals().text_color() } else { AMBER };
            let mut line = format!("Last check {} — {}", local(c.at), c.summary);
            if let Some(schedule::Trigger::Every { minutes }) = job.trigger
                && !job.running
            {
                line.push_str(&format!(
                    " · next check ~{}",
                    local(c.at + chrono::Duration::minutes(minutes.into())).replace("today ", "")
                ));
            }
            ui.label(RichText::new(line).color(color).small());
        }
        None => {
            ui.label(RichText::new("No checks recorded yet.").weak().small());
        }
    }
    match next_due(o) {
        Some((when, app)) if when <= Utc::now() => {
            ui.label(
                RichText::new(format!("{app} is due now — it refreshes as soon as the phone is reachable."))
                    .color(AMBER)
                    .small(),
            );
        }
        Some((when, app)) => {
            ui.label(RichText::new(format!("Next refresh due {} ({app})", local(when))).weak().small());
        }
        None => {
            ui.label(
                RichText::new("Nothing to watch yet — refresh an app once by hand first.")
                    .weak()
                    .small(),
            );
        }
    }
}

/// A filled status dot (the bundled fonts have no "●" glyph).
fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

/// Settings → Save: copy only the fields the user changed in the form
/// (`edited` differs from `base`, the snapshot the form started from) onto
/// the config as it is on disk now. Anything else, including fields changed
/// meanwhile by the CLI or another window (`apple_id` from `refresher login`,
/// `xcode_major` pinned by Add), is kept.
fn merge_settings(disk: &mut Global, base: &Global, edited: &Global) {
    macro_rules! take {
        ($($f:ident),* $(,)?) => {
            $( if edited.$f != base.$f { disk.$f = edited.$f.clone(); } )*
        };
    }
    take!(
        refresh_before_days,
        device,
        team_id,
        launch_after_install,
        notify,
        ipa_drop_dir,
        developer_dir,
        xcode_major
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_save_keeps_changes_made_elsewhere() {
        // Regression (CR-01): Save used to overwrite the whole [global] table
        // with the snapshot taken when the window opened.
        let base = Global::default();
        let mut disk = base.clone();
        disk.apple_id = Some("me@example.com".into()); // `refresher login` meanwhile
        disk.xcode_major = 27; // pinned by Add meanwhile
        let mut edited = base.clone();
        edited.notify = false; // the user's only change in the form
        merge_settings(&mut disk, &base, &edited);
        assert!(!disk.notify);
        assert_eq!(disk.apple_id.as_deref(), Some("me@example.com"));
        assert_eq!(disk.xcode_major, 27);
        // A field the user did change wins over the disk value.
        let mut edited2 = base.clone();
        edited2.xcode_major = 26;
        merge_settings(&mut disk, &base, &edited2);
        assert_eq!(disk.xcode_major, 26);
    }

    #[test]
    fn next_due_uses_enabled_installed_apps() {
        use refresher_core::config::{AppEntry, AppKind};
        use refresher_core::state::{AppState, Install};
        let app = |n: &str, enabled: bool| AppEntry {
            name: n.into(),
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
            env: Default::default(),
        };
        let now = Utc::now();
        let installed = |days: i64| AppState {
            installs: [(
                "U".to_string(),
                Install {
                    installed_at: now,
                    expires_at: now + chrono::Duration::days(days),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };
        let mut cfg = Config {
            apps: vec![app("a", true), app("b", true), app("off", false), app("never", true)],
            ..Default::default()
        };
        cfg.global.refresh_before_days = 1;
        let state = State {
            apps: [
                ("a".to_string(), installed(5)),
                ("b".to_string(), installed(3)),
                ("off".to_string(), installed(0)),
            ]
            .into(),
            ..Default::default()
        };
        let o = Overview {
            cfg,
            state,
            changed: Default::default(),
            schedule: None,
            job: None,
            last_check: None,
            bg_progress: None,
            lock_holder: None,
            logs_dir: PathBuf::new(),
        };
        let (when, name) = next_due(&o).unwrap();
        assert_eq!(name, "b");
        assert!((when - (now + chrono::Duration::days(2))).num_seconds().abs() < 2);
    }

    #[test]
    fn background_progress_reads_the_newest_run_log() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::at(t.path().to_path_buf());
        paths.ensure().unwrap();
        assert!(bg_progress(&paths).is_none(), "no logs yet");
        let old = paths.logs_dir().join("20260101-000000.log");
        std::fs::write(&old, "[10:00:00] [old-app] ▸ old step\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(600))
            .unwrap();
        std::fs::write(paths.logs_dir().join("scheduled.out.log"), "[x] [-] ▸ ignored\n").unwrap();
        std::fs::write(
            paths.logs_dir().join("20260102-000000.log"),
            "[10:00:00] [-] ▸ Xcode 27\n[10:00:01] [my-app] ▸ xcodebuild MyApp\nplain output line\n",
        )
        .unwrap();
        assert_eq!(bg_progress(&paths).unwrap().step, "my-app — xcodebuild MyApp");
    }
}
