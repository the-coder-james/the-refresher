//! Read `.mobileprovision` files: a CMS (PKCS#7) envelope around an XML
//! plist. The plist is stored unencrypted, so we slice it out rather than
//! verify the signature, which only iOS needs to do. Works on every OS.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub name: String,
    pub uuid: String,
    pub team_id: String,
    /// `TEAMID.com.example.app` (or `TEAMID.*` for wildcard profiles).
    pub application_identifier: String,
    pub created: DateTime<Utc>,
    pub expires: DateTime<Utc>,
    pub devices: Vec<String>,
}

impl Profile {
    pub fn bundle_id(&self) -> &str {
        self.application_identifier
            .split_once('.')
            .map(|(_, b)| b)
            .unwrap_or(&self.application_identifier)
    }
}

pub fn parse_file(path: &Path) -> Result<Profile> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&bytes).with_context(|| format!("parsing {}", path.display()))
}

pub fn parse(bytes: &[u8]) -> Result<Profile> {
    let start = find(bytes, b"<?xml").ok_or_else(|| anyhow!("no embedded plist"))?;
    let end_tag = b"</plist>";
    let end = find(&bytes[start..], end_tag).ok_or_else(|| anyhow!("unterminated plist"))? + start + end_tag.len();
    let value = plist::Value::from_reader_xml(&bytes[start..end])?;
    let dict = value.as_dictionary().ok_or_else(|| anyhow!("profile plist is not a dictionary"))?;

    let string = |k: &str| dict.get(k).and_then(|v| v.as_string()).unwrap_or_default().to_string();
    let date = |k: &str| -> Result<DateTime<Utc>> {
        let d = dict.get(k).and_then(|v| v.as_date()).ok_or_else(|| anyhow!("profile has no {k}"))?;
        Ok(DateTime::<Utc>::from(std::time::SystemTime::from(d)))
    };
    let team_id = dict
        .get("TeamIdentifier")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_string())
        .unwrap_or_default()
        .to_string();
    let entitlements = dict.get("Entitlements").and_then(|v| v.as_dictionary());
    let application_identifier = entitlements
        .and_then(|e| e.get("application-identifier"))
        .and_then(|v| v.as_string())
        .unwrap_or_default()
        .to_string();
    let devices = dict
        .get("ProvisionedDevices")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_string().map(str::to_string)).collect())
        .unwrap_or_default();

    Ok(Profile {
        name: string("Name"),
        uuid: string("UUID"),
        team_id,
        application_identifier,
        created: date("CreationDate")?,
        expires: date("ExpirationDate")?,
        devices,
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Directories where Xcode caches downloaded provisioning profiles (the
/// newer location first).
pub fn xcode_profile_dirs() -> Vec<PathBuf> {
    let Ok(home) = crate::paths::home_dir() else { return vec![] };
    vec![
        home.join("Library/Developer/Xcode/UserData/Provisioning Profiles"),
        home.join("Library/MobileDevice/Provisioning Profiles"),
    ]
}

/// Cached profiles for `bundle_id` under `team_id` that expire before
/// `deadline`. Xcode keeps reusing a cached profile until it lapses, so these
/// are moved aside before a re-sign to make xcodebuild fetch a fresh 7-day one.
pub fn expiring_cached_profiles(team_id: &str, bundle_id: &str, deadline: DateTime<Utc>) -> Vec<(PathBuf, Profile)> {
    let wanted = format!("{team_id}.{bundle_id}");
    let mut out = vec![];
    for dir in xcode_profile_dirs() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.filter_map(|e| e.ok()) {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "mobileprovision") {
                continue;
            }
            if let Ok(p) = parse_file(&path)
                && p.application_identifier == wanted
                && p.expires < deadline
            {
                out.push((path, p));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Name</key><string>iOS Team Provisioning Profile: com.x.app</string>
  <key>UUID</key><string>1234-ABCD</string>
  <key>TeamIdentifier</key><array><string>ABCDE12345</string></array>
  <key>CreationDate</key><date>2026-11-01T10:00:00Z</date>
  <key>ExpirationDate</key><date>2026-11-08T10:00:00Z</date>
  <key>ProvisionedDevices</key><array><string>00008140-000000000000001E</string></array>
  <key>Entitlements</key><dict>
    <key>application-identifier</key><string>ABCDE12345.com.x.app</string>
  </dict>
</dict></plist>"#;

    #[test]
    fn parses_cms_wrapped_plist() {
        // Fake DER noise around the plist, as in a real profile.
        let mut bytes = vec![0x30, 0x82, 0x1f, 0x00, 0x06, 0x09];
        bytes.extend_from_slice(PLIST.as_bytes());
        bytes.extend_from_slice(&[0xa0, 0x82, 0x0b, 0x00]);
        let p = parse(&bytes).unwrap();
        assert_eq!(p.team_id, "ABCDE12345");
        assert_eq!(p.bundle_id(), "com.x.app");
        assert_eq!(p.expires.to_rfc3339(), "2026-11-08T10:00:00+00:00");
        assert_eq!((p.expires - p.created).num_days(), 7);
        assert_eq!(p.devices.len(), 1);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"not a profile").is_err());
    }

    #[test]
    fn edge_cases() {
        let no_exp = PLIST.replace("<key>ExpirationDate</key><date>2026-11-08T10:00:00Z</date>", "");
        assert!(parse(no_exp.as_bytes()).unwrap_err().to_string().contains("ExpirationDate"));
        let wildcard = PLIST.replace("ABCDE12345.com.x.app", "ABCDE12345.*");
        assert_eq!(parse(wildcard.as_bytes()).unwrap().bundle_id(), "*");
        assert!(
            parse(b"<?xml version=\"1.0\"?><plist version=\"1.0\"><array/></plist>").is_err(),
            "not a dict"
        );
    }
}
