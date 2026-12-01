//! Desktop notifications. Best effort: a failure here never fails a refresh.

pub fn send(title: &str, body: &str) {
    if let Err(e) = imp(title, body) {
        eprintln!("note: notification not shown: {e:#}");
    }
}

#[cfg(target_os = "macos")]
fn imp(title: &str, body: &str) -> anyhow::Result<()> {
    // osascript needs no app bundle or entitlement, so it works from a CLI
    // and from a launchd job.
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("display notification \"{}\" with title \"{}\"", esc(body), esc(title));
    let status = std::process::Command::new("osascript").args(["-e", &script]).status()?;
    anyhow::ensure!(status.success(), "osascript exited with {status}");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn imp(title: &str, body: &str) -> anyhow::Result<()> {
    notify_rust::Notification::new().summary(title).body(body).show()?;
    Ok(())
}
