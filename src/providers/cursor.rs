//! Cursor plan usage from its dashboard API, using the session Cursor keeps in `state.vscdb`.
//! Read-only: Cursor owns its login, so an expired token is left for Cursor to refresh.

use super::{FetchError, Metric, Provider, Snapshot, sqlite};
use crate::{http, util};
use serde_json::Value;
use std::path::PathBuf;

const USAGE_URL: &str = "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";

pub struct Cursor;

impl Provider for Cursor {
    fn name(&self) -> &'static str {
        "Cursor"
    }

    fn signed_in(&self) -> bool {
        read("cursorAuth/accessToken").is_some_and(|t| !t.is_empty())
    }

    fn fetch(&self) -> Result<Snapshot, FetchError> {
        let token = read("cursorAuth/accessToken")
            .filter(|t| !t.is_empty())
            .ok_or_else(|| FetchError::new("sign in to Cursor"))?;
        if util::jwt_expiry(&token).is_some_and(|exp| exp <= util::now_unix()) {
            return Err(FetchError::new("open Cursor to refresh login"));
        }
        let auth = format!("Bearer {token}");
        let response = http::post_json(
            USAGE_URL,
            &[("Authorization", &auth), ("Connect-Protocol-Version", "1")],
            &serde_json::json!({}),
        )?;
        if response.auth_failed() {
            return Err(FetchError::new("open Cursor to refresh login"));
        }
        let metrics = parse_usage(&response.json()?);
        if metrics.is_empty() {
            return Err(FetchError::new("no usage data"));
        }
        Ok(Snapshot { metrics, plan: read("cursorAuth/stripeMembershipType") })
    }
}

fn parse_usage(body: &Value) -> Vec<Metric> {
    let plan = &body["planUsage"];
    let percent = util::number(plan.get("totalPercentUsed")).or_else(|| {
        let limit = util::number(plan.get("limit")).filter(|l| *l > 0.0)?;
        let spent = util::number(plan.get("totalSpend"))
            .unwrap_or_else(|| limit - util::number(plan.get("remaining")).unwrap_or(limit));
        Some(spent / limit * 100.0)
    });
    percent.map(|p| Metric::new("mo", p, util::timestamp(body.get("billingCycleEnd")))).into_iter().collect()
}

fn database_path() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default()
    } else if cfg!(target_os = "macos") {
        util::home_dir().join("Library/Application Support")
    } else {
        util::env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| util::home_dir().join(".config"))
    };
    base.join("Cursor/User/globalStorage/state.vscdb")
}

/// One `ItemTable` value; stored either raw or as a JSON string.
fn read(key: &str) -> Option<String> {
    let value = sqlite::read_item(&database_path(), key)?;
    let value = value.trim();
    if value.starts_with('"') { serde_json::from_str(value).ok() } else { Some(value.to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uses_total_percent_or_derives_it_from_spend() {
        let direct = json!({ "billingCycleEnd": "1791204579000", "planUsage": { "totalPercentUsed": 23.5 } });
        assert_eq!(parse_usage(&direct), [Metric::new("mo", 23.5, Some(1791204579))]);
        let derived = json!({ "planUsage": { "limit": 2000, "remaining": 1500 } });
        assert_eq!(parse_usage(&derived)[0].percent, 25.0);
        assert!(parse_usage(&json!({})).is_empty());
    }
}
