//! Work out how to build an app from its source directory.
//!
//! Detection only proposes a recipe. `refresher add` prints it, and the user
//! can edit `config.toml` afterwards. The heuristics follow the conventions
//! of the apps this tool was built for (Flutter + `scripts/backend-env.sh`,
//! Expo + `scripts/use-env.sh` / `scripts/with-xcode.sh`) and fall back to
//! plain defaults otherwise.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::config::{AppEntry, AppKind};
use crate::util::slug;

pub fn detect(dir: &Path, name: Option<&str>) -> Result<AppEntry> {
    if dir.is_file() && dir.extension().is_some_and(|e| e.eq_ignore_ascii_case("ipa")) {
        let stem = dir.file_stem().unwrap_or_default().to_string_lossy();
        let mut e = base(name.map(str::to_string).unwrap_or_else(|| slug(&stem)), AppKind::Ipa);
        e.path = dir.to_path_buf();
        return Ok(e);
    }
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let name = name
        .map(str::to_string)
        .unwrap_or_else(|| slug(&dir.file_name().unwrap_or_default().to_string_lossy()));

    let mut entry = if dir.join("pubspec.yaml").is_file() {
        detect_flutter(dir, name)?
    } else if is_expo(dir) {
        detect_expo(dir, name)
    } else if let Some(entry) = detect_native(dir, name.clone()) {
        entry
    } else {
        bail!(
            "{} doesn't look like an iOS app: no pubspec.yaml (Flutter), no Expo app config, \
             and no .xcworkspace/.xcodeproj at the top level or in ios/",
            dir.display()
        );
    };
    entry.path = dir.to_path_buf();
    Ok(entry)
}

fn base(name: String, kind: AppKind) -> AppEntry {
    AppEntry {
        name,
        path: PathBuf::new(),
        kind,
        enabled: true,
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

/// iOS projects directly inside `root` (one level down), skipping hidden
/// folders and anything detection doesn't recognise. Sorted by name.
pub fn scan(root: &Path) -> Result<Vec<AppEntry>> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .map_err(|e| anyhow::anyhow!("can't read {}: {e}", root.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !p.file_name().unwrap_or_default().to_string_lossy().starts_with('.'))
        .collect();
    dirs.sort();
    Ok(dirs.iter().filter_map(|d| detect(d, None).ok()).collect())
}

// ---------------------------------------------------------------- Flutter ---

fn detect_flutter(dir: &Path, name: String) -> Result<AppEntry> {
    if !dir.join("ios").is_dir() {
        bail!(
            "Flutter app at {} has no ios/ folder (run `flutter create --platforms=ios .`)",
            dir.display()
        );
    }
    let mut e = base(name, AppKind::Flutter);
    let ws = first_with_ext(&dir.join("ios"), "xcworkspace").unwrap_or_else(|| PathBuf::from("Runner.xcworkspace"));
    e.scheme = Some(file_stem(&ws));
    e.workspace = Some(Path::new("ios").join(ws));
    e.bundle_id = first_with_ext(&dir.join("ios"), "xcodeproj").and_then(|p| pbxproj_bundle_id(&dir.join("ios").join(p)));

    // A sourced env script whose UPPER_CASE assignments become dart-defines,
    // the same way the app's own device script passes them.
    let mut defines = String::new();
    for candidate in ["scripts/backend-env.sh", "scripts/env.sh", "scripts/dart-defines.sh"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(candidate)) {
            e.env_script = Some(candidate.into());
            for var in assigned_vars(&text) {
                defines.push_str(&format!(" --dart-define={var}=\"${var}\""));
            }
            break;
        }
    }

    if dir.join("ios/Podfile").is_file() {
        e.prepare.push("cd ios && pod install".into());
    }
    let flag = e.configuration.to_lowercase();
    e.prepare.push(format!("flutter build ios --config-only --{flag}{defines}"));
    Ok(e)
}

/// `FOO=` / `export FOO=` assignments (UPPER_CASE only) in a shell script.
fn assigned_vars(script: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in script.lines() {
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((var, _)) = line.split_once('=') else { continue };
        let ok = !var.is_empty()
            && var.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && var.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if ok && !out.iter().any(|v| v == var) {
            out.push(var.to_string());
        }
    }
    out
}

// ------------------------------------------------------------------- Expo ---

fn is_expo(dir: &Path) -> bool {
    let pkg = std::fs::read_to_string(dir.join("package.json")).unwrap_or_default();
    let has_expo_dep = pkg.contains("\"expo\"");
    let has_config = ["app.config.ts", "app.config.js", "app.config.mjs", "app.json"]
        .iter()
        .any(|f| dir.join(f).is_file());
    has_expo_dep && has_config
}

fn detect_expo(dir: &Path, name: String) -> AppEntry {
    let mut e = base(name, AppKind::Expo);
    let pkg = std::fs::read_to_string(dir.join("package.json")).unwrap_or_default();
    let scripts: BTreeMap<String, String> = serde_json::from_str::<serde_json::Value>(&pkg)
        .ok()
        .and_then(|v| v.get("scripts").cloned())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    // ios/ is usually generated (and gitignored); resolve the workspace after
    // prebuild unless one already exists.
    if let Some(ws) = first_with_ext(&dir.join("ios"), "xcworkspace") {
        e.scheme = Some(file_stem(&ws));
        e.workspace = Some(Path::new("ios").join(ws));
    }
    e.bundle_id = expo_bundle_id(dir);

    let pm = if dir.join("yarn.lock").is_file() {
        ("yarn install --frozen-lockfile", "yarn")
    } else if dir.join("pnpm-lock.yaml").is_file() {
        ("pnpm install --frozen-lockfile", "pnpm")
    } else if dir.join("bun.lockb").is_file() || dir.join("bun.lock").is_file() {
        ("bun install --frozen-lockfile", "bun run")
    } else {
        ("npm ci", "npm run")
    };
    e.prepare.push(pm.0.into());
    // `prebuild --clean` deletes ios/ recursively, which fails with ENOTEMPTY
    // when Finder re-creates a .DS_Store mid-delete. When ios/ is generated
    // (gitignored), move it out of the repo in one atomic rename first and
    // delete it from the temp dir best-effort.
    if ios_is_generated(dir) {
        e.prepare.push(CLEAR_IOS.into());
    }
    e.prepare.push(if scripts.contains_key("prebuild:prod") {
        format!("{} prebuild:prod", pm.1)
    } else {
        "npx expo prebuild --platform ios --clean".into()
    });

    // The JS bundle is built inside xcodebuild, so the env wrapper has to
    // wrap the build itself, not only prebuild.
    let mut wrapper = Vec::new();
    if dir.join("scripts/with-xcode.sh").is_file() {
        wrapper.push("bash scripts/with-xcode.sh".to_string());
    }
    if dir.join("scripts/use-env.sh").is_file() {
        wrapper.push("bash scripts/use-env.sh prod".to_string());
    }
    if !wrapper.is_empty() {
        e.build_wrapper = Some(wrapper.join(" "));
    }
    // Prebuild otherwise stops to ask about uncommitted changes.
    e.env.insert("EXPO_NO_GIT_STATUS".into(), "1".into());
    e
}

pub const CLEAR_IOS: &str = "if [ -e ios ]; then t=$(mktemp -d) && mv ios \"$t/ios\" && { rm -rf \"$t\" 2>/dev/null || true; }; fi";

fn ios_is_generated(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".gitignore"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .any(|l| matches!(l, "/ios" | "/ios/" | "ios" | "ios/"))
}

fn expo_bundle_id(dir: &Path) -> Option<String> {
    for f in ["app.config.ts", "app.config.js", "app.config.mjs", "app.json"] {
        let Ok(text) = std::fs::read_to_string(dir.join(f)) else { continue };
        if let Some(id) = quoted_value_after(&text, "bundleIdentifier") {
            return Some(id);
        }
    }
    None
}

/// `key: "value"` / `"key": "value"` → value.
fn quoted_value_after(text: &str, key: &str) -> Option<String> {
    let idx = text.find(key)?;
    let rest = &text[idx + key.len()..];
    // Closing quote of a JSON key, then `:` and whitespace — but not the
    // value's opening quote.
    let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest).trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

// ----------------------------------------------------------------- Native ---

fn detect_native(dir: &Path, name: String) -> Option<AppEntry> {
    for sub in [Path::new(""), Path::new("ios")] {
        let base_dir = dir.join(sub);
        let ws = first_with_ext(&base_dir, "xcworkspace");
        let proj = first_with_ext(&base_dir, "xcodeproj");
        if ws.is_none() && proj.is_none() {
            continue;
        }
        let mut e = base(name, AppKind::Native);
        if base_dir.join("Podfile").is_file() {
            e.prepare.push(if sub.as_os_str().is_empty() {
                "pod install".into()
            } else {
                format!("cd {} && pod install", sub.display())
            });
        }
        let container = ws.clone().or(proj.clone())?;
        e.scheme = Some(file_stem(&container));
        e.workspace = Some(sub.join(&container));
        e.bundle_id = proj.and_then(|p| pbxproj_bundle_id(&base_dir.join(p)));
        return Some(e);
    }
    None
}

// ---------------------------------------------------------------- helpers ---

/// The single (non-hidden) entry with this extension in `dir`, if exactly one;
/// otherwise the first one alphabetically, ignoring `Pods.xcodeproj`.
pub fn first_with_ext(dir: &Path, ext: &str) -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| PathBuf::from(e.file_name()))
        .filter(|p| p.extension().is_some_and(|x| x == ext))
        .filter(|p| p.file_stem().is_some_and(|s| s != "Pods" && !s.to_string_lossy().starts_with('.')))
        .collect();
    found.sort();
    found.into_iter().next()
}

fn file_stem(p: &Path) -> String {
    p.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// First `PRODUCT_BUNDLE_IDENTIFIER` in the project that isn't a test target
/// or unexpanded variable.
pub fn pbxproj_bundle_id(xcodeproj: &Path) -> Option<String> {
    let text = std::fs::read_to_string(xcodeproj.join("project.pbxproj")).ok()?;
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("PRODUCT_BUNDLE_IDENTIFIER = "))
        .map(|v| v.trim_end_matches(';').trim_matches('"').to_string())
        .find(|v| !v.contains("Tests") && !v.contains('$'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    #[test]
    fn flutter_with_backend_env() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        touch(d, "pubspec.yaml", "name: x");
        touch(d, "ios/Podfile", "");
        fs::create_dir_all(d.join("ios/Runner.xcworkspace")).unwrap();
        touch(
            d,
            "ios/Runner.xcodeproj/project.pbxproj",
            "PRODUCT_BUNDLE_IDENTIFIER = com.x.app.RunnerTests;\nPRODUCT_BUNDLE_IDENTIFIER = com.x.app;\n",
        );
        touch(
            d,
            "scripts/backend-env.sh",
            "if [ -z \"$X\" ]; then\n  API_URL=\"http://x\"\n  API_KEY=\"k\"\nfi\n",
        );
        let e = detect(d, Some("mt")).unwrap();
        assert_eq!(e.kind, AppKind::Flutter);
        assert_eq!(e.workspace.as_deref(), Some(Path::new("ios/Runner.xcworkspace")));
        assert_eq!(e.scheme.as_deref(), Some("Runner"));
        assert_eq!(e.bundle_id.as_deref(), Some("com.x.app"));
        assert_eq!(e.env_script.as_deref(), Some("scripts/backend-env.sh"));
        assert_eq!(e.prepare[0], "cd ios && pod install");
        assert_eq!(
            e.prepare[1],
            "flutter build ios --config-only --release --dart-define=API_URL=\"$API_URL\" --dart-define=API_KEY=\"$API_KEY\""
        );
    }

    #[test]
    fn expo_with_env_wrappers() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        touch(
            d,
            "package.json",
            r#"{"dependencies":{"expo":"58"},"scripts":{"prebuild:prod":"x"}}"#,
        );
        touch(d, "app.config.ts", "ios: { bundleIdentifier: \"com.example.myapp\" }");
        touch(d, "yarn.lock", "");
        touch(d, "scripts/use-env.sh", "");
        touch(d, "scripts/with-xcode.sh", "");
        let e = detect(d, None).unwrap();
        assert_eq!(e.kind, AppKind::Expo);
        assert_eq!(e.workspace, None, "resolved after prebuild");
        assert_eq!(e.bundle_id.as_deref(), Some("com.example.myapp"));
        assert_eq!(
            e.prepare,
            vec!["yarn install --frozen-lockfile", "yarn prebuild:prod"],
            "ios/ tracked → not deleted"
        );

        touch(d, ".gitignore", "node_modules\n/ios\n");
        let e = detect(d, None).unwrap();
        assert_eq!(e.prepare, vec!["yarn install --frozen-lockfile", CLEAR_IOS, "yarn prebuild:prod"]);
        assert_eq!(
            e.build_wrapper.as_deref(),
            Some("bash scripts/with-xcode.sh bash scripts/use-env.sh prod")
        );
    }

    #[test]
    fn native_project_in_root() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        touch(d, "Demo.xcodeproj/project.pbxproj", "PRODUCT_BUNDLE_IDENTIFIER = com.demo;\n");
        let e = detect(d, Some("demo")).unwrap();
        assert_eq!(e.kind, AppKind::Native);
        assert_eq!(e.workspace.as_deref(), Some(Path::new("Demo.xcodeproj")));
        assert_eq!(e.scheme.as_deref(), Some("Demo"));
        assert!(e.prepare.is_empty());
    }

    #[test]
    fn ipa_file() {
        let t = tempfile::tempdir().unwrap();
        let ipa = t.path().join("My Cool App.ipa");
        fs::write(&ipa, "zip").unwrap();
        let e = detect(&ipa, None).unwrap();
        assert_eq!(e.kind, AppKind::Ipa);
        assert_eq!(e.name, "my-cool-app");
        assert_eq!(e.path, ipa);
        assert!(e.prepare.is_empty());
    }

    #[test]
    fn scan_finds_only_apps() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        touch(d, "flutterapp/pubspec.yaml", "name: x");
        fs::create_dir_all(d.join("flutterapp/ios")).unwrap();
        touch(d, "notes/readme.md", "x");
        touch(d, ".hidden/App.xcodeproj/project.pbxproj", "");
        touch(d, "swiftapp/App.xcodeproj/project.pbxproj", "");
        let found: Vec<_> = scan(d).unwrap().into_iter().map(|e| (e.name, e.kind)).collect();
        assert_eq!(
            found,
            vec![("flutterapp".into(), AppKind::Flutter), ("swiftapp".into(), AppKind::Native)]
        );
    }

    #[test]
    fn not_an_app() {
        let t = tempfile::tempdir().unwrap();
        assert!(detect(t.path(), None).is_err());
    }

    #[test]
    fn expo_package_managers_and_defaults() {
        for (lock, install) in [
            ("pnpm-lock.yaml", "pnpm install --frozen-lockfile"),
            ("bun.lock", "bun install --frozen-lockfile"),
            ("bun.lockb", "bun install --frozen-lockfile"),
            ("package-lock.json", "npm ci"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let d = t.path();
            touch(d, "package.json", r#"{"dependencies":{"expo":"1"}}"#);
            touch(d, "app.json", r#"{"expo":{"ios":{"bundleIdentifier":"com.example.x"}}}"#);
            touch(d, lock, "");
            let e = detect(d, None).unwrap();
            assert_eq!(e.prepare[0], install, "{lock}");
            assert_eq!(e.prepare.last().unwrap(), "npx expo prebuild --platform ios --clean");
            assert_eq!(e.build_wrapper, None);
            assert_eq!(e.bundle_id.as_deref(), Some("com.example.x"));
            assert_eq!(e.env.get("EXPO_NO_GIT_STATUS").map(String::as_str), Some("1"));
        }
    }

    #[test]
    fn flutter_without_ios_or_extras() {
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), "pubspec.yaml", "name: x");
        assert!(detect(t.path(), None).unwrap_err().to_string().contains("no ios/ folder"));
        std::fs::create_dir_all(t.path().join("ios")).unwrap();
        let e = detect(t.path(), None).unwrap();
        assert_eq!(
            e.prepare,
            vec!["flutter build ios --config-only --release"],
            "no Podfile, no env script"
        );
        assert_eq!(e.env_script, None);
    }

    #[test]
    fn native_in_ios_prefers_workspace_and_ignores_pods() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        touch(d, "ios/Podfile", "");
        std::fs::create_dir_all(d.join("ios/Pods.xcodeproj")).unwrap();
        std::fs::create_dir_all(d.join("ios/App.xcworkspace")).unwrap();
        touch(
            d,
            "ios/App.xcodeproj/project.pbxproj",
            "PRODUCT_BUNDLE_IDENTIFIER = \"$(PRODUCT_NAME)\";\nPRODUCT_BUNDLE_IDENTIFIER = com.example.app;\n",
        );
        let e = detect(d, Some("app")).unwrap();
        assert_eq!(e.workspace.as_deref(), Some(Path::new("ios/App.xcworkspace")));
        assert_eq!(e.prepare, vec!["cd ios && pod install"]);
        assert_eq!(e.bundle_id.as_deref(), Some("com.example.app"), "skips unexpanded variables");
    }

    #[test]
    fn helper_parsers() {
        assert_eq!(
            quoted_value_after(r#""bundleIdentifier": "com.a.b""#, "bundleIdentifier").as_deref(),
            Some("com.a.b")
        );
        assert_eq!(
            quoted_value_after("bundleIdentifier: 'com.a.c'", "bundleIdentifier").as_deref(),
            Some("com.a.c")
        );
        assert_eq!(quoted_value_after("bundleIdentifier com.a.b", "bundleIdentifier"), None, "no colon");
        assert_eq!(
            assigned_vars("export FOO=1\nbar=2\nFOO=3\n1X=4\nAPI_URL=x\n"),
            vec!["FOO", "API_URL"]
        );
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), ".gitignore", "node_modules\n  /ios/  \n");
        assert!(ios_is_generated(t.path()));
        touch(t.path(), ".gitignore", "android/\n");
        assert!(!ios_is_generated(t.path()));
    }
}
