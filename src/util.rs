//! Small shared helpers: timestamps, hashing, redaction, paths, timezones.

use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Current time as an RFC 3339 UTC string with second precision.
pub fn now_rfc3339() -> String {
    format_rfc3339(Utc::now())
}

pub fn format_rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Parse a `YYYY-MM-DD` date.
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

/// Lowercase hex SHA-256 of `input`.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Short display form of an id: strips any `xxx_` prefix and keeps 8 chars.
pub fn short_id(id: &str) -> String {
    let body = id.split_once('_').map(|(_, b)| b).unwrap_or(id);
    body.chars().take(8).collect()
}

/// Expand a leading `~` to the user's home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Collapse all whitespace runs (including newlines) into single spaces and trim.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncate to at most `max` characters, appending `…` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Single-line, redacted and truncated text for titles.
pub fn clean_title(s: &str, max: usize) -> String {
    truncate_chars(&one_line(&redact_secrets(s)), max)
}

fn redaction_patterns() -> &'static [(Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let raw: Vec<(&str, &str)> = vec![
            // PEM private keys (multiline)
            (
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                "[REDACTED]",
            ),
            // OpenAI style keys
            (r"\bsk-[A-Za-z0-9_\-]{16,}", "[REDACTED]"),
            // GitHub tokens
            (r"\bgh[pousr]_[A-Za-z0-9]{20,}", "[REDACTED]"),
            // AWS access key ids
            (r"\bAKIA[0-9A-Z]{16}\b", "[REDACTED]"),
            // Slack tokens
            (r"\bxox[baprs]-[A-Za-z0-9\-]{10,}", "[REDACTED]"),
            // Google API keys
            (r"\bAIza[0-9A-Za-z_\-]{30,}", "[REDACTED]"),
            // GitLab / npm / PyPI tokens
            (r"\bglpat-[A-Za-z0-9_\-]{16,}", "[REDACTED]"),
            (r"\bnpm_[A-Za-z0-9]{30,}", "[REDACTED]"),
            (r"\bpypi-[A-Za-z0-9_\-]{20,}", "[REDACTED]"),
            // Bare JWTs
            (
                r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
                "[REDACTED]",
            ),
            // Bearer headers
            (r"(?i)\b(bearer\s+)[A-Za-z0-9._\-]{12,}", "${1}[REDACTED]"),
            // JSON-style secrets: {"password": "hunter2"}, "api_key": "abc123"
            (
                r#"(?i)(["'][A-Za-z0-9_\-]*(?:api[_-]?key|access[_-]?key|secret[_-]?key|token|secret|password|passwd|pwd|credential)[A-Za-z0-9_\-]*["']\s*:\s*)["'][^"']{4,}["']"#,
                r#"${1}"[REDACTED]""#,
            ),
            // key=value / key: value secrets, including prefixed env names such as
            // DATABASE_PASSWORD=..., MY_API_KEY=..., AWS_SECRET_ACCESS_KEY=...
            (
                r#"(?i)\b([A-Z0-9_\-]*(?:api[_-]?key|access[_-]?key|secret[_-]?key|token|secret|password|passwd|pwd|credential)[A-Z0-9_\-]*\s*[=:]\s*)['"]?[^\s'"]{4,}"#,
                "${1}[REDACTED]",
            ),
            // Credentials in URLs
            (r"(?i)\b([a-z][a-z0-9+.\-]*://[^/\s:@]+:)[^@\s]+@", "${1}[REDACTED]@"),
        ];
        raw.into_iter()
            .map(|(p, r)| (Regex::new(p).expect("valid redaction regex"), r))
            .collect()
    })
}

/// Redact common secret patterns from arbitrary text.
pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for (re, replacement) in redaction_patterns() {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

/// Basename of a path as a lossy string.
pub fn basename(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Normalize a path lexically (resolve `.` and `..` without touching the filesystem).
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// True when `path` equals `root` or is inside `root`, compared by path components.
pub fn is_path_under(path: &Path, root: &Path) -> bool {
    let p = normalize_path(path);
    let r = normalize_path(root);
    let mut pcs = p.components();
    if r.components().count() == 0 {
        return p.starts_with(&r);
    }
    r.components().all(|rc| pcs.next() == Some(rc)) && p.starts_with(&r)
}

/// True when `ancestor` is a strict ancestor of `path` (by components).
pub fn is_ancestor_of(ancestor: &Path, path: &Path) -> bool {
    let a = normalize_path(ancestor);
    let p = normalize_path(path);
    p != a && p.starts_with(&a)
}

/// Resolve the system IANA timezone name, falling back to "UTC".
pub fn system_timezone_name() -> String {
    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        let s = target.to_string_lossy();
        if let Some((_, zone)) = s.split_once("zoneinfo/") {
            if !zone.is_empty() && zone.parse::<Tz>().is_ok() {
                return zone.to_string();
            }
        }
    }
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() && tz.parse::<Tz>().is_ok() {
            return tz.to_string();
        }
    }
    "UTC".to_string()
}

/// Parse an IANA timezone name.
pub fn parse_tz(name: &str) -> Result<Tz, String> {
    name.parse::<Tz>()
        .map_err(|_| format!("invalid timezone '{name}' (expected an IANA name such as Asia/Jakarta)"))
}

/// UTC instant of local midnight at the start of `date` in timezone `tz`.
pub fn local_day_start_utc(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let naive = date.and_hms_opt(0, 0, 0).expect("valid midnight");
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.with_timezone(&Utc),
        chrono::LocalResult::Ambiguous(dt, _) => dt.with_timezone(&Utc),
        chrono::LocalResult::None => {
            // DST gap at midnight: take the first valid instant of the day.
            let naive = date.and_hms_opt(1, 0, 0).expect("valid 01:00");
            tz.from_local_datetime(&naive)
                .earliest()
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
        }
    }
}

/// Format a UTC RFC 3339 timestamp as local `HH:MM` in timezone `tz`.
pub fn local_hhmm(ts: &str, tz: Tz) -> String {
    parse_rfc3339(ts)
        .map(|dt| dt.with_timezone(&tz).format("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".to_string())
}

/// Slugify a name: lowercase alphanumerics joined by `-`.
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_secrets() {
        let cases = [
            ("use sk-abcdefghijklmnopqrstuvwxyz123456 now", "sk-abcdefghijklmnopqrstuvwxyz123456"),
            ("token ghp_abcdefghijklmnopqrstuvwxyz0123456789", "ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            ("aws AKIAABCDEFGHIJKLMNOP", "AKIAABCDEFGHIJKLMNOP"),
            ("Authorization: Bearer abcdefghijklmnop.qrstuv", "abcdefghijklmnop.qrstuv"),
            ("export API_KEY=supersecretvalue123", "supersecretvalue123"),
            ("password: hunter2hunter2", "hunter2hunter2"),
            ("postgres://user:passw0rd@host/db", "passw0rd"),
            ("export DATABASE_PASSWORD=hunter2secret", "hunter2secret"),
            ("MY_API_KEY=abcd1234efgh", "abcd1234efgh"),
            ("AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG", "wJalrXUtnFEMI/K7MDENG"),
            (r#"{"password": "hunter2secret", "user": "bob"}"#, "hunter2secret"),
            (r##""api_key": "abcd1234efgh""##, "abcd1234efgh"),
            (
                "token eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            ),
            ("gitlab glpat-abcdefghijklmnopqrst", "glpat-abcdefghijklmnopqrst"),
            ("npm_abcdefghijklmnopqrstuvwxyz1234567890", "npm_abcdefghijklmnopqrstuvwxyz1234567890"),
        ];
        for (input, secret) in cases {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "secret leaked for {input:?}: {out}");
            assert!(out.contains("[REDACTED]"), "no marker for {input:?}: {out}");
        }
    }

    #[test]
    fn keeps_ordinary_text() {
        let text = "Refactor billing webhook retry logic and update tests";
        assert_eq!(redact_secrets(text), text);
    }

    #[test]
    fn sha_is_stable_prefix() {
        let a = sha256_hex("hello");
        let b = sha256_hex("hello");
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn short_id_strips_prefix() {
        assert_eq!(short_id("evt_0123456789abcdef"), "01234567");
        assert_eq!(short_id("ses_abcdef012345"), "abcdef01");
    }

    #[test]
    fn path_containment_is_component_wise() {
        assert!(is_path_under(Path::new("/a/b/src/x.rs"), Path::new("/a/b")));
        assert!(is_path_under(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!is_path_under(Path::new("/a/bc/x"), Path::new("/a/b")));
        assert!(is_ancestor_of(Path::new("/a/b"), Path::new("/a/b/c")));
        assert!(!is_ancestor_of(Path::new("/a/b"), Path::new("/a/b")));
    }

    #[test]
    fn truncation_is_char_safe() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("héllo wörld", 5), "héll…");
    }

    #[test]
    fn day_window_is_local_midnight() {
        let tz = parse_tz("Asia/Jakarta").unwrap();
        let start = local_day_start_utc(NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(), tz);
        assert_eq!(format_rfc3339(start), "2026-12-24T17:00:00Z");
        let end = local_day_start_utc(NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(), tz);
        assert_eq!(format_rfc3339(end), "2026-12-25T17:00:00Z");
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Billing API!"), "billing-api");
        assert_eq!(slugify("acme/billing"), "acme-billing");
    }
}
