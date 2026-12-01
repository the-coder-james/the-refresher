//! `xcrun devicectl` (Xcode 15+). Results are read from its JSON output, not
//! the human-readable table.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::{Device, InstalledApp};

fn run_json(args: &[&str]) -> Result<Value> {
    let tmp = std::env::temp_dir().join(format!("refresher-devicectl-{}-{}.json", std::process::id(), nanos()));
    let out = Command::new("xcrun")
        .arg("devicectl")
        .args(args)
        .args(["--quiet", "--json-output"])
        .arg(&tmp)
        .output()
        .context("running xcrun devicectl (is Xcode installed?)")?;
    let json = std::fs::read_to_string(&tmp).ok();
    let _ = std::fs::remove_file(&tmp);
    if !out.status.success() {
        let detail = json
            .as_deref()
            .and_then(|j| serde_json::from_str::<Value>(j).ok())
            .and_then(|v| error_text(&v))
            .unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).trim().to_string());
        bail!("devicectl {} failed: {detail}", args.first().copied().unwrap_or_default());
    }
    Ok(serde_json::from_str(&json.unwrap_or_default())?)
}

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn error_text(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    let ui = e.pointer("/userInfo/NSLocalizedDescription/string").and_then(Value::as_str);
    let under = e
        .pointer("/userInfo/NSUnderlyingError/error/userInfo/NSLocalizedDescription/string")
        .and_then(Value::as_str);
    let mut s = ui.unwrap_or("unknown error").to_string();
    if let Some(u) = under {
        s.push_str(&format!(" ({u})"));
    }
    Some(s)
}

pub fn list() -> Result<Vec<Device>> {
    let v = run_json(&["list", "devices"])?;
    Ok(parse_devices(&v))
}

pub fn parse_devices(v: &Value) -> Vec<Device> {
    let s = |d: &Value, p: &str| d.pointer(p).and_then(Value::as_str).map(str::to_string);
    v.pointer("/result/devices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|d| s(d, "/hardwareProperties/reality").as_deref() == Some("physical"))
        .filter(|d| s(d, "/hardwareProperties/platform").as_deref() == Some("iOS"))
        .map(|d| Device {
            udid: s(d, "/hardwareProperties/udid").unwrap_or_default(),
            name: s(d, "/deviceProperties/name").unwrap_or_else(|| "?".into()),
            model: s(d, "/hardwareProperties/marketingName").unwrap_or_default(),
            os_version: s(d, "/deviceProperties/osVersionNumber").unwrap_or_default(),
            transport: s(d, "/connectionProperties/transportType"),
            paired: s(d, "/connectionProperties/pairingState").as_deref() == Some("paired"),
            developer_mode: s(d, "/deviceProperties/developerModeStatus").unwrap_or_else(|| "unknown".into()),
        })
        .collect()
}

/// Install (or upgrade in place) an app bundle. Never uninstalls first:
/// the phone holds the only copy of the app's data.
pub fn install(udid: &str, app: &Path) -> Result<()> {
    let app_s = app.to_string_lossy();
    run_json(&["device", "install", "app", "--device", udid, &app_s]).map_err(|e| {
        e.context(
            "install refused. If a copy signed by a different team (e.g. a Sideloadly install under \
             another Apple ID) is on the phone, iOS won't upgrade it in place. Do NOT delete it until \
             its data is backed up — the phone holds the only copy.",
        )
    })?;
    Ok(())
}

pub fn launch(udid: &str, bundle_id: &str) -> Result<()> {
    run_json(&["device", "process", "launch", "--device", udid, bundle_id])?;
    Ok(())
}

pub fn installed_apps(udid: &str) -> Result<Vec<InstalledApp>> {
    let v = run_json(&["device", "info", "apps", "--device", udid])?;
    let s = |a: &Value, k: &str| a.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    Ok(v.pointer("/result/apps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a.get("builtByDeveloper").and_then(Value::as_bool).unwrap_or(false))
        .map(|a| InstalledApp {
            bundle_id: s(a, "bundleIdentifier"),
            name: s(a, "name"),
            version: s(a, "version"),
            build: s(a, "bundleVersion"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_physical_ios_only() {
        let v: Value = serde_json::from_str(
            r#"{"result":{"devices":[
              {"hardwareProperties":{"udid":"SIM","reality":"simulated","platform":"iOS"}},
              {"hardwareProperties":{"udid":"00008140-000000000000001E","reality":"physical","platform":"iOS","marketingName":"iPhone 16 Pro"},
               "deviceProperties":{"name":"Test iPhone","developerModeStatus":"enabled","osVersionNumber":"27.2"},
               "connectionProperties":{"transportType":"localNetwork","pairingState":"paired","tunnelState":"disconnected"}},
              {"hardwareProperties":{"udid":"OLD","reality":"physical","platform":"iOS"},
               "deviceProperties":{"name":"old phone"},
               "connectionProperties":{"pairingState":"paired"}}
            ]}}"#,
        )
        .unwrap();
        let ds = parse_devices(&v);
        assert_eq!(ds.len(), 2);
        assert_eq!(ds[0].name, "Test iPhone");
        assert_eq!(ds[0].transport_label(), "Wi-Fi");
        assert!(ds[0].reachable() && ds[0].paired);
        assert!(!ds[1].reachable());
    }

    #[test]
    fn malformed_and_error_json() {
        assert!(parse_devices(&serde_json::json!({})).is_empty());
        assert!(parse_devices(&serde_json::json!({"result":{"devices":"nope"}})).is_empty());
        let d = parse_devices(
            &serde_json::json!({"result":{"devices":[{"hardwareProperties":{"udid":"X","reality":"physical","platform":"iOS"}}]}}),
        );
        assert_eq!((d[0].name.as_str(), d[0].developer_mode.as_str()), ("?", "unknown"));
        let e = serde_json::json!({"error":{"userInfo":{
            "NSLocalizedDescription":{"string":"Install failed"},
            "NSUnderlyingError":{"error":{"userInfo":{"NSLocalizedDescription":{"string":"different team"}}}}}}});
        assert_eq!(error_text(&e).unwrap(), "Install failed (different team)");
        assert!(error_text(&serde_json::json!({"result":{}})).is_none());
    }
}
