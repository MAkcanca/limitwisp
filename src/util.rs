//! Small portable helpers: paths, JSON files, JWTs, timestamps, countdowns, logging.
//! Hand-rolled where a crate would cost more than the code (no chrono, no base64, no dirs).

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

/// Per-user settings/log folder: `%APPDATA%\LimitWisp`, `~/Library/Application Support/LimitWisp`,
/// or `$XDG_CONFIG_HOME/limitwisp`.
pub fn config_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(home_dir).join("LimitWisp")
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library/Application Support/LimitWisp")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"))
            .join("limitwisp")
    }
}

/// An environment variable as a path, if set and non-empty (e.g. `CLAUDE_CONFIG_DIR`).
pub fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Writes through a temp file + rename so a crash never leaves a half-written file (these are other
/// tools' credential files). Key order is preserved (serde_json `preserve_order`).
pub fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let temp = path.with_extension("limitwisp.tmp");
    std::fs::write(&temp, serde_json::to_string_pretty(value)?)?;
    std::fs::rename(&temp, path)
}

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// A JSON number, or a string holding one (APIs are inconsistent about this).
pub fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A timestamp as Unix seconds: ISO-8601 strings, or epoch seconds/milliseconds as number or string.
pub fn timestamp(value: Option<&Value>) -> Option<i64> {
    if let Some(Value::String(s)) = value
        && s.trim().parse::<f64>().is_err()
    {
        return parse_iso8601(s);
    }
    let n = number(value)?;
    (n > 0.0).then(|| if n < 1e11 { n as i64 } else { (n / 1000.0) as i64 })
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.fraction][Z|±HH:MM]`.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let s = s.trim();
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    if !matches!(s.get(10..11)?, "T" | "t" | " ") {
        return None;
    }
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let mut tail = s.get(19..)?;
    if let Some(fraction) = tail.strip_prefix('.') {
        tail = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match tail {
        "" | "Z" | "z" => 0,
        t => {
            let sign = match t.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits: String = t[1..].chars().filter(char::is_ascii_digit).collect();
            let (oh, om) =
                (digits.get(0..2)?.parse::<i64>().ok()?, digits.get(2..4).unwrap_or("0").parse::<i64>().ok()?);
            sign * (oh * 3600 + om * 60)
        }
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec - offset)
}

/// Unix seconds → `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_iso8601(unix: i64) -> String {
    let (days, secs) = (unix.div_euclid(86400), unix.rem_euclid(86400));
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

// Howard Hinnant's civil-calendar algorithms (proleptic Gregorian, days since 1970-01-01).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Payload of a JWT, decoded without verification (only `exp`/`sub` are read).
pub fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&base64url_decode(payload)?).ok()
}

pub fn jwt_expiry(token: &str) -> Option<i64> {
    number(jwt_payload(token)?.get("exp")).map(|e| e as i64)
}

/// Base64, either alphabet, padding optional.
pub fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in input.bytes().filter(|&c| c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Time left until a reset, as shown in the overlay: `5d 20h`, `2h 14m`, `38m`, `now`.
pub fn countdown(secs_left: i64) -> String {
    let s = secs_left.max(0);
    let (d, h, m) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    match () {
        _ if s == 0 => "now".into(),
        _ if d >= 1 => format!("{d}d {h}h"),
        _ if h >= 1 => format!("{h}h {m:02}m"),
        _ => format!("{}m", (s + 59) / 60),
    }
}

/// Seconds until `countdown(secs_left)` shows something different, so redraws happen only then.
pub fn countdown_next_change(secs_left: i64) -> i64 {
    match secs_left {
        s if s <= 0 => i64::MAX,
        s if s >= 86400 => s % 3600 + 1,
        s if s >= 3600 => s % 60 + 1,
        s => (s - 1) % 60 + 1,
    }
}

/// Appends a line to `log.txt` in the config folder. Only for unexpected errors; never logs tokens.
pub fn log(message: &str) {
    use std::io::Write;
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("log.txt")) {
        let _ = writeln!(file, "{} {message}", format_iso8601(now_unix()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso8601_round_trips_and_handles_offsets() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601("2026-09-28T15:50:00.076903+00:00"), Some(1790610600));
        assert_eq!(parse_iso8601("2026-09-28T17:50:00+02:00"), Some(1790610600));
        assert_eq!(parse_iso8601("2026-09-28T10:50:00-0500"), Some(1790610600));
        assert_eq!(format_iso8601(1790610600), "2026-09-28T15:50:00Z");
        assert_eq!(parse_iso8601("2000-02-29T12:00:00Z").map(format_iso8601).as_deref(), Some("2000-02-29T12:00:00Z"));
        assert_eq!(parse_iso8601("not a date"), None);
    }

    #[test]
    fn timestamps_accept_seconds_millis_and_strings() {
        assert_eq!(timestamp(Some(&json!(1791204579))), Some(1791204579));
        assert_eq!(timestamp(Some(&json!(1791204579000i64))), Some(1791204579));
        assert_eq!(timestamp(Some(&json!("1791204579000"))), Some(1791204579));
        assert_eq!(timestamp(Some(&json!("2026-09-28T15:50:00Z"))), Some(1790610600));
        assert_eq!(timestamp(Some(&json!(null))), None);
    }

    #[test]
    fn countdown_matches_the_wpf_format() {
        assert_eq!(countdown(0), "now");
        assert_eq!(countdown(30), "1m");
        assert_eq!(countdown(38 * 60 + 30), "39m");
        assert_eq!(countdown(2 * 3600 + 14 * 60 + 30), "2h 14m");
        assert_eq!(countdown(3600 + 5 * 60), "1h 05m");
        assert_eq!(countdown(5 * 86400 + 20 * 3600 + 5), "5d 20h");
    }

    #[test]
    fn next_change_lands_exactly_on_the_next_different_string() {
        for secs in (1..3 * 86400).step_by(97).chain([1, 59, 60, 61, 3599, 3600, 3601, 86399, 86400, 86401]) {
            let delay = countdown_next_change(secs);
            assert_ne!(countdown(secs - delay), countdown(secs), "at {secs}");
            assert_eq!(countdown(secs - delay + 1), countdown(secs), "at {secs}");
        }
    }

    #[test]
    fn jwt_payload_is_decoded() {
        // {"exp":1791204579,"sub":"auth0|user_123"}
        let token = "x.eyJleHAiOjE3OTEyMDQ1NzksInN1YiI6ImF1dGgwfHVzZXJfMTIzIn0.sig";
        assert_eq!(jwt_expiry(token), Some(1791204579));
        assert_eq!(jwt_payload(token).unwrap()["sub"], "auth0|user_123");
        assert_eq!(jwt_expiry("garbage"), None);
    }
}
