//! Claude subscription limits from `/api/oauth/usage`. Logins are tried in order until one works: Claude
//! Code's (the Keychain on macOS, then `~/.claude/.credentials.json` or `$CLAUDE_CONFIG_DIR`), then Claude
//! Desktop's on Windows. The limits are per account, so any of them shows use from every Claude app.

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
const DESKTOP_EXPIRED: &str = "login expired, open Claude";

pub struct Claude;

/// Where a login lives. Only a credentials file is written back to: the Keychain and Claude Desktop are
/// read-only, as each app refreshes its own login when used. Sources missing on this OS read as None.
enum Source {
    Keychain,
    File(PathBuf),
    Desktop,
}

impl Source {
    fn all() -> [Source; 3] {
        [Source::Keychain, Source::File(credentials_path()), Source::Desktop]
    }

    fn read(&self) -> Option<Value> {
        match self {
            Source::File(path) => util::read_json(path)?.get("claudeAiOauth").cloned(),
            #[cfg(target_os = "macos")]
            Source::Keychain => keychain_oauth(),
            #[cfg(windows)]
            Source::Desktop => desktop::oauth(),
            _ => None,
        }
    }

    fn expired(&self) -> FetchError {
        FetchError::new(if matches!(self, Source::Desktop) { DESKTOP_EXPIRED } else { EXPIRED })
    }
}

impl Provider for Claude {
    fn name(&self) -> &'static str {
        "Claude"
    }

    fn signed_in(&self) -> bool {
        Source::all().iter().any(|s| s.read().is_some_and(|o| o.get("accessToken").is_some()))
    }

    fn fetch(&self) -> Result<Snapshot, FetchError> {
        let mut result = Err(FetchError::new(SIGN_IN));
        for source in Source::all() {
            let Some(oauth) = source.read() else { continue };
            result = fetch_with(&source, oauth);
            // A dead login (say, Claude Code's, left unused past its refresh token) mustn't hide a working one.
            if !matches!(&result, Err(e) if [SIGN_IN, EXPIRED, DESKTOP_EXPIRED].contains(&e.message.as_str())) {
                break;
            }
        }
        result
    }
}

fn fetch_with(source: &Source, oauth: Value) -> Result<Snapshot, FetchError> {
    let mut token = oauth["accessToken"].as_str().ok_or_else(|| FetchError::new(SIGN_IN))?.to_owned();

    // Refresh only an already-expired token: Claude Code refreshes its own login while in use, and
    // refreshing early would race it for the rotating refresh token.
    if past(oauth.get("expiresAt")) {
        token = refresh(source, &oauth)?;
    }
    let mut response = get_usage(&token)?;
    if response.auth_failed() {
        token = refresh(source, &source.read().unwrap_or(oauth))?;
        response = get_usage(&token)?;
    }
    let body = response.json()?;
    let oauth = source.read().unwrap_or_default();
    Ok(Snapshot {
        metrics: parse_usage(&body),
        plan: plan_label(oauth["subscriptionType"].as_str(), oauth["rateLimitTier"].as_str()),
    })
}

/// Whether a millisecond timestamp (`expiresAt`; 0 means "expired early" in Claude Desktop) has passed.
fn past(ms: Option<&Value>) -> bool {
    util::number(ms).is_some_and(|ms| (ms / 1000.0) as i64 <= util::now_unix())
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
fn refresh(source: &Source, oauth: &Value) -> Result<String, FetchError> {
    let Source::File(path) = source else { return Err(source.expired()) };
    let refresh_token =
        oauth["refreshToken"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| FetchError::new(SIGN_IN))?;
    // Refresh tokens expire too (after about ten days unused): don't ask the server again each time.
    if past(oauth.get("refreshTokenExpiresAt")) {
        return Err(FetchError::new(EXPIRED));
    }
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

#[cfg(target_os = "macos")]
fn keychain_oauth() -> Option<Value> {
    let user = std::env::var("USER").ok()?;
    let bytes = security_framework::passwords::get_generic_password("Claude Code-credentials", &user).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.get("claudeAiOauth").cloned()
}

/// Claude Desktop keeps OAuth tokens for the same client as Claude Code in `config.json`, one per
/// organization and scope set, encrypted by Electron's safeStorage: "v10" + AES-256-GCM, with the key in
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
        // 6.x's folder first: a 1.x one left behind by the upgrade may hold tokens 6.x has since revoked.
        // ponytail: the Store app's package family name is fixed by Anthropic's signing certificate.
        [
            ("LOCALAPPDATA", r"Claude-Data\claude_pzs8sxrjxfjjc"),
            ("LOCALAPPDATA", r"Packages\Claude_pzs8sxrjxfjjc\LocalCache\Roaming\Claude"),
            ("APPDATA", "Claude"),
        ]
        .into_iter()
        .find_map(|(var, sub)| read(&util::env_dir(var)?.join(sub)))
    }

    fn read(dir: &Path) -> Option<Value> {
        let state = util::read_json(&dir.join("Local State"))?;
        let wrapped = util::base64url_decode(state["os_crypt"]["encrypted_key"].as_str()?)?;
        let key = unprotect(wrapped.strip_prefix(b"DPAPI")?)?;
        let config = util::read_json(&dir.join("config.json"))?;
        // 6.x writes `oauth:tokenCacheV2` (keys gain an `acct:<uuid>|` prefix) beside the 1.x cache it
        // was seeded from, which it no longer updates.
        let sealed = config["oauth:tokenCacheV2"].as_str().or(config["oauth:tokenCache"].as_str())?;
        let sealed = util::base64url_decode(sealed)?;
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
