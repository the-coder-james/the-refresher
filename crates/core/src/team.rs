//! Find the signing team: the free "Personal Team" that signing into Xcode
//! with an Apple ID creates. Same sources the apps' own device scripts use.

use anyhow::{Result, bail};
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Team {
    pub id: String,
    pub name: String,
    pub free: bool,
}

/// `configured` is `global.team_id`: an explicit ID wins; `auto` detects.
pub fn resolve(configured: &str) -> Result<Team> {
    let configured = configured.trim();
    if !configured.is_empty() && !configured.eq_ignore_ascii_case("auto") {
        return Ok(Team {
            id: configured.to_string(),
            name: String::new(),
            free: true,
        });
    }
    let mut free = free_teams(&xcode_teams());
    match free.len() {
        1 => return Ok(free.remove(0)),
        n if n > 1 => bail!(
            "several personal teams in Xcode ({}); set global.team_id in config.toml",
            free.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(", ")
        ),
        _ => {}
    }
    let certs = certificate_team_ids();
    match certs.as_slice() {
        [one] => Ok(Team {
            id: one.clone(),
            name: "from Apple Development certificate".into(),
            free: true,
        }),
        [] => bail!(
            "no signing team found — sign in under Xcode → Settings → Accounts with your Apple ID, \
             or set global.team_id in config.toml"
        ),
        many => bail!("several Apple Development certificates ({}); set global.team_id", many.join(", ")),
    }
}

/// The distinct free (personal) teams. The same team can appear under
/// several Apple ID entries, and not necessarily next to each other.
fn free_teams(teams: &[Team]) -> Vec<Team> {
    let mut out: Vec<Team> = vec![];
    for t in teams.iter().filter(|t| t.free) {
        if !out.iter().any(|o| o.id == t.id) {
            out.push(t.clone());
        }
    }
    out
}

/// Teams from Xcode's account store (`defaults export com.apple.dt.Xcode`).
pub fn xcode_teams() -> Vec<Team> {
    if !cfg!(target_os = "macos") {
        return vec![];
    }
    let Ok(out) = std::process::Command::new("defaults")
        .args(["export", "com.apple.dt.Xcode", "-"])
        .output()
    else {
        return vec![];
    };
    let Ok(value) = plist::Value::from_reader(std::io::Cursor::new(out.stdout)) else {
        return vec![];
    };
    let mut teams = vec![];
    if let Some(store) = value.as_dictionary().and_then(|d| d.get("IDEProvisioningTeamByIdentifier")) {
        collect_teams(store, &mut teams);
    }
    teams
}

fn collect_teams(v: &plist::Value, out: &mut Vec<Team>) {
    match v {
        plist::Value::Dictionary(d) => {
            if let Some(id) = d.get("teamID").and_then(|v| v.as_string()) {
                out.push(Team {
                    id: id.to_string(),
                    name: d.get("teamName").and_then(|v| v.as_string()).unwrap_or_default().to_string(),
                    free: d.get("isFreeProvisioningTeam").and_then(|v| v.as_boolean()).unwrap_or(false),
                });
            }
            for v in d.values() {
                collect_teams(v, out);
            }
        }
        plist::Value::Array(a) => a.iter().for_each(|v| collect_teams(v, out)),
        _ => {}
    }
}

/// OUs of the "Apple Development" certificates in the keychain.
pub fn certificate_team_ids() -> Vec<String> {
    if !cfg!(target_os = "macos") {
        return vec![];
    }
    let Ok(out) = std::process::Command::new("security")
        .args(["find-certificate", "-a", "-c", "Apple Development", "-p"])
        .output()
    else {
        return vec![];
    };
    let pems = String::from_utf8_lossy(&out.stdout);
    let mut ids = vec![];
    for pem in pems.split_inclusive("-----END CERTIFICATE-----\n") {
        if !pem.contains("BEGIN CERTIFICATE") {
            continue;
        }
        let Ok(mut child) = std::process::Command::new("openssl")
            .args(["x509", "-noout", "-subject", "-nameopt", "multiline"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            continue;
        };
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(pem.as_bytes());
        }
        let Ok(o) = child.wait_with_output() else { continue };
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some((k, v)) = line.split_once(" = ")
                && k.trim() == "organizationalUnitName"
                && !ids.contains(&v.trim().to_string())
            {
                ids.push(v.trim().to_string());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_team_wins() {
        assert_eq!(resolve("ABCDE12345").unwrap().id, "ABCDE12345");
    }

    #[test]
    fn walks_nested_store() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>acct</key><array><dict>
<key>teamID</key><string>ABCDE12345</string>
<key>teamName</key><string>Me (Personal Team)</string>
<key>isFreeProvisioningTeam</key><true/>
</dict></array></dict></plist>"#;
        let v = plist::Value::from_reader_xml(xml.as_bytes()).unwrap();
        let mut teams = vec![];
        collect_teams(&v, &mut teams);
        assert_eq!(
            teams,
            vec![Team {
                id: "ABCDE12345".into(),
                name: "Me (Personal Team)".into(),
                free: true
            }]
        );
    }

    #[test]
    fn duplicate_personal_teams_count_once() {
        // Regression (CR-09): dedup_by only removed *adjacent* duplicates.
        let t = |id: &str, free: bool| Team {
            id: id.into(),
            name: String::new(),
            free,
        };
        let teams = [t("ABCDE12345", true), t("PAIDTEAM01", false), t("ABCDE12345", true)];
        assert_eq!(free_teams(&teams).len(), 1);
        assert_eq!(resolve(" ABCDE12345 ").unwrap().id, "ABCDE12345", "trimmed");
    }
}
