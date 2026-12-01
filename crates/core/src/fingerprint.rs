//! "Has this app's source changed since the last build?"
//!
//! For git repos: HEAD + the working-tree diff + the contents of untracked
//! (non-ignored) files. Otherwise: path, size and mtime of every file outside
//! the usual build/dependency folders. Either way, the recipe itself is
//! hashed too, so editing a step in `config.toml` forces a rebuild.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::config::AppEntry;

pub fn fingerprint(app: &AppEntry) -> Result<String> {
    let mut h = Sha256::new();
    h.update(serde_json::to_vec(&RecipeKey::from(app))?);
    if app.kind == crate::config::AppKind::Ipa {
        let bytes = std::fs::read(&app.path).with_context(|| format!("reading {}", app.path.display()))?;
        h.update(Sha256::digest(&bytes));
    } else if app.path.join(".git").exists() {
        git_fingerprint(&app.path, &mut h)?;
    } else {
        walk_fingerprint(&app.path, &app.path, &mut h)?;
    }
    Ok(hex::encode(h.finalize()))
}

/// The parts of the recipe that affect the build output.
#[derive(serde::Serialize)]
struct RecipeKey<'a> {
    workspace: &'a Option<std::path::PathBuf>,
    scheme: &'a Option<String>,
    configuration: &'a str,
    env_script: &'a Option<String>,
    build_wrapper: &'a Option<String>,
    prepare: &'a [String],
    env: &'a std::collections::BTreeMap<String, String>,
}

impl<'a> From<&'a AppEntry> for RecipeKey<'a> {
    fn from(a: &'a AppEntry) -> Self {
        Self {
            workspace: &a.workspace,
            scheme: &a.scheme,
            configuration: &a.configuration,
            env_script: &a.env_script,
            build_wrapper: &a.build_wrapper,
            prepare: &a.prepare,
            env: &a.env,
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().context("running git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

fn git_fingerprint(dir: &Path, h: &mut Sha256) -> Result<()> {
    // An unborn branch has no HEAD; that's fine, the diff covers it.
    h.update(git(dir, &["rev-parse", "HEAD"]).unwrap_or_default());
    h.update(git(dir, &["diff", "HEAD", "--no-color", "--no-ext-diff", "--binary"]).unwrap_or_default());
    let untracked = git(dir, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    for rel in untracked.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let rel = String::from_utf8_lossy(rel);
        h.update(rel.as_bytes());
        if let Ok(bytes) = std::fs::read(dir.join(rel.as_ref())) {
            h.update(Sha256::digest(&bytes));
        }
    }
    Ok(())
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "build",
    "Pods",
    "DerivedData",
    ".dart_tool",
    ".expo",
    ".gradle",
    "target",
];

fn walk_fingerprint(root: &Path, dir: &Path, h: &mut Sha256) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        let path = e.path();
        let ft = e.file_type()?;
        if ft.is_dir() {
            if SKIP_DIRS.iter().any(|s| name == *s) {
                continue;
            }
            walk_fingerprint(root, &path, h)?;
        } else if ft.is_file() {
            let md = e.metadata()?;
            let rel = path.strip_prefix(root).unwrap_or(&path);
            h.update(rel.to_string_lossy().as_bytes());
            h.update(md.len().to_le_bytes());
            if let Ok(m) = md.modified() {
                let ns = m.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                h.update(ns.to_le_bytes());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppKind;
    use std::fs;

    fn app(path: &Path) -> AppEntry {
        AppEntry {
            name: "t".into(),
            path: path.to_path_buf(),
            kind: AppKind::Native,
            enabled: true,
            bundle_id: None,
            workspace: None,
            scheme: None,
            configuration: "Release".into(),
            env_script: None,
            build_wrapper: None,
            prepare: vec![],
            env: Default::default(),
        }
    }

    fn sh(dir: &Path, cmd: &str) {
        let ok = Command::new("sh").arg("-c").arg(cmd).current_dir(dir).status().unwrap().success();
        assert!(ok, "{cmd}");
    }

    #[test]
    fn git_changes_are_detected() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        sh(
            d,
            "git init -q && git config user.email t@t && git config user.name t && echo a > f && git add f && git commit -qm init",
        );
        let a = app(d);
        let f0 = fingerprint(&a).unwrap();
        assert_eq!(f0, fingerprint(&a).unwrap(), "stable");

        fs::write(d.join("f"), "b").unwrap();
        let f1 = fingerprint(&a).unwrap();
        assert_ne!(f0, f1, "tracked edit");

        fs::write(d.join("new.txt"), "x").unwrap();
        let f2 = fingerprint(&a).unwrap();
        assert_ne!(f1, f2, "untracked file");

        sh(d, "git add -A && git commit -qm two");
        let f3 = fingerprint(&a).unwrap();
        assert_ne!(f2, f3, "HEAD moved");

        let mut b = a.clone();
        b.prepare.push("echo".into());
        assert_ne!(f3, fingerprint(&b).unwrap(), "recipe edit");
    }

    #[test]
    fn plain_dir_ignores_build_output() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        fs::write(d.join("main.swift"), "x").unwrap();
        let a = app(d);
        let f0 = fingerprint(&a).unwrap();
        fs::create_dir_all(d.join("build")).unwrap();
        fs::write(d.join("build/out"), "y").unwrap();
        assert_eq!(f0, fingerprint(&a).unwrap());
        fs::write(d.join("main.swift"), "xy").unwrap();
        assert_ne!(f0, fingerprint(&a).unwrap());
    }
}
