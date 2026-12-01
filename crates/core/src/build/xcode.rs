//! xcodebuild with automatic signing against the free personal team — the
//! command line equivalent of Xcode's "Automatically manage signing".

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::AppEntry;
use crate::detect::first_with_ext;
use crate::util::{sh_quote, sh_quote_path};

/// The workspace/project (relative to the app dir) and scheme to build.
/// Expo's workspace only exists after prebuild, so this is resolved at build
/// time when the config leaves it unset.
pub fn resolve_container(app: &AppEntry) -> Result<(PathBuf, String)> {
    let container = match &app.workspace {
        Some(ws) => ws.clone(),
        None => {
            let ios = app.path.join("ios");
            let found = first_with_ext(&ios, "xcworkspace")
                .or_else(|| first_with_ext(&ios, "xcodeproj"))
                .map(|f| PathBuf::from("ios").join(f));
            match found {
                Some(f) => f,
                None => bail!(
                    "no .xcworkspace in {} — the prepare steps should generate it (e.g. expo prebuild)",
                    ios.display()
                ),
            }
        }
    };
    if !app.path.join(&container).exists() {
        bail!("{} not found in {}", container.display(), app.path.display());
    }
    let scheme = app
        .scheme
        .clone()
        .unwrap_or_else(|| container.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    Ok((container, scheme))
}

pub struct XcodebuildArgs<'a> {
    pub container: &'a Path,
    pub scheme: &'a str,
    pub configuration: &'a str,
    pub udid: &'a str,
    pub team_id: &'a str,
    pub derived: &'a Path,
    pub wrapper: Option<&'a str>,
}

/// The shell command for the build step.
///
/// `-allowProvisioningUpdates` lets xcodebuild create or renew the free
/// 7-day profile; `-allowProvisioningDeviceRegistration` adds the phone to
/// the team first, which a personal-team profile needs.
pub fn command(a: &XcodebuildArgs) -> String {
    let kind = if a.container.extension().is_some_and(|e| e == "xcodeproj") {
        "-project"
    } else {
        "-workspace"
    };
    let mut cmd = String::new();
    if let Some(w) = a.wrapper.filter(|w| !w.trim().is_empty()) {
        cmd.push_str(w.trim());
        cmd.push(' ');
    }
    cmd.push_str(&format!(
        "xcodebuild {kind} {} -scheme {} -configuration {} -destination {} -derivedDataPath {} \
         -allowProvisioningUpdates -allowProvisioningDeviceRegistration -quiet \
         DEVELOPMENT_TEAM={} CODE_SIGN_STYLE=Automatic build",
        sh_quote_path(a.container),
        sh_quote(a.scheme),
        sh_quote(a.configuration),
        sh_quote(&format!("id={}", a.udid)),
        sh_quote_path(a.derived),
        sh_quote(a.team_id),
    ));
    cmd
}

/// The `.app` xcodebuild put in DerivedData.
pub fn find_app(derived: &Path, configuration: &str, scheme: &str) -> Result<PathBuf> {
    let products = derived.join("Build/Products").join(format!("{configuration}-iphoneos"));
    let preferred = products.join(format!("{scheme}.app"));
    if preferred.is_dir() {
        return Ok(preferred);
    }
    let mut apps: Vec<PathBuf> = std::fs::read_dir(&products)
        .with_context(|| format!("build produced no {}", products.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .collect();
    apps.sort();
    match apps.len() {
        0 => bail!("no .app in {}", products.display()),
        1 => Ok(apps.remove(0)),
        _ => {
            // Most recently built one.
            apps.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
            Ok(apps.pop().expect("non-empty"))
        }
    }
}

/// `Xcode 27.2` → `27.2`.
pub fn version(developer_dir: Option<&Path>) -> Result<String> {
    let dir = developer_dir.filter(|d| d.exists());
    let out = crate::exec::capture("xcodebuild", &["-version"], dir)?;
    out.lines()
        .find_map(|l| l.strip_prefix("Xcode ").map(|v| v.trim().to_string()))
        .context("could not read the Xcode version")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line() {
        let cmd = command(&XcodebuildArgs {
            container: Path::new("ios/Runner.xcworkspace"),
            scheme: "Runner",
            configuration: "Release",
            udid: "00008140-000000000000001E",
            team_id: "ABCDE12345",
            derived: Path::new("/x/derived dir"),
            wrapper: Some("bash scripts/use-env.sh prod"),
        });
        assert!(cmd.starts_with("bash scripts/use-env.sh prod xcodebuild -workspace ios/Runner.xcworkspace -scheme Runner"));
        assert!(cmd.contains("-destination id=00008140-000000000000001E"));
        assert!(cmd.contains("-derivedDataPath '/x/derived dir'"));
        assert!(cmd.ends_with("DEVELOPMENT_TEAM=ABCDE12345 CODE_SIGN_STYLE=Automatic build"));
    }

    #[test]
    fn project_flag_for_xcodeproj() {
        let cmd = command(&XcodebuildArgs {
            container: Path::new("Demo.xcodeproj"),
            scheme: "Demo",
            configuration: "Release",
            udid: "U",
            team_id: "T",
            derived: Path::new("/d"),
            wrapper: None,
        });
        assert!(cmd.starts_with("xcodebuild -project Demo.xcodeproj"));
    }

    #[test]
    fn finds_the_built_app() {
        let t = tempfile::tempdir().unwrap();
        let products = t.path().join("Build/Products/Release-iphoneos");
        assert!(find_app(t.path(), "Release", "Demo").is_err(), "no products dir");
        std::fs::create_dir_all(products.join("Other.app")).unwrap();
        assert!(
            find_app(t.path(), "Release", "Demo").unwrap().ends_with("Other.app"),
            "the only app"
        );
        std::fs::create_dir_all(products.join("Demo.app")).unwrap();
        assert!(
            find_app(t.path(), "Release", "Demo").unwrap().ends_with("Demo.app"),
            "the scheme's app wins"
        );
    }

    #[test]
    fn resolves_generated_workspace() {
        use crate::config::{AppEntry, AppKind};
        let t = tempfile::tempdir().unwrap();
        let mut a = AppEntry {
            name: "a".into(),
            path: t.path().to_path_buf(),
            kind: AppKind::Expo,
            enabled: true,
            bundle_id: None,
            workspace: None,
            scheme: None,
            configuration: "Release".into(),
            env_script: None,
            build_wrapper: None,
            prepare: vec![],
            env: Default::default(),
        };
        assert!(resolve_container(&a).is_err(), "not generated yet");
        std::fs::create_dir_all(t.path().join("ios/MyApp.xcworkspace")).unwrap();
        std::fs::create_dir_all(t.path().join("ios/MyApp.xcodeproj")).unwrap();
        let (c, scheme) = resolve_container(&a).unwrap();
        assert_eq!((c, scheme.as_str()), (PathBuf::from("ios/MyApp.xcworkspace"), "MyApp"));
        a.workspace = Some("ios/Missing.xcworkspace".into());
        assert!(resolve_container(&a).is_err());
    }
}
