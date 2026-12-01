//! Package a built `.app` as `Payload/<App>.app` inside a `.ipa`, the format
//! Sideloadly and the Windows/Linux installer take. They re-sign it, so the
//! signature inside doesn't matter.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Write `<dest>/<name>.ipa` (replacing any previous one) and copy it into
/// each of `also_to`. Returns the main `.ipa` path.
pub fn export_ipa(app_path: &Path, name: &str, dest: &Path, also_to: &[PathBuf]) -> Result<PathBuf> {
    if !cfg!(target_os = "macos") {
        bail!("IPA export runs on the macOS build machine");
    }
    std::fs::create_dir_all(dest)?;
    let staging = dest.join(format!(".staging-{name}"));
    let _ = std::fs::remove_dir_all(&staging);
    let payload = staging.join("Payload");
    std::fs::create_dir_all(&payload)?;
    let app_name = app_path.file_name().context("app path has no file name")?;

    ditto(&[app_path.as_os_str(), payload.join(app_name).as_os_str()])?;
    let tmp_ipa = dest.join(format!(".{name}.ipa.tmp"));
    let _ = std::fs::remove_file(&tmp_ipa);
    ditto(&[
        "-c".as_ref(),
        "-k".as_ref(),
        "--keepParent".as_ref(),
        payload.as_os_str(),
        tmp_ipa.as_os_str(),
    ])?;
    let _ = std::fs::remove_dir_all(&staging);

    let ipa = dest.join(format!("{name}.ipa"));
    std::fs::rename(&tmp_ipa, &ipa)?;
    for dir in also_to {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let target = dir.join(format!("{name}.ipa"));
        std::fs::copy(&ipa, &target).with_context(|| format!("copying to {}", target.display()))?;
    }
    Ok(ipa)
}

fn ditto(args: &[&std::ffi::OsStr]) -> Result<()> {
    let out = Command::new("ditto").args(args).output().context("running ditto")?;
    if !out.status.success() {
        bail!("ditto failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn ipa_has_payload_root() {
        let t = tempfile::tempdir().unwrap();
        let app = t.path().join("Demo.app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("Info.plist"), "x").unwrap();
        let drop = t.path().join("drop");
        let ipa = export_ipa(&app, "demo", &t.path().join("out"), std::slice::from_ref(&drop)).unwrap();
        assert!(drop.join("demo.ipa").is_file());
        let list = Command::new("unzip").arg("-l").arg(&ipa).output().unwrap();
        let list = String::from_utf8_lossy(&list.stdout);
        assert!(list.contains("Payload/Demo.app/Info.plist"), "{list}");
    }
}
