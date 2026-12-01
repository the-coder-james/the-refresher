//! Background refresh job.
//!
//! The recommended trigger is **every N minutes**: each run is a cheap check
//! (`refresh --background`) that exits immediately unless an installed app is
//! inside its expiry window, then refreshes over USB or Wi-Fi as soon as the
//! phone is reachable. A fixed **daily** time is also available.
//!
//! - macOS: a launchd LaunchAgent in your login session, so the keychain
//!   (signing identity) and devicectl are available. Missed runs happen when
//!   the Mac wakes.
//! - Linux: a systemd `--user` service + timer.
//! - Windows: a Task Scheduler task via `schtasks`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub const LABEL: &str = "com.theprojects.ios-app-auto-refresher";
const UNIT: &str = "ios-app-auto-refresher";
const TASK: &str = "ios-app-auto-refresher";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Check every `minutes` (and once at login).
    Every { minutes: u32 },
    /// Once a day at this local time.
    Daily { hour: u8, minute: u8 },
}

impl std::fmt::Display for Trigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Trigger::Every { minutes } if minutes % 60 == 0 => write!(f, "every {} h", minutes / 60),
            Trigger::Every { minutes } => write!(f, "every {minutes} min"),
            Trigger::Daily { hour, minute } => write!(f, "daily at {hour:02}:{minute:02}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Spec {
    pub trigger: Trigger,
    pub exe: PathBuf,
    pub log_dir: PathBuf,
    /// PATH for the job; scheduled jobs don't load a shell profile.
    pub path_env: String,
    pub home: PathBuf,
    /// `IOS_REFRESHER_HOME`, when the config lives somewhere custom.
    pub refresher_home: Option<PathBuf>,
}

/// What the job runs.
pub const ARGS: &[&str] = &["refresh", "--background"];

pub fn parse_time(s: &str) -> Result<(u8, u8)> {
    let (h, m) = s.split_once(':').context("time must be HH:MM")?;
    let (h, m): (u8, u8) = (h.trim().parse()?, m.trim().parse()?);
    if h > 23 || m > 59 {
        bail!("time must be between 00:00 and 23:59");
    }
    Ok((h, m))
}

/// `30m`, `30`, `2h`, `1h30m` → minutes (5 min to 24 h).
pub fn parse_every(s: &str) -> Result<u32> {
    let s = s.trim().to_ascii_lowercase();
    let mut total = 0u32;
    let mut num = String::new();
    for c in s.chars() {
        match c {
            '0'..='9' => num.push(c),
            'h' | 'm' => {
                let n: u32 = num.parse().context("interval must look like 30m, 2h or 1h30m")?;
                let add = if c == 'h' { n.checked_mul(60) } else { Some(n) };
                total = add.and_then(|a| total.checked_add(a)).context("interval is too long")?;
                num.clear();
            }
            ' ' => {}
            _ => bail!("interval must look like 30m, 2h or 1h30m"),
        }
    }
    if !num.is_empty() {
        let n = num.parse::<u32>().context("interval must look like 30m, 2h or 1h30m")?;
        total = total.checked_add(n).context("interval is too long")?;
    }
    if !(5..=24 * 60).contains(&total) {
        bail!("interval must be between 5 minutes and 24 hours");
    }
    Ok(total)
}

use crate::util::{systemd_quote, xml_escape};

pub fn launchd_plist(s: &Spec) -> String {
    let mut args = format!("    <string>{}</string>\n", xml_escape(&s.exe.to_string_lossy()));
    for a in ARGS {
        args.push_str(&format!("    <string>{a}</string>\n"));
    }
    let mut env = format!(
        "    <key>PATH</key><string>{}</string>\n    <key>HOME</key><string>{}</string>\n",
        xml_escape(&s.path_env),
        xml_escape(&s.home.to_string_lossy())
    );
    if let Some(h) = &s.refresher_home {
        env.push_str(&format!(
            "    <key>{}</key><string>{}</string>\n",
            crate::paths::HOME_ENV,
            xml_escape(&h.to_string_lossy())
        ));
    }
    let trigger = match s.trigger {
        // RunAtLoad: also check right after login/boot.
        Trigger::Every { minutes } => format!(
            "  <key>StartInterval</key><integer>{}</integer>\n  <key>RunAtLoad</key><true/>\n",
            minutes * 60
        ),
        Trigger::Daily { hour, minute } => format!(
            "  <key>StartCalendarInterval</key>\n  <dict>\n    <key>Hour</key><integer>{hour}</integer>\n    <key>Minute</key><integer>{minute}</integer>\n  </dict>\n"
        ),
    };
    let log = |n: &str| xml_escape(&s.log_dir.join(n).to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
{trigger}  <!-- Standard, not Background: a background-class job is confined to the
       efficiency cores with throttled I/O, which makes an Xcode build ~3x slower.
       The 30-minute checks are cheap; real refreshes should run at full speed. -->
  <key>ProcessType</key><string>Standard</string>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        log("scheduled.out.log"),
        log("scheduled.err.log"),
    )
}

pub fn systemd_units(s: &Spec) -> (String, String) {
    let q = |p: &str| systemd_quote(p);
    let mut env = format!("Environment={}\n", q(&format!("PATH={}", s.path_env)));
    if let Some(h) = &s.refresher_home {
        env.push_str(&format!(
            "Environment={}\n",
            q(&format!("{}={}", crate::paths::HOME_ENV, h.display()))
        ));
    }
    let service = format!(
        "[Unit]\nDescription=Refresh sideloaded iOS apps before they expire\n\n[Service]\nType=oneshot\n{env}ExecStart={} {}\n",
        q(&s.exe.to_string_lossy()),
        ARGS.join(" ")
    );
    let when = match s.trigger {
        Trigger::Every { minutes } => format!("OnBootSec=2min\nOnUnitActiveSec={minutes}min\n"),
        Trigger::Daily { hour, minute } => format!("OnCalendar=*-*-* {hour:02}:{minute:02}:00\nPersistent=true\n"),
    };
    let timer = format!(
        "[Unit]\nDescription=iOS app refresh ({})\n\n[Timer]\n{when}\n[Install]\nWantedBy=timers.target\n",
        s.trigger
    );
    (service, timer)
}

pub fn schtasks_create_args(s: &Spec) -> Vec<String> {
    let mut a: Vec<String> = vec!["/Create".into(), "/F".into()];
    match s.trigger {
        // schtasks takes /MO 1–1439 with MINUTE; a 24 h interval is DAILY.
        Trigger::Every { minutes } if minutes < 1440 => a.extend(["/SC".into(), "MINUTE".into(), "/MO".into(), minutes.to_string()]),
        Trigger::Every { .. } => a.extend(["/SC".into(), "DAILY".into()]),
        Trigger::Daily { hour, minute } => a.extend(["/SC".into(), "DAILY".into(), "/ST".into(), format!("{hour:02}:{minute:02}")]),
    }
    let run = format!("\"{}\" {}", s.exe.display(), ARGS.join(" "));
    // A task can't carry environment variables; set a custom config folder
    // through cmd for that one invocation.
    let tr = match &s.refresher_home {
        Some(h) => format!("cmd /c \"set \"{}={}\" && {run}\"", crate::paths::HOME_ENV, h.display()),
        None => run,
    };
    a.extend(["/TN".into(), TASK.into(), "/TR".into(), tr]);
    a
}

/// Install the job for `cli` (the `refresher` binary) the same way from the
/// CLI and the desktop app: copy the binary into the config folder, build the
/// PATH a job needs, then install. Returns a description of what was written.
pub fn install_for(cfg: &crate::config::Config, paths: &crate::paths::Paths, trigger: Trigger, cli: &Path) -> Result<(String, Spec)> {
    let exe = install_binary(cli, paths)?;
    let mut path = cfg.extra_path();
    if cfg!(unix) {
        path.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(String::from));
    }
    let spec = Spec {
        trigger,
        exe,
        log_dir: paths.logs_dir(),
        path_env: path.join(if cfg!(windows) { ";" } else { ":" }),
        home: crate::paths::home_dir()?,
        refresher_home: std::env::var_os(crate::paths::HOME_ENV).map(PathBuf::from),
    };
    let what = install(&spec)?;
    Ok((what, spec))
}

/// Copy the CLI to `<config dir>/bin/` and return that path, so the job keeps
/// working after `cargo clean` or when the app bundle moves.
pub fn install_binary(src: &Path, paths: &crate::paths::Paths) -> Result<PathBuf> {
    let dir = paths.root.join("bin");
    std::fs::create_dir_all(&dir)?;
    let name = src.file_name().context("binary path has no file name")?;
    let dest = dir.join(name);
    if src.canonicalize().ok() == dest.canonicalize().ok() {
        return Ok(dest);
    }
    let tmp = dir.join(format!(".{}.tmp", name.to_string_lossy()));
    std::fs::copy(src, &tmp).with_context(|| format!("copying {} to {}", src.display(), tmp.display()))?;
    std::fs::rename(&tmp, &dest)?;
    Ok(dest)
}

fn launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn systemd_dir(home: &Path) -> PathBuf {
    systemd_dir_in(home, std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
}

fn systemd_dir_in(home: &Path, xdg_config_home: Option<PathBuf>) -> PathBuf {
    xdg_config_home.unwrap_or_else(|| home.join(".config")).join("systemd/user")
}

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd).args(args).output().with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!("{cmd} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn uid() -> Result<String> {
    Ok(run("id", &["-u"])?.trim().to_string())
}

/// Install (or replace) the job. Returns a description of what was written.
pub fn install(s: &Spec) -> Result<String> {
    // Replacing a loaded job restarts it, which would kill a refresh halfway
    // through a build or install.
    if job_info(&s.home).is_some_and(|j| j.running) {
        bail!("a background refresh is running right now — try again when it finishes (`make schedule-status`)");
    }
    std::fs::create_dir_all(&s.log_dir)?;
    if cfg!(target_os = "macos") {
        let path = launch_agent_path(&s.home);
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        let domain = format!("gui/{}", uid()?);
        let _ = run("launchctl", &["bootout", &format!("{domain}/{LABEL}")]);
        std::fs::write(&path, launchd_plist(s))?;
        run("launchctl", &["bootstrap", &domain, &path.to_string_lossy()])?;
        Ok(format!("LaunchAgent {}", path.display()))
    } else if cfg!(target_os = "linux") {
        let dir = systemd_dir(&s.home);
        std::fs::create_dir_all(&dir)?;
        let (service, timer) = systemd_units(s);
        std::fs::write(dir.join(format!("{UNIT}.service")), service)?;
        std::fs::write(dir.join(format!("{UNIT}.timer")), timer)?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", "--now", &format!("{UNIT}.timer")])?;
        Ok(format!("systemd user timer {}", dir.join(format!("{UNIT}.timer")).display()))
    } else if cfg!(windows) {
        let args = schtasks_create_args(s);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run("schtasks", &args)?;
        Ok(format!("scheduled task '{TASK}'"))
    } else {
        bail!("scheduling isn't supported on this OS")
    }
}

pub fn uninstall(home: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let path = launch_agent_path(home);
        let _ = run("launchctl", &["bootout", &format!("gui/{}/{LABEL}", uid()?)]);
        if path.exists() {
            std::fs::remove_file(path)?;
        }
    } else if cfg!(target_os = "linux") {
        let _ = run("systemctl", &["--user", "disable", "--now", &format!("{UNIT}.timer")]);
        let dir = systemd_dir(home);
        for ext in ["service", "timer"] {
            let _ = std::fs::remove_file(dir.join(format!("{UNIT}.{ext}")));
        }
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    } else if cfg!(windows) {
        run("schtasks", &["/Delete", "/F", "/TN", TASK])?;
    }
    Ok(())
}

/// Live state of the installed job, for the app's status panel.
#[derive(Debug, Clone, Default)]
pub struct JobInfo {
    pub trigger: Option<Trigger>,
    /// Registered with launchd / Task Scheduler / systemd.
    pub loaded: bool,
    /// A check is executing right now.
    pub running: bool,
    pub runs: Option<u64>,
    /// Exit code of the previous run, if any.
    pub last_exit: Option<i64>,
}

fn installed_trigger(home: &Path) -> Option<Trigger> {
    let d = plist::Value::from_file(launch_agent_path(home)).ok()?.into_dictionary()?;
    if let Some(secs) = d.get("StartInterval").and_then(|v| v.as_unsigned_integer()) {
        return Some(Trigger::Every {
            minutes: (secs / 60) as u32,
        });
    }
    let i = d.get("StartCalendarInterval")?.as_dictionary()?;
    Some(Trigger::Daily {
        hour: i.get("Hour")?.as_unsigned_integer()? as u8,
        minute: i.get("Minute")?.as_unsigned_integer()? as u8,
    })
}

/// Parse `launchctl print gui/<uid>/<label>` (top-level keys only).
pub fn parse_launchctl_print(out: &str) -> JobInfo {
    let mut info = JobInfo {
        loaded: true,
        ..Default::default()
    };
    for line in out.lines() {
        // Top-level keys are indented by exactly one tab.
        let Some(rest) = line.strip_prefix('\t') else { continue };
        if rest.starts_with('\t') {
            continue;
        }
        let Some((k, v)) = rest.split_once(" = ") else { continue };
        match k.trim() {
            "state" => info.running = v.trim() == "running",
            "runs" => info.runs = v.trim().parse().ok(),
            "last exit code" => info.last_exit = v.trim().parse().ok(),
            _ => {}
        }
    }
    info
}

/// `None` when no job is installed.
pub fn job_info(home: &Path) -> Option<JobInfo> {
    if cfg!(target_os = "macos") {
        if !launch_agent_path(home).exists() {
            return None;
        }
        let trigger = installed_trigger(home);
        let mut info = uid()
            .ok()
            .and_then(|u| run("launchctl", &["print", &format!("gui/{u}/{LABEL}")]).ok())
            .map(|out| parse_launchctl_print(&out))
            .unwrap_or_default();
        info.trigger = trigger;
        Some(info)
    } else if cfg!(target_os = "linux") {
        let enabled = run("systemctl", &["--user", "is-enabled", &format!("{UNIT}.timer")]).is_ok();
        enabled.then(|| JobInfo {
            loaded: true,
            running: run("systemctl", &["--user", "is-active", &format!("{UNIT}.service")]).is_ok_and(|s| s.trim() == "active"),
            ..Default::default()
        })
    } else if cfg!(windows) {
        let out = run("schtasks", &["/Query", "/TN", TASK, "/FO", "LIST"]).ok()?;
        Some(JobInfo {
            loaded: true,
            running: out.contains("Running"),
            ..Default::default()
        })
    } else {
        None
    }
}

/// Start a check now instead of waiting for the next interval.
pub fn run_now() -> Result<()> {
    if cfg!(target_os = "macos") {
        run("launchctl", &["kickstart", &format!("gui/{}/{LABEL}", uid()?)])?;
    } else if cfg!(target_os = "linux") {
        run("systemctl", &["--user", "start", "--no-block", &format!("{UNIT}.service")])?;
    } else if cfg!(windows) {
        run("schtasks", &["/Run", "/TN", TASK])?;
    } else {
        bail!("scheduling isn't supported on this OS");
    }
    Ok(())
}

/// `Some(description)` when a job is installed.
pub fn status(home: &Path) -> Option<String> {
    if cfg!(target_os = "macos") {
        let path = launch_agent_path(home);
        if !path.exists() {
            return None;
        }
        let when = installed_trigger(home).map(|t| t.to_string());
        let loaded = uid()
            .ok()
            .is_some_and(|u| run("launchctl", &["print", &format!("gui/{u}/{LABEL}")]).is_ok());
        Some(format!(
            "{} ({}) — {}",
            when.unwrap_or_else(|| "?".into()),
            if loaded { "loaded" } else { "NOT loaded" },
            path.display()
        ))
    } else if cfg!(target_os = "linux") {
        run("systemctl", &["--user", "is-enabled", &format!("{UNIT}.timer")])
            .ok()
            .map(|s| format!("systemd timer {UNIT}.timer: {}", s.trim()))
    } else if cfg!(windows) {
        run("schtasks", &["/Query", "/TN", TASK])
            .ok()
            .map(|_| format!("scheduled task '{TASK}'"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(trigger: Trigger) -> Spec {
        Spec {
            trigger,
            exe: "/Users/me/bin/refresher".into(),
            log_dir: "/Users/me/logs".into(),
            path_env: "/opt/homebrew/bin:/usr/bin:/bin".into(),
            home: "/Users/me".into(),
            refresher_home: None,
        }
    }

    fn parsed(xml: &str) -> plist::Dictionary {
        plist::Value::from_reader_xml(xml.as_bytes())
            .expect("valid plist")
            .into_dictionary()
            .unwrap()
    }

    #[test]
    fn plist_interval() {
        let d = parsed(&launchd_plist(&spec(Trigger::Every { minutes: 30 })));
        assert_eq!(d.get("Label").unwrap().as_string(), Some(LABEL));
        let args: Vec<_> = d
            .get("ProgramArguments")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_string())
            .collect();
        assert_eq!(args, vec!["/Users/me/bin/refresher", "refresh", "--background"]);
        assert_eq!(d.get("StartInterval").unwrap().as_unsigned_integer(), Some(1800));
        assert_eq!(d.get("RunAtLoad").unwrap().as_boolean(), Some(true));
        assert_eq!(
            d.get("ProcessType").unwrap().as_string(),
            Some("Standard"),
            "Background would throttle builds"
        );
        assert!(d.get("LowPriorityIO").is_none());
        assert!(d.get("StartCalendarInterval").is_none());
    }

    #[test]
    fn plist_daily() {
        let d = parsed(&launchd_plist(&spec(Trigger::Daily { hour: 9, minute: 5 })));
        let cal = d.get("StartCalendarInterval").unwrap().as_dictionary().unwrap();
        assert_eq!(cal.get("Hour").unwrap().as_unsigned_integer(), Some(9));
        assert_eq!(cal.get("Minute").unwrap().as_unsigned_integer(), Some(5));
        assert!(d.get("StartInterval").is_none());
    }

    #[test]
    fn systemd_and_schtasks() {
        let (svc, timer) = systemd_units(&spec(Trigger::Daily { hour: 9, minute: 5 }));
        assert!(svc.contains("ExecStart=\"/Users/me/bin/refresher\" refresh --background"));
        assert!(timer.contains("OnCalendar=*-*-* 09:05:00") && timer.contains("Persistent=true"));
        let (_, timer) = systemd_units(&spec(Trigger::Every { minutes: 30 }));
        assert!(timer.contains("OnUnitActiveSec=30min"));
        let a = schtasks_create_args(&spec(Trigger::Every { minutes: 30 }));
        assert!(a.windows(4).any(|w| w == ["/SC", "MINUTE", "/MO", "30"]));
        let a = schtasks_create_args(&spec(Trigger::Daily { hour: 9, minute: 5 }));
        assert!(a.contains(&"09:05".to_string()));
    }

    #[test]
    fn launchctl_print_parsing() {
        let out = "gui/501/x = {\n\tactive count = 1\n\tstate = running\n\truns = 3\n\tpid = 44321\n\tlast exit code = 0\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        let i = parse_launchctl_print(out);
        assert!(i.loaded && i.running);
        assert_eq!(i.runs, Some(3));
        assert_eq!(i.last_exit, Some(0));
        let i = parse_launchctl_print("x = {\n\tstate = not running\n\tlast exit code = (never exited)\n}\n");
        assert!(!i.running);
        assert_eq!(i.last_exit, None);
    }

    #[test]
    fn times_and_intervals() {
        assert_eq!(parse_time("07:30").unwrap(), (7, 30));
        assert!(parse_time("24:00").is_err());
        assert_eq!(parse_every("30m").unwrap(), 30);
        assert_eq!(parse_every("45").unwrap(), 45);
        assert_eq!(parse_every("2h").unwrap(), 120);
        assert_eq!(parse_every("1h30m").unwrap(), 90);
        assert!(parse_every("1m").is_err());
        assert!(parse_every("abc").is_err());
        assert_eq!(Trigger::Every { minutes: 30 }.to_string(), "every 30 min");
        assert_eq!(Trigger::Every { minutes: 120 }.to_string(), "every 2 h");
    }

    #[test]
    fn interval_parser_rejects_overflow_and_garbage() {
        assert!(parse_every("100000000h").is_err(), "no panic, no wrap-around");
        assert!(parse_every("71582789h").is_err());
        assert_eq!(parse_every("24h").unwrap(), 1440);
        assert!(parse_every("1441").is_err());
        assert_eq!(parse_every(" 1h 30m ").unwrap(), 90);
        for bad in ["h", "30x", "", "4m"] {
            assert!(parse_every(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn schtasks_daily_for_24h_and_custom_home() {
        let a = schtasks_create_args(&spec(Trigger::Every { minutes: 1440 }));
        assert!(a.windows(2).any(|w| w == ["/SC", "DAILY"]), "{a:?}");
        assert!(!a.contains(&"/MO".to_string()));
        let mut sp = spec(Trigger::Every { minutes: 30 });
        sp.exe = "C:\\Program Files\\refresher.exe".into();
        sp.refresher_home = Some("D:\\cfg".into());
        let a = schtasks_create_args(&sp);
        let tr = &a[a.iter().position(|x| x == "/TR").unwrap() + 1];
        assert!(
            tr.starts_with("cmd /c \"set \"IOS_REFRESHER_HOME=D:\\cfg\" && \"C:\\Program Files\\refresher.exe\" refresh --background\""),
            "{tr}"
        );
    }

    #[test]
    fn plist_escapes_paths_and_carries_custom_home() {
        let mut sp = spec(Trigger::Every { minutes: 45 });
        sp.exe = "/Users/me/A & B <x>/\"refresher\"".into();
        sp.refresher_home = Some("/tmp/home & co".into());
        let d = parsed(&launchd_plist(&sp));
        let args: Vec<_> = d
            .get("ProgramArguments")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_string())
            .collect();
        assert_eq!(args[0], "/Users/me/A & B <x>/\"refresher\"");
        let env = d.get("EnvironmentVariables").unwrap().as_dictionary().unwrap();
        assert_eq!(env.get("IOS_REFRESHER_HOME").unwrap().as_string(), Some("/tmp/home & co"));
    }

    #[test]
    fn systemd_escapes_specials() {
        let mut sp = spec(Trigger::Every { minutes: 30 });
        sp.exe = "/opt/my $app/100%/re\"fresher".into();
        let (svc, _) = systemd_units(&sp);
        assert!(
            svc.contains(r#"ExecStart="/opt/my $$app/100%%/re\"fresher" refresh --background"#),
            "{svc}"
        );
        assert_eq!(systemd_dir_in(Path::new("/h"), None), PathBuf::from("/h/.config/systemd/user"));
        assert_eq!(systemd_dir_in(Path::new("/h"), Some("/x".into())), PathBuf::from("/x/systemd/user"));
    }

    #[test]
    fn installed_trigger_reads_back_what_was_written() {
        let t = tempfile::tempdir().unwrap();
        let agents = t.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        for trig in [Trigger::Every { minutes: 45 }, Trigger::Daily { hour: 9, minute: 5 }] {
            std::fs::write(launch_agent_path(t.path()), launchd_plist(&spec(trig))).unwrap();
            assert_eq!(installed_trigger(t.path()), Some(trig));
        }
    }

    #[test]
    fn install_binary_copies_once_and_replaces() {
        let t = tempfile::tempdir().unwrap();
        let paths = crate::paths::Paths::at(t.path().join("home"));
        let src = t.path().join("refresher");
        std::fs::write(&src, "v1").unwrap();
        let dest = install_binary(&src, &paths).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "v1");
        std::fs::write(&src, "v2").unwrap();
        install_binary(&src, &paths).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "v2");
        assert_eq!(install_binary(&dest, &paths).unwrap(), dest, "copying onto itself is a no-op");
    }
}
