//! Claude Code subscription limits from `/api/oauth/usage`, using the login Claude Code stored:
//! `~/.claude/.credentials.json` (or `$CLAUDE_CONFIG_DIR`) on Windows/Linux, the Keychain on macOS.

use super::{FetchError, Metric, Provider, Snapshot, plan_label};
use crate::{http, util};
use serde_json::{Value, json};
use std::path::PathBuf;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const REFRESH_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const SCOPES: &str = "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const SIGN_IN: &str = "run claude to sign in";
const EXPIRED: &str = "login expired, run claude";

pub struct Claude;

enum Source {
    /// A credentials file we may write a refreshed token back to.
    File(PathBuf),
    /// Read-only: Claude Code refreshes its own Keychain entry when used.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Keychain,
}

struct Login {
    oauth: Value,
    source: Source,
}

impl Provider for Claude {
    fn name(&self) -> &'static str {
        "Claude"
    }

    fn signed_in(&self) -> bool {
        load().is_some_and(|l| l.oauth.get("accessToken").is_some())
    }

    fn fetch(&self) -> Result<Snapshot, FetchError> {
        let login = load().ok_or_else(|| FetchError::new(SIGN_IN))?;
        let mut token = login.oauth["accessToken"].as_str().ok_or_else(|| FetchError::new(SIGN_IN))?.to_owned();

        // Refresh only an already-expired token: Claude Code refreshes its own login while in use, and
        // refreshing early would race it for the rotating refresh token.
        if util::number(login.oauth.get("expiresAt")).is_some_and(|ms| (ms / 1000.0) as i64 <= util::now_unix()) {
            token = refresh(&login)?;
        }
        let mut response = get_usage(&token)?;
        if response.auth_failed() {
            token = refresh(&load().unwrap_or(login))?;
            response = get_usage(&token)?;
        }
        let body = response.json()?;
        let oauth = load().map(|l| l.oauth).unwrap_or_default();
        Ok(Snapshot {
            metrics: parse_usage(&body),
            plan: plan_label(oauth["subscriptionType"].as_str(), oauth["rateLimitTier"].as_str()),
        })
    }
}

fn get_usage(token: &str) -> Result<http::Response, FetchError> {
    let auth = format!("Bearer {}", token.trim());
    http::get(
        USAGE_URL,
        &[("Authorization", &auth), ("Accept", "application/json"), ("anthropic-beta", "oauth-2025-04-20")],
    )
}

/// Session (5h), weekly (7d), and any per-model weekly limits.
fn parse_usage(body: &Value) -> Vec<Metric> {
    let mut metrics = Vec::new();
    for (key, label) in
        [("five_hour", "5h"), ("seven_day", "7d"), ("seven_day_opus", "Opus"), ("seven_day_sonnet", "Sonnet")]
    {
        if let Some(used) = util::number(body[key].get("utilization")) {
            metrics.push(Metric::new(label, used, util::timestamp(body[key].get("resets_at"))));
        }
    }
    // Per-model weekly limits now live in `limits` rather than `seven_day_<model>` keys.
    for limit in body["limits"].as_array().into_iter().flatten() {
        let model = limit["scope"]["model"]["display_name"].as_str();
        if let (Some("weekly_scoped"), Some(model), Some(used)) =
            (limit["kind"].as_str(), model, util::number(limit.get("percent")))
            && !metrics.iter().any(|m| m.label == model)
        {
            metrics.push(Metric::new(model, used, util::timestamp(limit.get("resets_at"))));
        }
    }
    metrics
}

/// Exchanges the refresh token and writes the rotated login back so Claude Code keeps working.
fn refresh(login: &Login) -> Result<String, FetchError> {
    let Source::File(path) = &login.source else { return Err(FetchError::new(EXPIRED)) };
    let refresh_token =
        login.oauth["refreshToken"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| FetchError::new(SIGN_IN))?;
    let body = json!({ "grant_type": "refresh_token", "refresh_token": refresh_token, "client_id": CLIENT_ID, "scope": SCOPES });
    let response = http::post_json(REFRESH_URL, &[], &body)?;
    if !response.ok() {
        return Err(FetchError::new(EXPIRED));
    }
    let body = response.json()?;
    let access = body["access_token"].as_str().ok_or_else(|| FetchError::new(EXPIRED))?.to_owned();

    // Re-read right before writing: if Claude Code rotated the login meanwhile, keep its version.
    if let Some(mut file) = util::read_json(path)
        && let Some(current) = file.get_mut("claudeAiOauth").and_then(Value::as_object_mut)
        && current.get("refreshToken").and_then(Value::as_str) == Some(refresh_token)
    {
        current.insert("accessToken".into(), json!(access));
        if let Some(rotated) = body["refresh_token"].as_str().filter(|t| !t.is_empty()) {
            current.insert("refreshToken".into(), json!(rotated));
        }
        if let Some(secs) = util::number(body.get("expires_in")) {
            current.insert("expiresAt".into(), json!((util::now_unix() + secs as i64) * 1000));
        }
        if util::write_json(path, &file).is_err() {
            util::log("claude: could not save refreshed login");
        }
    }
    Ok(access)
}

fn credentials_path() -> PathBuf {
    util::env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| util::home_dir().join(".claude")).join(".credentials.json")
}

fn load() -> Option<Login> {
    #[cfg(target_os = "macos")]
    if let Some(oauth) = keychain_oauth() {
        return Some(Login { oauth, source: Source::Keychain });
    }
    let path = credentials_path();
    let oauth = util::read_json(&path)?.get("claudeAiOauth")?.clone();
    Some(Login { oauth, source: Source::File(path) })
}

#[cfg(target_os = "macos")]
fn keychain_oauth() -> Option<Value> {
    let user = std::env::var("USER").ok()?;
    let bytes = security_framework::passwords::get_generic_password("Claude Code-credentials", &user).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.get("claudeAiOauth").cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_weekly_and_scoped_limits() {
        let body = json!({
            "five_hour": { "utilization": 16, "resets_at": "2026-09-28T15:50:00.076903+00:00" },
            "seven_day": { "utilization": 29.0, "resets_at": "2026-10-04T13:00:00+00:00" },
            "seven_day_opus": null,
            "seven_day_sonnet": null,
            "limits": [
                { "kind": "session", "percent": 16, "scope": null },
                { "kind": "weekly_scoped", "percent": 17, "resets_at": "2026-10-04T13:00:00+00:00",
                  "scope": { "model": { "id": null, "display_name": "Fable" } } }
            ]
        });
        let metrics = parse_usage(&body);
        assert_eq!(
            metrics.iter().map(|m| (m.label.as_str(), m.percent)).collect::<Vec<_>>(),
            [("5h", 16.0), ("7d", 29.0), ("Fable", 17.0)]
        );
        assert_eq!(metrics[0].resets_at, Some(1790610600));
    }

    #[test]
    fn missing_windows_are_skipped() {
        assert!(parse_usage(&json!({ "five_hour": null })).is_empty());
    }
}
