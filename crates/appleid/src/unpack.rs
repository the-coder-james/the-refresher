//! Unpack an `.ipa` safely before handing the `.app` to isideload.
//!
//! isideload 0.5 unpacks IPAs itself with `zip` 8.x into a predictable temp
//! folder; that version is affected by several path-traversal / symlink /
//! permission advisories (e.g. GHSA-hjqx-j4rw-g7xv, RUSTSEC-2026-0546). An IPA
//! is untrusted input, so we unpack it with a fixed `zip` into a private,
//! randomly named temp dir, refuse anything that could land outside it, drop
//! setuid/setgid bits, and pass isideload the resulting `.app` folder (which
//! it signs in place without re-extracting).

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

/// Refuse archives that would unpack to more than this (zip bombs).
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 500_000;

/// An unpacked IPA. The temp dir (and everything in it) is removed on drop.
pub struct Unpacked {
    _dir: tempfile::TempDir,
    pub app: PathBuf,
}

pub fn unpack_ipa(ipa: &Path) -> Result<Unpacked> {
    let dir = tempfile::Builder::new()
        .prefix("refresher-ipa-")
        .tempdir()
        .context("creating a temp dir")?;
    let app = extract_into(ipa, dir.path())?;
    Ok(Unpacked { _dir: dir, app })
}

/// Extract `ipa` into `dest` (an empty directory) and return `Payload/<X>.app`.
pub fn extract_into(ipa: &Path, dest: &Path) -> Result<PathBuf> {
    let file = File::open(ipa).with_context(|| format!("opening {}", ipa.display()))?;
    let mut zip = zip::ZipArchive::new(file).with_context(|| format!("{} isn't a valid .ipa (zip)", ipa.display()))?;
    if zip.len() > MAX_ENTRIES {
        bail!("the .ipa has too many entries ({})", zip.len());
    }
    let mut total: u64 = 0;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let raw = entry.name().map(|n| n.into_owned()).unwrap_or_else(|_| format!("entry #{i}"));
        // Rejects absolute paths, `..` and other escapes.
        let rel = entry.enclosed_name().ok_or_else(|| anyhow!("unsafe path in .ipa: {raw:?}"))?;
        let out = dest.join(&rel);

        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if entry.is_symlink() {
            let mut target = String::new();
            entry.read_to_string(&mut target)?;
            if !symlink_stays_inside(&rel, Path::new(&target)) {
                bail!("unsafe symlink in .ipa: {raw} -> {target}");
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &out).with_context(|| format!("creating symlink {}", out.display()))?;
            #[cfg(not(unix))]
            bail!("the .ipa contains a symlink ({raw}), which isn't supported on this OS");
            #[cfg(unix)]
            continue;
        }
        total = total.saturating_add(entry.size());
        if total > MAX_TOTAL_BYTES {
            bail!("the .ipa unpacks to more than {} GB", MAX_TOTAL_BYTES >> 30);
        }
        // create_new: never write through something an earlier entry created.
        let mut f = File::options()
            .write(true)
            .create_new(true)
            .open(&out)
            .with_context(|| format!("writing {}", out.display()))?;
        let copied = std::io::copy(&mut (&mut entry).take(MAX_TOTAL_BYTES), &mut f)?;
        if copied != entry.size() {
            bail!("size mismatch unpacking {raw}");
        }
        f.flush()?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            // Keep rwx bits only: no setuid / setgid / sticky.
            f.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    find_app(&dest.join("Payload"))
}

/// A symlink at `link` (relative to the archive root) pointing to `target`
/// must resolve inside the archive root.
fn symlink_stays_inside(link: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth: i64 = link.parent().map(|p| p.components().count() as i64).unwrap_or(0);
    for c in target.components() {
        match c {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

fn find_app(payload: &Path) -> Result<PathBuf> {
    let apps: Vec<PathBuf> = std::fs::read_dir(payload)
        .with_context(|| "the .ipa has no Payload folder")?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "app"))
        .collect();
    match apps.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("the .ipa has no Payload/*.app"),
        _ => bail!("the .ipa has more than one Payload/*.app"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn make_ipa(build: impl FnOnce(&mut zip::ZipWriter<File>)) -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("test.ipa");
        let mut w = zip::ZipWriter::new(File::create(&path).unwrap());
        build(&mut w);
        w.finish().unwrap();
        (t, path)
    }

    fn file(w: &mut zip::ZipWriter<File>, name: &str, body: &[u8], mode: u32) {
        w.start_file(name, SimpleFileOptions::default().unix_permissions(mode)).unwrap();
        w.write_all(body).unwrap();
    }

    #[test]
    fn unpacks_a_normal_ipa() {
        let (_t, ipa) = make_ipa(|w| {
            w.add_directory("Payload/Demo.app/", SimpleFileOptions::default()).unwrap();
            file(w, "Payload/Demo.app/Info.plist", b"plist", 0o644);
            file(w, "Payload/Demo.app/Demo", b"bin", 0o755);
            w.add_symlink("Payload/Demo.app/Current", "Demo", SimpleFileOptions::default())
                .unwrap();
        });
        let u = unpack_ipa(&ipa).unwrap();
        assert!(u.app.ends_with("Payload/Demo.app"));
        assert_eq!(std::fs::read(u.app.join("Info.plist")).unwrap(), b"plist");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(u.app.join("Demo")).unwrap().permissions().mode() & 0o777, 0o755);
            assert_eq!(std::fs::read_link(u.app.join("Current")).unwrap(), PathBuf::from("Demo"));
        }
        let dir = u.app.parent().unwrap().parent().unwrap().to_path_buf();
        drop(u);
        assert!(!dir.exists(), "temp dir removed on drop");
    }

    #[test]
    fn refuses_path_traversal() {
        for evil in ["../evil.txt", "Payload/../../evil.txt", "/abs/evil.txt"] {
            let (t, ipa) = make_ipa(|w| file(w, evil, b"x", 0o644));
            assert!(unpack_ipa(&ipa).is_err(), "{evil} accepted");
            assert!(!t.path().parent().unwrap().join("evil.txt").exists());
        }
    }

    #[test]
    fn refuses_symlinks_pointing_outside() {
        for target in ["../../../../etc", "/etc/passwd", "../../.."] {
            let (_t, ipa) = make_ipa(|w| {
                w.add_symlink("Payload/Demo.app/link", target, SimpleFileOptions::default())
                    .unwrap();
            });
            let err = unpack_ipa(&ipa).err().unwrap().to_string();
            assert!(err.contains("unsafe symlink"), "{target}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn strips_setuid_bits() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, ipa) = make_ipa(|w| file(w, "Payload/Demo.app/Demo", b"bin", 0o4755));
        let u = unpack_ipa(&ipa).unwrap();
        assert_eq!(std::fs::metadata(u.app.join("Demo")).unwrap().permissions().mode() & 0o7777, 0o755);
    }

    #[test]
    fn needs_exactly_one_app() {
        let (_t, ipa) = make_ipa(|w| file(w, "Payload/readme.txt", b"x", 0o644));
        assert!(unpack_ipa(&ipa).err().unwrap().to_string().contains("no Payload/*.app"));
        let t = tempfile::tempdir().unwrap();
        let not_zip = t.path().join("x.ipa");
        std::fs::write(&not_zip, "not a zip").unwrap();
        assert!(unpack_ipa(&not_zip).is_err());
    }

    #[test]
    fn symlink_containment_rules() {
        assert!(symlink_stays_inside(Path::new("a/b/link"), Path::new("../c")));
        assert!(symlink_stays_inside(Path::new("a/link"), Path::new("./x/y")));
        assert!(!symlink_stays_inside(Path::new("a/link"), Path::new("../../x")));
        assert!(!symlink_stays_inside(Path::new("link"), Path::new("/x")));
    }
}
