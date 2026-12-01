//! `refresher` — keep sideloaded iOS apps installed and signed.
//!
//!   refresher add ~/Develop/my-app      register an app (stack auto-detected)
//!   refresher refresh                   rebuild/re-sign + install whatever needs it
//!   refresher status                    expiry countdown per app

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use refresher_core::doctor::Level;
use refresher_core::refresh::RunReport;
use refresher_core::{AppOutcome, Config, Paths, RefreshOptions, Reporter, State, detect, device, doctor, schedule};

#[derive(Parser)]
#[command(
    name = "refresher",
    version,
    about = "Build, re-sign and reinstall sideloaded iOS apps before their free Apple ID signature expires"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Register an app by its source directory (Flutter, Expo or native Xcode)
    /// or an .ipa. Without a path, scans a projects folder and lets you pick.
    Add {
        dir: Option<PathBuf>,
        /// Folder to scan when no path is given.
        #[arg(long, default_value = "~/Develop")]
        scan: PathBuf,
        /// Name used in commands and logs (default: directory name).
        #[arg(long)]
        name: Option<String>,
        /// Show the detected recipe without saving it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Unregister an app (its installed copy on the phone is left alone).
    Remove { name: String },
    /// Include an app in `refresh --all` again.
    Enable { name: String },
    /// Leave an app out of `refresh --all` without unregistering it.
    Disable { name: String },
    /// Registered apps and their recipes.
    List,
    /// Rebuild or re-sign and install apps that need it.
    Refresh(RefreshArgs),
    /// Signature expiry and source state per app.
    Status {
        /// Also ask the phone which of the apps are installed.
        #[arg(long)]
        check_device: bool,
    },
    /// Connected and remembered iOS devices.
    Devices,
    /// Save the Apple ID used for .ipa apps (password goes to the OS keychain)
    /// and verify it, answering 2FA once so later runs are unattended.
    Login {
        #[arg(long)]
        email: Option<String>,
    },
    /// Forget the saved Apple ID password.
    Logout,
    /// Check Xcode, signing, the device and each app's tools.
    Doctor,
    /// Daily background refresh of expiring apps.
    Schedule {
        #[command(subcommand)]
        cmd: ScheduleCmd,
    },
    /// Start the desktop app at login (hidden in the menu bar / tray). Also
    /// makes sure the background refresh is installed.
    Autostart {
        /// on, off or status.
        #[arg(value_parser = ["on", "off", "status"], default_value = "status")]
        state: String,
    },
    /// Config file location and contents.
    Config {
        #[command(subcommand)]
        cmd: Option<ConfigCmd>,
    },
}

#[derive(Args)]
struct RefreshArgs {
    /// Apps to refresh (default: all enabled apps).
    apps: Vec<String>,
    /// Refresh all enabled apps (the default when no names are given).
    #[arg(long, conflicts_with = "apps")]
    all: bool,
    /// Full rebuild even if nothing changed.
    #[arg(long)]
    force: bool,
    /// Only apps whose install expires soon (ignores source edits).
    #[arg(long)]
    only_expiring: bool,
    /// Device UDID or name (default: config `device`, usually auto).
    #[arg(long)]
    device: Option<String>,
    /// Show what would run, change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Launch each app after installing.
    #[arg(long)]
    launch: bool,
    /// Build, sign and export the IPA, but don't install on the phone.
    #[arg(long)]
    no_install: bool,
    /// No desktop notification.
    #[arg(long)]
    no_notify: bool,
    /// Stream full build output.
    #[arg(short, long)]
    verbose: bool,
    /// What the scheduled job runs: only installed apps inside their expiry
    /// window, silent when there's nothing to do, throttled warnings.
    #[arg(long, conflicts_with_all = ["apps", "force", "dry_run", "no_install"])]
    background: bool,
}

#[derive(Subcommand)]
enum ScheduleCmd {
    /// Install (or replace) the background job. By default it checks every
    /// 30 minutes and refreshes apps inside their expiry window as soon as the
    /// phone is reachable (USB or Wi-Fi).
    Install {
        /// How often to check, e.g. 30m, 1h.
        #[arg(long, default_value = "30m", conflicts_with = "at")]
        every: String,
        /// Instead, run once a day at this time (24h HH:MM).
        #[arg(long)]
        at: Option<String>,
    },
    Uninstall,
    Status,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config file path.
    Path,
    /// Print the config file.
    Show,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {e:#}", paint("error:", RED));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let paths = Paths::resolve()?;
    let mut cfg = Config::load(&paths)?;
    for w in &cfg.warnings {
        eprintln!("{} config: {w}", paint("warning:", YELLOW));
    }
    match cli.cmd {
        Cmd::Add {
            dir: Some(dir),
            name,
            dry_run,
            ..
        } => add(&mut cfg, &paths, &dir, name.as_deref(), dry_run)?,
        Cmd::Add {
            dir: None, scan, dry_run, ..
        } => pick_and_add(&mut cfg, &paths, &scan, dry_run)?,
        Cmd::Remove { name } => {
            let before = cfg.apps.len();
            cfg.apps.retain(|a| a.name != name);
            if cfg.apps.len() == before {
                bail!("no app named '{name}'");
            }
            cfg.save(&paths)?;
            println!("removed {name} (the installed app on the phone is untouched)");
        }
        Cmd::Enable { name } | Cmd::Disable { name } if cfg.app(&name).is_none() => bail!("no app named '{name}'"),
        Cmd::Enable { name } => set_enabled(&mut cfg, &paths, &name, true)?,
        Cmd::Disable { name } => set_enabled(&mut cfg, &paths, &name, false)?,
        Cmd::List => list(&cfg)?,
        Cmd::Refresh(args) => return refresh(&cfg, &paths, args),
        Cmd::Status { check_device } => status(&cfg, &paths, check_device)?,
        Cmd::Devices => devices()?,
        Cmd::Login { email } => login(&mut cfg, &paths, email)?,
        Cmd::Logout => {
            if let Some(email) = cfg.global.apple_id.take() {
                refresher_core::appleid::forget_password(&email)?;
                cfg.save(&paths)?;
                println!("forgot the password for {email}");
            } else {
                println!("not signed in");
            }
        }
        Cmd::Doctor => return Ok(run_doctor(&cfg, &paths)),
        Cmd::Schedule { cmd } => schedule_cmd(&cfg, &paths, cmd)?,
        Cmd::Autostart { state } => autostart_cmd(&cfg, &paths, &state)?,
        Cmd::Config { cmd } => match cmd.unwrap_or(ConfigCmd::Path) {
            ConfigCmd::Path => println!("{}", paths.config_file().display()),
            ConfigCmd::Show => match std::fs::read_to_string(paths.config_file()) {
                Ok(s) => print!("{s}"),
                Err(_) => println!("(no config yet — run `refresher add <dir>`)"),
            },
        },
    }
    Ok(ExitCode::SUCCESS)
}

// ------------------------------------------------------------------ add ----

fn add(cfg: &mut Config, paths: &Paths, dir: &std::path::Path, name: Option<&str>, dry_run: bool) -> Result<()> {
    let dir = refresher_core::paths::absolutize(dir)?;
    if let Some(existing) = cfg.app_by_path(&dir) {
        bail!(
            "{} is already registered as '{}' — edit {}",
            dir.display(),
            existing.name,
            paths.config_file().display()
        );
    }
    let entry = detect::detect(&dir, name)?;
    if cfg.app(&entry.name).is_some() {
        bail!("an app named '{}' already exists — pass --name", entry.name);
    }
    println!("{} {} ({})\n", paint("detected", GREEN), entry.name, entry.kind);
    let snippet = toml_snippet(&entry)?;
    println!("{snippet}");
    if dry_run {
        println!("(dry run — nothing saved)");
        return Ok(());
    }
    cfg.pin_xcode_major();
    cfg.apps.push(entry);
    cfg.save(paths)?;
    println!("saved to {}", paths.config_file().display());
    let enabled = cfg.apps.iter().filter(|a| a.enabled).count();
    if enabled > cfg.global.max_active_apps {
        println!(
            "{} {enabled} apps registered; a free Apple ID can only keep {} sideloaded apps active at once",
            paint("warning:", YELLOW),
            cfg.global.max_active_apps
        );
    }
    println!("next: `refresher refresh --dry-run` to preview, then `refresher refresh`");
    Ok(())
}

/// `refresher add` with no path: list unregistered iOS projects under `root`
/// and add the ones the user picks.
fn pick_and_add(cfg: &mut Config, paths: &Paths, root: &std::path::Path, dry_run: bool) -> Result<()> {
    use std::io::Write;
    let root = refresher_core::paths::absolutize(root)?;
    let found: Vec<_> = detect::scan(&root)?
        .into_iter()
        .filter(|e| cfg.app_by_path(&e.path).is_none())
        .collect();
    if found.is_empty() {
        println!(
            "no unregistered iOS projects in {} — pass a path: `refresher add <dir>`",
            root.display()
        );
        return Ok(());
    }
    println!("iOS projects in {} not registered yet:\n", root.display());
    for (i, e) in found.iter().enumerate() {
        println!(
            "  {:>2}) {:24} {:8} {}",
            i + 1,
            e.name,
            e.kind.to_string(),
            e.bundle_id.as_deref().unwrap_or("")
        );
    }
    if !std::io::stdin().is_terminal() {
        println!("\n(not a terminal — run `refresher add <dir>` for one of these)");
        return Ok(());
    }
    print!("\nadd which? (numbers like 1,3 · 'all' · Enter to cancel): ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim();
    let picks: Vec<usize> = if line.eq_ignore_ascii_case("all") {
        (0..found.len()).collect()
    } else {
        line.split([',', ' '])
            .filter(|t| !t.is_empty())
            .map(|t| {
                t.parse::<usize>()
                    .ok()
                    .filter(|n| (1..=found.len()).contains(n))
                    .map(|n| n - 1)
                    .with_context(|| format!("'{t}' isn't one of 1–{}", found.len()))
            })
            .collect::<Result<_>>()?
    };
    if picks.is_empty() {
        println!("nothing added");
        return Ok(());
    }
    for i in picks {
        let e = &found[i];
        println!();
        if let Err(err) = add(cfg, paths, &e.path, None, dry_run) {
            println!("{} {}: {err:#}", paint("skipped", YELLOW), e.name);
        }
    }
    Ok(())
}

fn toml_snippet(entry: &refresher_core::AppEntry) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Wrap<'a> {
        apps: [&'a refresher_core::AppEntry; 1],
    }
    Ok(toml::to_string_pretty(&Wrap { apps: [entry] })?)
}

fn set_enabled(cfg: &mut Config, paths: &Paths, name: &str, on: bool) -> Result<()> {
    let app = cfg.apps.iter_mut().find(|a| a.name == name).context("no such app")?;
    app.enabled = on;
    cfg.save(paths)?;
    println!("{name} {}", if on { "enabled" } else { "disabled" });
    Ok(())
}

// ----------------------------------------------------------------- list ----

fn list(cfg: &Config) -> Result<()> {
    if cfg.apps.is_empty() {
        println!("no apps registered — `refresher add <dir>`");
        return Ok(());
    }
    for a in &cfg.apps {
        println!(
            "{} {}{}",
            paint(&a.name, BOLD),
            a.kind,
            if a.enabled { String::new() } else { paint(" (disabled)", DIM) }
        );
        println!("  path       {}", a.path.display());
        if let Some(b) = &a.bundle_id {
            println!("  bundle id  {b}");
        }
        println!(
            "  build      {} / {} ({})",
            a.workspace
                .as_ref()
                .map(|w| w.display().to_string())
                .unwrap_or_else(|| "ios/*.xcworkspace (after prepare)".into()),
            a.scheme.as_deref().unwrap_or("<workspace name>"),
            a.configuration
        );
        if let Some(s) = &a.env_script {
            println!("  env        . {s}");
        }
        if let Some(w) = &a.build_wrapper {
            println!("  wrapper    {w}");
        }
        for step in &a.prepare {
            println!("  prepare    $ {step}");
        }
    }
    Ok(())
}

// -------------------------------------------------------------- refresh ----

struct Console {
    verbose: bool,
}

impl Reporter for Console {
    fn phase(&self, app: &str, msg: &str) {
        if app == "-" {
            println!("{} {msg}", paint("•", DIM));
        } else {
            println!("{} {} {msg}", paint("▸", CYAN), paint(&format!("[{app}]"), BOLD));
        }
    }
    fn line(&self, _app: &str, line: &str) {
        if self.verbose {
            println!("{}", paint(&format!("  │ {line}"), DIM));
        }
    }
    fn warn(&self, msg: &str) {
        eprintln!("{} {msg}", paint("warning:", YELLOW));
    }
    fn finished(&self, o: &AppOutcome) {
        if o.ok {
            println!("{} {} {}\n", paint("✓", GREEN), paint(&o.app, BOLD), o.message);
        } else {
            println!("{} {} {}\n", paint("✗", RED), paint(&o.app, BOLD), paint("failed", RED));
            for l in o.message.lines() {
                println!("    {l}");
            }
            println!();
        }
    }
}

fn refresh(cfg: &Config, paths: &Paths, a: RefreshArgs) -> Result<ExitCode> {
    let opts = RefreshOptions {
        apps: if a.all { vec![] } else { a.apps },
        force: a.force,
        only_expiring: a.only_expiring,
        device: a.device,
        dry_run: a.dry_run,
        launch: a.launch.then_some(true),
        notify: a.no_notify.then_some(false),
        no_install: a.no_install,
        background: a.background,
        two_factor: (!a.background && std::io::stdin().is_terminal()).then(tty_two_factor),
    };
    let report = match refresher_core::refresh::refresh(
        cfg,
        paths,
        &opts,
        &Console {
            verbose: a.verbose || a.dry_run,
        },
    ) {
        Ok(r) => r,
        Err(e) if a.background => {
            // Lands in logs/scheduled.err.log.
            eprintln!("[{}] {e:#}", chrono::Local::now().format("%Y-%m-%d %H:%M"));
            return Ok(ExitCode::FAILURE);
        }
        Err(e) => return Err(e),
    };
    if a.background && report.outcomes.is_empty() {
        return Ok(ExitCode::SUCCESS); // nothing due: stay silent
    }
    if a.background {
        println!("[{}] background refresh", chrono::Local::now().format("%Y-%m-%d %H:%M"));
    }
    summary(&report);
    Ok(if report.all_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn summary(r: &RunReport) {
    println!("{}", paint("summary", BOLD));
    let w = r.outcomes.iter().map(|o| o.app.len()).max().unwrap_or(0);
    for o in &r.outcomes {
        let status = if o.ok { paint("ok    ", GREEN) } else { paint("FAILED", RED) };
        let expiry = o.expires_at.map(refresher_core::util::expiry_phrase).unwrap_or_default();
        let action = match (r.dry_run, o.action) {
            (true, refresher_core::Action::Rebuild) => "would rebuild",
            (true, refresher_core::Action::Resign) => "would re-sign",
            (_, refresher_core::Action::Rebuild) if !o.ok => "rebuild",
            (_, refresher_core::Action::Resign) if !o.ok => "re-sign",
            (_, a) => a.label(),
        };
        println!(
            "  {status}  {:w$}  {:16}  {:18}  {:>5}s  {}",
            o.app,
            action,
            o.version.as_deref().unwrap_or("-"),
            o.duration_secs,
            expiry
        );
    }
    if let Some(log) = &r.log_file {
        println!("  log: {}", log.display());
    }
}

// --------------------------------------------------------------- status ----

fn status(cfg: &Config, paths: &Paths, check_device: bool) -> Result<()> {
    if cfg.apps.is_empty() {
        println!("no apps registered — `refresher add <dir>`");
        return Ok(());
    }
    let state = State::load(paths)?;
    let threshold = chrono::Duration::days(cfg.global.refresh_before_days.into());

    // The phone check is a bonus: if the phone can't be reached, still show
    // everything we know from the saved state.
    let on_device: Option<(String, Vec<String>)> = if check_device {
        match refresher_core::phone::list(cfg, &state) {
            Ok(p) => Some((p.udid, p.apps.into_iter().map(|a| a.bundle_id).collect())),
            Err(e) => {
                eprintln!(
                    "{} couldn't check the phone: {}",
                    paint("note:", YELLOW),
                    format!("{e:#}").lines().next().unwrap_or_default()
                );
                None
            }
        }
    } else {
        None
    };

    for app in &cfg.apps {
        let st = state.apps.get(&app.name);
        let fp_now = refresher_core::fingerprint::fingerprint(app).ok();
        println!(
            "{} {}{}",
            paint(&app.name, BOLD),
            st.and_then(|s| s.version.as_deref()).unwrap_or(""),
            if app.enabled { String::new() } else { paint(" (disabled)", DIM) }
        );
        let installs = st.map(|s| &s.installs);
        match installs.filter(|i| !i.is_empty()) {
            None => println!("  {}", paint("not installed by refresher yet", YELLOW)),
            Some(installs) => {
                for (udid, i) in installs {
                    let left = i.expires_at - chrono::Utc::now();
                    let color = if left <= chrono::Duration::zero() {
                        RED
                    } else if left <= threshold {
                        YELLOW
                    } else {
                        GREEN
                    };
                    let src = if Some(&i.fingerprint) == fp_now.as_ref() {
                        "source unchanged"
                    } else {
                        "source changed since install"
                    };
                    let present = match &on_device {
                        Some((u, ids)) if u == udid => {
                            let bid = st.and_then(|s| s.bundle_id.as_deref()).or(app.bundle_id.as_deref()).unwrap_or("");
                            if ids.iter().any(|b| b == bid) {
                                ", on device"
                            } else {
                                ", NOT on device"
                            }
                        }
                        _ => "",
                    };
                    println!(
                        "  {} — {} ({}){present}, {src}",
                        i.device_name,
                        paint(&refresher_core::util::expiry_phrase(i.expires_at), color),
                        i.expires_at.with_timezone(&chrono::Local).format("%a %b %-d %H:%M"),
                    );
                }
            }
        }
        if let Some(r) = st.and_then(|s| s.last_run.as_ref()) {
            println!(
                "  last run {} — {} {}",
                r.at.with_timezone(&chrono::Local).format("%b %-d %H:%M"),
                if r.ok { paint("ok", GREEN) } else { paint("failed", RED) },
                paint(&r.message, DIM)
            );
        }
    }
    Ok(())
}

// -------------------------------------------------------------- devices ----

fn devices() -> Result<()> {
    if !cfg!(target_os = "macos") {
        let ds = refresher_core::appleid::list_devices()?;
        if ds.is_empty() {
            println!("no iPhone connected (usbmuxd sees none)");
        }
        for d in ds {
            println!("{}  {}  {}", paint(&d.name, BOLD), d.udid, d.transport);
        }
        return Ok(());
    }
    let ds = device::list()?;
    if ds.is_empty() {
        println!("no physical iOS devices known to Xcode");
    }
    for d in ds {
        println!(
            "{}  {}  {} iOS {}  {}  {}  developer mode: {}",
            paint(&d.name, BOLD),
            d.udid,
            d.model,
            d.os_version,
            d.transport_label(),
            if d.paired { "paired" } else { "unpaired" },
            d.developer_mode
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- login ----

fn login(cfg: &mut Config, paths: &Paths, email: Option<String>) -> Result<()> {
    use std::io::Write;
    let email = match email.or_else(|| cfg.global.apple_id.clone()) {
        Some(e) => e,
        None => {
            print!("Apple ID email: ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            line.trim().to_string()
        }
    };
    if email.is_empty() {
        bail!("an Apple ID email is required");
    }
    let password = rpassword::prompt_password(format!("Password for {email}: "))?;
    println!("signing in…");
    let team = refresher_core::appleid::verify_login(&email, &password, tty_two_factor(), cfg.global.anisette_url.as_deref())?;
    refresher_core::appleid::save_password(&email, &password)?;
    cfg.global.apple_id = Some(email.clone());
    cfg.save(paths)?;
    println!(
        "{} signed in as {email} (team {team}); password saved to the OS keychain",
        paint("✓", GREEN)
    );
    println!("this machine is now trusted, so scheduled runs can sign without asking for 2FA");
    Ok(())
}

/// Ask for Apple ID 2FA on the terminal.
fn tty_two_factor() -> refresher_core::appleid::TwoFactorPrompt {
    use refresher_core::appleid::{TwoFactorParams, TwoFactorReply};
    std::sync::Arc::new(|p: &TwoFactorParams| {
        use std::io::Write;
        if let Some(err) = &p.last_error {
            eprintln!("{} {err}", paint("2FA:", YELLOW));
        }
        let sms_target = p.selected_number_id.or_else(|| p.numbers.first().map(|n| n.id));
        let hint = match (&sms_target, p.numbers.first()) {
            (Some(_), Some(n)) => format!(" (or 'sms' to text it to …{})", n.last_two_digits),
            _ => String::new(),
        };
        eprint!("Apple ID verification code{hint}: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return TwoFactorReply::Abort;
        }
        match line.trim() {
            "" => TwoFactorReply::Abort,
            "sms" => sms_target.map(TwoFactorReply::Sms).unwrap_or(TwoFactorReply::Abort),
            code => TwoFactorReply::Code(code.to_string()),
        }
    })
}

// --------------------------------------------------------------- doctor ----

fn run_doctor(cfg: &Config, paths: &Paths) -> ExitCode {
    let checks = doctor::run(cfg, paths);
    let w = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in &checks {
        let mark = match c.level {
            Level::Ok => paint("✓", GREEN),
            Level::Warn => paint("!", YELLOW),
            Level::Fail => paint("✗", RED),
        };
        println!("{mark} {:w$}  {}", c.name, c.detail);
    }
    if checks.iter().any(|c| c.level == Level::Fail) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

// ------------------------------------------------------------- schedule ----

fn schedule_cmd(cfg: &Config, paths: &Paths, cmd: ScheduleCmd) -> Result<()> {
    let home = refresher_core::paths::home_dir()?;
    match cmd {
        ScheduleCmd::Install { every, at } => {
            let trigger = match at {
                Some(at) => {
                    let (hour, minute) = schedule::parse_time(&at)?;
                    schedule::Trigger::Daily { hour, minute }
                }
                None => schedule::Trigger::Every {
                    minutes: schedule::parse_every(&every)?,
                },
            };
            let (what, spec) = schedule::install_for(cfg, paths, trigger, &std::env::current_exe()?.canonicalize()?)?;
            println!("installed {what}");
            println!("runs `{} {}` {trigger}", spec.exe.display(), schedule::ARGS.join(" "));
            println!(
                "apps are refreshed once fewer than {} day(s) remain, as soon as the phone is reachable over USB or Wi-Fi",
                cfg.global.refresh_before_days
            );
            println!("Wi-Fi needs \"Connect via network\" for the phone in Xcode's Devices window, and the Mac awake or waking.");
            println!("after updating refresher, run this again so the job uses the new build.");
        }
        ScheduleCmd::Uninstall => {
            schedule::uninstall(&home)?;
            println!("schedule removed");
        }
        ScheduleCmd::Status => match schedule::status(&home) {
            Some(s) => println!("{s}"),
            None => println!("no schedule installed — `refresher schedule install` (checks every 30 min)"),
        },
    }
    Ok(())
}

// ------------------------------------------------------------- autostart ----

/// The desktop app binary: the installed app, else one next to this CLI.
fn desktop_app_binary() -> Option<PathBuf> {
    let mut candidates = vec![];
    if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from(
            "/Applications/iOS App Refresher.app/Contents/MacOS/ios-app-refresher",
        ));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) {
        candidates.push(dir.join(if cfg!(windows) {
            "ios-app-refresher.exe"
        } else {
            "ios-app-refresher"
        }));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn autostart_cmd(cfg: &Config, paths: &Paths, state: &str) -> Result<()> {
    use refresher_core::autostart;
    let home = refresher_core::paths::home_dir()?;
    match state {
        "on" => {
            let exe = desktop_app_binary().context(if cfg!(target_os = "macos") {
                "the desktop app isn't installed — run `make gui-install` first"
            } else {
                "ios-app-refresher isn't next to this CLI — build it with scripts\\build-app.ps1"
            })?;
            autostart::enable(&home, &exe)?;
            println!("{} starts at login, hidden in the menu bar: {}", paint("✓", GREEN), exe.display());
            if schedule::status(&home).is_none() {
                schedule_cmd(
                    cfg,
                    paths,
                    ScheduleCmd::Install {
                        every: "30m".into(),
                        at: None,
                    },
                )?;
            } else {
                println!("{} background refresh already installed", paint("✓", GREEN));
            }
        }
        "off" => {
            autostart::disable(&home)?;
            println!("won't start at login (the background refresh is unchanged — `refresher schedule uninstall` removes it)");
        }
        _ => {
            println!("start at login: {}", if autostart::enabled(&home) { "on" } else { "off" });
            println!("background refresh: {}", schedule::status(&home).unwrap_or_else(|| "off".into()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- style ----

const BOLD: &str = "1";
const DIM: &str = "2";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const CYAN: &str = "36";

fn paint(s: &str, code: &str) -> String {
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    fn parses(args: &[&str]) -> bool {
        Cli::try_parse_from(std::iter::once("refresher").chain(args.iter().copied())).is_ok()
    }

    #[test]
    fn argument_rules() {
        assert!(parses(&["refresh"]));
        assert!(parses(&["refresh", "--background"]));
        assert!(parses(&["refresh", "my-app", "--force", "--launch"]));
        assert!(
            !parses(&["refresh", "--background", "--force"]),
            "background is the scheduled path only"
        );
        assert!(!parses(&["refresh", "--background", "my-app"]));
        assert!(!parses(&["refresh", "--background", "--dry-run"]));
        assert!(!parses(&["refresh", "--all", "my-app"]));
        assert!(parses(&["schedule", "install", "--every", "1h"]));
        assert!(parses(&["schedule", "install", "--at", "09:30"]));
        assert!(!parses(&["schedule", "install", "--every", "1h", "--at", "09:30"]));
        assert!(parses(&["autostart"]) && parses(&["autostart", "on"]));
        assert!(!parses(&["autostart", "bogus"]));
        assert!(parses(&["add"]) && parses(&["add", "/tmp/x", "--name", "x", "--dry-run"]));
    }
}
