//! Codex (ChatGPT plan) limits from `/backend-api/wham/usage`, using the login the Codex CLI stored in
//! `~/.codex/auth.json` (or `$CODEX_HOME`) — the same path on every OS.

use super::{FetchError, Metric, Provider, Snapshot, plan_label};
use crate::{http, util};
use serde_json::{Value, json};
use std::path::PathBuf;

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const SIGN_IN: &str = "run codex to sign in";
const EXPIRED: &str = "login expired, run codex";

pub struct Codex;

impl Provider for Codex {
    fn name(&self) -> &'static str {
        "Codex"
    }

    fn signed_in(&self) -> bool {
        tokens().is_some_and(|t| t.get("access_token").is_some())
    }

    fn fetch(&self) -> Result<Snapshot, FetchError> {
        let tokens = tokens().ok_or_else(|| FetchError::new(SIGN_IN))?;
        let mut token = tokens["access_token"].as_str().ok_or_else(|| FetchError::new(SIGN_IN))?.to_owned();
        let account = tokens["account_id"].as_str().map(str::to_owned);

        if util::jwt_expiry(&token).is_some_and(|exp| exp <= util::now_unix() + 60) {
            token = refresh(&tokens)?;
        }
        let mut response = get_usage(&token, account.as_deref())?;
        if response.auth_failed() {
            token = refresh(&self::tokens().unwrap_or(tokens))?;
            response = get_usage(&token, account.as_deref())?;
        }
        let body = response.json()?;
        Ok(Snapshot {
            metrics: parse_usage(&body, util::now_unix()),
            plan: plan_label(body["plan_type"].as_str(), None),
        })
    }
}

fn get_usage(token: &str, account: Option<&str>) -> Result<http::Response, FetchError> {
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Authorization", auth.as_str()), ("Accept", "application/json")];
    if let Some(account) = account.filter(|a| !a.is_empty()) {
        headers.push(("ChatGPT-Account-Id", account));
    }
    http::get(USAGE_URL, &headers)
}

/// The API usually sends the 5-hour window as `primary` and weekly as `secondary`, but a plan with only a
/// weekly limit sends that as `primary` — so each window is labeled by its length, not its slot.
fn parse_usage(body: &Value, now: i64) -> Vec<Metric> {
    let rate_limit = &body["rate_limit"];
    let mut metrics: Vec<(i64, Metric)> = [("primary_window", "5h", 5 * 3600), ("secondary_window", "7d", 7 * 86400)]
        .into_iter()
        .filter_map(|(key, fallback_label, fallback_secs)| {
            let window = &rate_limit[key];
            let used = util::number(window.get("used_percent"))?;
            let secs = util::number(window.get("limit_window_seconds")).filter(|s| *s > 0.0).map(|s| s as i64);
            let label = secs.map(window_label).unwrap_or_else(|| fallback_label.into());
            let resets = util::number(window.get("reset_at"))
                .map(|at| at as i64)
                .or_else(|| util::number(window.get("reset_after_seconds")).map(|after| now + after as i64));
            Some((secs.unwrap_or(fallback_secs), Metric::new(label, used, resets)))
        })
        .collect();
    metrics.sort_by_key(|(secs, _)| *secs);
    metrics.into_iter().map(|(_, m)| m).collect()
}

fn window_label(secs: i64) -> String {
    let hours = (secs as f64 / 3600.0).round() as i64;
    if hours < 24 { format!("{hours}h") } else { format!("{}d", (secs as f64 / 86400.0).round() as i64) }
}

/// Exchanges the refresh token and writes the rotated tokens back so the Codex CLI keeps working.
fn refresh(tokens: &Value) -> Result<String, FetchError> {
    let refresh_token =
        tokens["refresh_token"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| FetchError::new(SIGN_IN))?;
    let response = http::post_form(
        REFRESH_URL,
        &[("grant_type", "refresh_token"), ("client_id", CLIENT_ID), ("refresh_token", refresh_token)],
    )?;
    if !response.ok() {
        return Err(FetchError::new(EXPIRED));
    }
    let body = response.json()?;
    let access = body["access_token"].as_str().ok_or_else(|| FetchError::new(EXPIRED))?.to_owned();

    let path = auth_path();
    if let Some(mut file) = util::read_json(&path) {
        let unchanged = file["tokens"]["refresh_token"].as_str() == Some(refresh_token);
        if let (true, Some(current)) = (unchanged, file.get_mut("tokens").and_then(Value::as_object_mut)) {
            current.insert("access_token".into(), json!(access));
            for key in ["refresh_token", "id_token"] {
                if let Some(value) = body[key].as_str().filter(|v| !v.is_empty()) {
                    current.insert(key.into(), json!(value));
                }
            }
            file["last_refresh"] = json!(util::format_iso8601(util::now_unix()));
            if util::write_json(&path, &file).is_err() {
                util::log("codex: could not save refreshed login");
            }
        }
    }
    Ok(access)
}

fn auth_path() -> PathBuf {
    util::env_dir("CODEX_HOME").unwrap_or_else(|| util::home_dir().join(".codex")).join("auth.json")
}

fn tokens() -> Option<Value> {
    util::read_json(&auth_path())?.get("tokens").cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_only_plan_in_primary_slot_is_labeled_by_length() {
        let body = json!({ "rate_limit": {
            "primary_window": { "used_percent": 4, "limit_window_seconds": 604800, "reset_at": 1791204579 },
            "secondary_window": null
        }});
        assert_eq!(parse_usage(&body, 0), [Metric::new("7d", 4.0, Some(1791204579))]);
    }

    #[test]
    fn session_and_weekly_are_sorted_shortest_first() {
        let body = json!({ "rate_limit": {
            "primary_window": { "used_percent": "55", "limit_window_seconds": 604800, "reset_after_seconds": 100 },
            "secondary_window": { "used_percent": 93, "limit_window_seconds": 18000, "reset_after_seconds": 50 }
        }});
        let metrics = parse_usage(&body, 1000);
        assert_eq!(metrics, [Metric::new("5h", 93.0, Some(1050)), Metric::new("7d", 55.0, Some(1100))]);
    }

    #[test]
    fn windows_without_length_fall_back_to_slot_labels() {
        let body = json!({ "rate_limit": { "primary_window": { "used_percent": 10 }, "secondary_window": { "used_percent": 20 } } });
        let labels: Vec<_> = parse_usage(&body, 0).into_iter().map(|m| m.label).collect();
        assert_eq!(labels, ["5h", "7d"]);
    }
}
