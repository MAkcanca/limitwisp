//! Claude subscription limits from `/api/oauth/usage`, using the login Claude Code stored:
//! `~/.claude/.credentials.json` (or `$CLAUDE_CONFIG_DIR`) on Windows/Linux, the Keychain on macOS.
//! Without one, Claude Desktop's login on Windows. The limits are per account, so either shows both apps' use.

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
    /// Read-only: the macOS Keychain or Claude Desktop; each app refreshes its own login when used.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    ReadOnly,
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
        return Some(Login { oauth, source: Source::ReadOnly });
    }
    let path = credentials_path();
    if let Some(oauth) = util::read_json(&path).and_then(|f| f.get("claudeAiOauth").cloned()) {
        return Some(Login { oauth, source: Source::File(path) });
    }
    #[cfg(windows)]
    if let Some(oauth) = desktop::oauth() {
        return Some(Login { oauth, source: Source::ReadOnly });
    }
    None
}

#[cfg(target_os = "macos")]
fn keychain_oauth() -> Option<Value> {
    let user = std::env::var("USER").ok()?;
    let bytes = security_framework::passwords::get_generic_password("Claude Code-credentials", &user).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.get("claudeAiOauth").cloned()
}

/// Claude Desktop keeps an OAuth token for the same client as Claude Code in `config.json`
/// (`oauth:tokenCache`), encrypted by Electron's safeStorage: "v10" + AES-256-GCM, with the key in
/// `Local State`, DPAPI-wrapped. Both are built into Windows (crypt32, bcrypt).
#[cfg(windows)]
mod desktop {
    use crate::util;
    use serde_json::{Value, json};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::*;

    pub fn oauth() -> Option<Value> {
        // ponytail: the Store app's package family name is fixed by Anthropic's signing certificate.
        [("APPDATA", "Claude"), ("LOCALAPPDATA", r"Packages\Claude_pzs8sxrjxfjjc\LocalCache\Roaming\Claude")]
            .into_iter()
            .find_map(|(var, sub)| read(&util::env_dir(var)?.join(sub)))
    }

    fn read(dir: &Path) -> Option<Value> {
        let state = util::read_json(&dir.join("Local State"))?;
        let wrapped = util::base64url_decode(state["os_crypt"]["encrypted_key"].as_str()?)?;
        let key = unprotect(wrapped.strip_prefix(b"DPAPI")?)?;
        let config = util::read_json(&dir.join("config.json"))?;
        let sealed = util::base64url_decode(config["oauth:tokenCache"].as_str()?)?;
        let cache: Value = serde_json::from_slice(&aes_gcm_open(&key, sealed.strip_prefix(b"v10")?)?).ok()?;
        // One token per scope set; only those with `user:profile` may read usage.
        let entry = cache
            .as_object()?
            .iter()
            .filter(|(scopes, _)| scopes.contains("user:profile"))
            .map(|(_, entry)| entry)
            .max_by_key(|entry| entry["expiresAt"].as_i64())?;
        Some(json!({ "accessToken": entry["token"].as_str()?, "expiresAt": entry["expiresAt"] }))
    }

    fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr().cast_mut() };
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            if CryptUnprotectData(&input, null_mut(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out) == 0
            {
                return None;
            }
            let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData.cast());
            Some(bytes)
        }
    }

    /// `nonce (12) | ciphertext | tag (16)`; None if the tag doesn't match.
    pub(super) fn aes_gcm_open(key: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let (nonce, rest) = sealed.split_at_checked(12)?;
        let (ciphertext, tag) = rest.split_at_checked(rest.len().checked_sub(16)?)?;
        let info = BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
            cbSize: size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
            dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pbNonce: nonce.as_ptr().cast_mut(),
            cbNonce: nonce.len() as u32,
            pbTag: tag.as_ptr().cast_mut(),
            cbTag: tag.len() as u32,
            ..Default::default()
        };
        let mut out = vec![0; ciphertext.len()];
        let mut written = 0;
        unsafe {
            let mut handle = null_mut();
            if BCryptGenerateSymmetricKey(
                BCRYPT_AES_GCM_ALG_HANDLE,
                &mut handle,
                null_mut(),
                0,
                key.as_ptr(),
                key.len() as u32,
                0,
            ) != 0
            {
                return None;
            }
            let status = BCryptDecrypt(
                handle,
                ciphertext.as_ptr(),
                ciphertext.len() as u32,
                (&raw const info).cast(),
                null_mut(),
                0,
                out.as_mut_ptr(),
                out.len() as u32,
                &mut written,
                0,
            );
            BCryptDestroyKey(handle);
            out.truncate(written as usize);
            (status == 0).then_some(out)
        }
    }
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

    /// GCM spec test case 14: AES-256, zero key/nonce/plaintext.
    #[cfg(windows)]
    #[test]
    fn opens_aes_gcm() {
        let hex = |s: &str| {
            (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>()
        };
        let mut sealed =
            [vec![0; 12], hex("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919")].concat();
        assert_eq!(desktop::aes_gcm_open(&[0; 32], &sealed), Some(vec![0; 16]));
        *sealed.last_mut().unwrap() ^= 1;
        assert_eq!(desktop::aes_gcm_open(&[0; 32], &sealed), None);
    }

    #[test]
    fn missing_windows_are_skipped() {
        assert!(parse_usage(&json!({ "five_hour": null })).is_empty());
    }
}
