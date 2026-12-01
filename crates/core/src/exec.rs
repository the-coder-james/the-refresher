//! Run recipe steps in a predictable shell.
//!
//! Each step is one `zsh -c` invocation (bash, then sh as fallbacks) that
//! doesn't read your interactive profile. That keeps a manual run and a
//! scheduled run identical: PATH comes from `global.extra_path`, Xcode from
//! `DEVELOPER_DIR`, Node from the app's `.nvmrc` via nvm, and secrets from
//! the app's own `env_script`.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::util::{sh_quote, sh_quote_path};

/// Lines of output kept to explain a failed step.
const TAIL_LINES: usize = 40;

#[derive(Debug, Clone, Default)]
pub struct StepEnv {
    pub cwd: PathBuf,
    pub extra_path: Vec<String>,
    pub developer_dir: Option<PathBuf>,
    pub env_script: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Stop the step (and everything it started) after this long.
    pub timeout: Option<Duration>,
}

impl StepEnv {
    fn uses_nvm(&self) -> bool {
        self.cwd.join(".nvmrc").is_file() || self.cwd.join(".node-version").is_file()
    }

    /// The full script for one step, as handed to the shell.
    pub fn render(&self, command: &str) -> String {
        self.render_with(command, false)
    }

    /// What `--dry-run` prints: the same script with `env` values hidden,
    /// since people put tokens there.
    pub fn render_redacted(&self, command: &str) -> String {
        self.render_with(command, true)
    }

    fn render_with(&self, command: &str, redact: bool) -> String {
        let mut s = String::from("set -e\nset -o pipefail\n");
        if !self.extra_path.is_empty() {
            let joined = self.extra_path.join(":");
            s.push_str(&format!("export PATH={}:\"$PATH\"\n", sh_quote(&joined)));
        }
        s.push_str("export LANG=\"${LANG:-en_US.UTF-8}\" LC_ALL=\"${LC_ALL:-en_US.UTF-8}\"\n");
        if let Some(dir) = &self.developer_dir {
            s.push_str(&format!("export DEVELOPER_DIR={}\n", sh_quote_path(dir)));
        }
        for (k, v) in &self.env {
            // Keys are validated when the config loads; never splice anything
            // that isn't a plain variable name into the script.
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !k.starts_with(|c: char| c.is_ascii_digit()) {
                let v = if redact { "<redacted>".to_string() } else { sh_quote(v) };
                s.push_str(&format!("export {k}={v}\n"));
            }
        }
        s.push_str(&format!("cd {}\n", sh_quote_path(&self.cwd)));
        if self.uses_nvm() {
            let file = if self.cwd.join(".nvmrc").is_file() {
                ".nvmrc"
            } else {
                ".node-version"
            };
            s.push_str(&format!(
                "export NVM_DIR=\"${{NVM_DIR:-$HOME/.nvm}}\"\n\
                 if [ ! -s \"$NVM_DIR/nvm.sh\" ]; then echo \"error: {file} found but nvm is not installed at $NVM_DIR\" >&2; exit 1; fi\n\
                 . \"$NVM_DIR/nvm.sh\" --no-use\n\
                 nvm use --silent \"$(cat {file})\" || {{ echo \"error: Node $(cat {file}) is not installed — run: nvm install $(cat {file})\" >&2; exit 1; }}\n"
            ));
        }
        if let Some(script) = &self.env_script {
            s.push_str(&format!(". {}\n", sh_quote(&format!("./{}", script.trim_start_matches("./")))));
        }
        s.push_str(command);
        s.push('\n');
        s
    }
}

/// Run `command` under `env`, feeding every output line (stdout and stderr
/// merged) to `on_line`. On failure the error carries the last lines of output.
pub fn run(env: &StepEnv, command: &str, on_line: &mut dyn FnMut(&str)) -> Result<()> {
    if !cfg!(unix) {
        bail!("build steps run under a POSIX shell, so they need macOS (or Linux)");
    }
    let script = env.render(command);
    let (shell, flag) = shell();
    let mut cmd = Command::new(&shell);
    cmd.arg(flag)
        .arg(format!("{{\n{script}}} 2>&1"))
        .current_dir(&env.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    // Own process group, so a timeout can stop xcodebuild and everything it
    // spawned, not just the shell.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().with_context(|| format!("starting {}", shell.display()))?;
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(limit) = env.timeout.filter(|d| !d.is_zero()) {
        let (pid, flag) = (child.id(), timed_out.clone());
        std::thread::spawn(move || {
            if done_rx.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                kill_group(pid, "TERM");
                if done_rx.recv_timeout(Duration::from_secs(10)).is_err() {
                    kill_group(pid, "KILL");
                }
            }
        });
    }

    let mut tail: VecDeque<String> = VecDeque::with_capacity(TAIL_LINES);
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        on_line(line);
        if tail.len() == TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line.to_string());
    }
    let status = child.wait()?;
    let _ = done_tx.send(());
    if timed_out.load(std::sync::atomic::Ordering::SeqCst) {
        let mins = env.timeout.map(|d| d.as_secs() / 60).unwrap_or(0);
        bail!(
            "`{}` was stopped after {mins} min (step_timeout_minutes) — it looked hung\n--- last output ---\n{}",
            first_line(command),
            tail.into_iter().collect::<Vec<_>>().join("\n")
        );
    }
    if !status.success() {
        let tail: Vec<String> = tail.into_iter().collect();
        bail!(
            "`{}` failed ({status})\n--- last output ---\n{}",
            first_line(command),
            tail.join("\n")
        );
    }
    Ok(())
}

/// Run a plain command (no recipe env) and capture stdout. Used for quick
/// tool queries such as `xcodebuild -version`.
pub fn capture(program: &str, args: &[&str], developer_dir: Option<&Path>) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    if let Some(dir) = developer_dir {
        cmd.env("DEVELOPER_DIR", dir);
    }
    let out = cmd.output().with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        bail!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Signal a whole process group (the step and everything it started).
fn kill_group(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([&format!("-{signal}"), "--", &format!("-{pid}")])
        .status();
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

fn shell() -> (PathBuf, &'static str) {
    for sh in ["/bin/zsh", "/usr/bin/zsh", "/bin/bash", "/usr/bin/bash"] {
        if Path::new(sh).exists() {
            return (PathBuf::from(sh), "-c");
        }
    }
    (PathBuf::from("/bin/sh"), "-c")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn runs_with_env_and_script() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("env.sh"), "GREETING=hello\n").unwrap();
        let env = StepEnv {
            cwd: t.path().to_path_buf(),
            env_script: Some("env.sh".into()),
            env: BTreeMap::from([("WHO".into(), "it's me".into())]),
            ..Default::default()
        };
        let mut lines = vec![];
        run(&env, "echo \"$GREETING $WHO\"; echo err >&2", &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(lines, vec!["hello it's me", "err"]);
    }

    #[test]
    fn failure_carries_tail() {
        let t = tempfile::tempdir().unwrap();
        let env = StepEnv {
            cwd: t.path().to_path_buf(),
            ..Default::default()
        };
        let err = run(&env, "echo before; false; echo after", &mut |_| {}).unwrap_err();
        let msg = format!("{err:#}");
        let tail = msg.split("--- last output ---").nth(1).unwrap();
        assert!(tail.contains("before"), "{msg}");
        assert!(!tail.contains("after"), "{msg}");
    }

    #[test]
    fn render_quotes_and_redacts() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join(".nvmrc"), "24").unwrap();
        let env = StepEnv {
            cwd: t.path().to_path_buf(),
            extra_path: vec!["/opt/homebrew/bin".into(), "/x y/bin".into()],
            developer_dir: Some("/Applications/Xcode.app/Contents/Developer".into()),
            env_script: Some("./scripts/my env.sh".into()),
            env: BTreeMap::from([("TOKEN".into(), "it's secret".into()), ("bad key".into(), "x".into())]),
            ..Default::default()
        };
        let s = env.render("make");
        assert!(s.contains("export PATH='/opt/homebrew/bin:/x y/bin':\"$PATH\""), "{s}");
        assert!(s.contains("export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer"));
        assert!(s.contains(r"export TOKEN='it'\''s secret'"), "{s}");
        assert!(!s.contains("bad key"), "invalid env keys are never spliced in");
        assert!(s.contains(". './scripts/my env.sh'"), "{s}");
        assert!(s.contains("nvm use --silent \"$(cat .nvmrc)\""));
        let r = env.render_redacted("make");
        assert!(r.contains("export TOKEN=<redacted>") && !r.contains("secret"), "{r}");
    }

    #[test]
    fn keeps_only_the_last_lines_of_output() {
        let t = tempfile::tempdir().unwrap();
        let env = StepEnv {
            cwd: t.path().to_path_buf(),
            ..Default::default()
        };
        let err = run(&env, "for i in $(seq 1 100); do echo line$i; done; exit 3", &mut |_| {}).unwrap_err();
        let tail = format!("{err:#}");
        let tail = tail.split("--- last output ---\n").nth(1).unwrap();
        assert_eq!(tail.lines().count(), TAIL_LINES);
        assert!(tail.starts_with("line61") && tail.ends_with("line100"), "{tail}");
    }

    #[test]
    fn invalid_utf8_and_crlf_are_tolerated() {
        let t = tempfile::tempdir().unwrap();
        let env = StepEnv {
            cwd: t.path().to_path_buf(),
            ..Default::default()
        };
        let mut lines = vec![];
        run(&env, "printf 'a\\r\\n\\377b\\n'", &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(lines[0], "a");
        assert!(lines[1].ends_with('b'));
    }

    #[test]
    fn a_hung_step_is_stopped_with_its_children() {
        let t = tempfile::tempdir().unwrap();
        let env = StepEnv {
            cwd: t.path().to_path_buf(),
            timeout: Some(Duration::from_millis(500)),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        // The child `sleep` would keep stdout open if only the shell died.
        let err = run(&env, "echo started; sleep 30 & wait", &mut |_| {}).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
        assert!(format!("{err:#}").contains("was stopped after"), "{err:#}");
    }

    #[test]
    fn capture_reports_stderr_and_passes_developer_dir() {
        let err = capture("sh", &["-c", "echo boom >&2; exit 3"], None).unwrap_err();
        assert!(err.to_string().contains("boom"));
        let out = capture("sh", &["-c", "echo $DEVELOPER_DIR"], Some(Path::new("/dev/null"))).unwrap();
        assert_eq!(out.trim(), "/dev/null");
    }
}
