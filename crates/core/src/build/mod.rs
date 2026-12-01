//! Building and signing from source. macOS only: needs Xcode.

pub mod xcode;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

/// What a build produced.
#[derive(Debug, Clone)]
pub struct Built {
    pub app_path: PathBuf,
    pub bundle_id: String,
    pub display_name: String,
    pub version: String,
    pub build: String,
}

/// Read identity and version from a built `.app`'s Info.plist.
pub fn read_app_info(app_path: &Path) -> Result<Built> {
    let plist_path = app_path.join("Info.plist");
    let v = plist::Value::from_file(&plist_path).with_context(|| format!("reading {}", plist_path.display()))?;
    let d = v.as_dictionary().ok_or_else(|| anyhow!("Info.plist is not a dictionary"))?;
    let s = |k: &str| d.get(k).and_then(|v| v.as_string()).unwrap_or_default().to_string();
    let bundle_id = s("CFBundleIdentifier");
    if bundle_id.is_empty() {
        return Err(anyhow!("{} has no CFBundleIdentifier", plist_path.display()));
    }
    let display = s("CFBundleDisplayName");
    Ok(Built {
        app_path: app_path.to_path_buf(),
        bundle_id,
        display_name: if display.is_empty() { s("CFBundleName") } else { display },
        version: s("CFBundleShortVersionString"),
        build: s("CFBundleVersion"),
    })
}
