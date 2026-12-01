use std::path::Path;

/// Quote a string for a POSIX shell (zsh/bash): wrap in single quotes and
/// escape embedded single quotes.
pub fn sh_quote(s: &str) -> String {
    // A leading '=' or '~' would be expanded by zsh (EQUALS / tilde
    // expansion) even without other special characters.
    if !s.is_empty() && !s.starts_with(['=', '~']) && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub fn sh_quote_path(p: &Path) -> String {
    sh_quote(&p.to_string_lossy())
}

/// Escape text for an XML/plist string.
pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Quote a value for a systemd unit line (`ExecStart=`, `Environment=`):
/// double quotes with `\`, `"` escaped; `%` and `$` doubled so systemd
/// doesn't treat them as specifiers / variables.
pub fn systemd_quote(s: &str) -> String {
    let inner = s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$");
    format!("\"{inner}\"")
}

/// Quote a path for a Desktop Entry `Exec=` key: double quotes with `"`,
/// `` ` ``, `$` and `\` escaped, and `%` doubled (freedesktop spec).
pub fn desktop_exec_quote(s: &str) -> String {
    let mut inner = String::new();
    for c in s.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                inner.push('\\');
                inner.push(c);
            }
            '%' => inner.push_str("%%"),
            _ => inner.push(c),
        }
    }
    format!("\"{inner}\"")
}

/// Human countdown such as `6d 23h`, `5h 12m` or `expired 2d ago`.
pub fn countdown(until: chrono::DateTime<chrono::Utc>) -> String {
    let now = chrono::Utc::now();
    let secs = (until - now).num_seconds();
    let fmt = |s: i64| {
        let (d, h, m) = (s / 86_400, (s % 86_400) / 3600, (s % 3600) / 60);
        if d > 0 {
            format!("{d}d {h}h")
        } else if h > 0 {
            format!("{h}h {m}m")
        } else {
            format!("{m}m")
        }
    };
    if secs >= 0 {
        fmt(secs)
    } else {
        format!("expired {} ago", fmt(-secs))
    }
}

/// `expires in 6d 23h` or `expired 2d ago`.
pub fn expiry_phrase(until: chrono::DateTime<chrono::Utc>) -> String {
    let c = countdown(until);
    if c.starts_with("expired") { c } else { format!("expires in {c}") }
}

/// Name used for an app when the user does not give one: the directory name,
/// lower-cased, with anything unusual replaced by `-`.
pub fn slug(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("Runner"), "Runner");
        assert_eq!(sh_quote("id=ABC-123"), "id=ABC-123");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("$HOME"), "'$HOME'");
        assert_eq!(sh_quote("=ls"), "'=ls'", "zsh EQUALS expansion");
        assert_eq!(sh_quote("~/x"), "'~/x'");
        assert_eq!(sh_quote("a=b"), "a=b");
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My Cool App"), "my-cool-app");
        assert_eq!(slug("my-cool-app"), "my-cool-app");
    }
}

#[cfg(all(test, unix))]
mod shell_round_trip {
    use super::*;

    /// Every value survives a round trip through the real shells.
    #[test]
    fn quoted_values_round_trip_through_zsh_and_sh() {
        let values = [
            "plain",
            "it's",
            "a \"b\"",
            "$HOME",
            "back\\slash",
            "new\nline",
            "ünïcødé",
            "",
            "=ls",
            "~/x",
            "*",
            "a;b|c&d",
        ];
        for sh in ["/bin/zsh", "/bin/sh"] {
            if !Path::new(sh).exists() {
                continue;
            }
            for v in values {
                let out = std::process::Command::new(sh)
                    .arg("-c")
                    .arg(format!("printf %s {}", sh_quote(v)))
                    .output()
                    .unwrap();
                assert_eq!(String::from_utf8_lossy(&out.stdout), v, "{sh}: {v:?}");
            }
        }
    }
}
