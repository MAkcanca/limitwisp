//! Usage sources. Each reads the login its official tool already stored — nothing to configure — and
//! returns percent-used windows. All portable; OS differences are limited to where logins live.

mod claude;
mod codex;
mod cursor;
mod demo;
mod sqlite;

use std::time::Duration;

/// One limit window: percent used (0–100) and when it resets (Unix seconds).
#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    pub label: String,
    pub percent: f64,
    pub resets_at: Option<i64>,
}

impl Metric {
    pub fn new(label: impl Into<String>, percent: f64, resets_at: Option<i64>) -> Metric {
        Metric { label: label.into(), percent, resets_at }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub metrics: Vec<Metric>,
    pub plan: Option<String>,
}

/// A failure worth showing in the overlay ("offline", "run claude to sign in", …).
#[derive(Clone, Debug, PartialEq)]
pub struct FetchError {
    pub message: String,
    /// Set on rate limits: don't ask again before this has passed, even on manual refresh.
    pub retry_after: Option<Duration>,
}

impl FetchError {
    pub fn new(message: impl Into<String>) -> FetchError {
        FetchError { message: message.into(), retry_after: None }
    }
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;
    /// Whether a local login exists; providers without one stay hidden. May touch the disk.
    fn signed_in(&self) -> bool;
    /// Blocking fetch; runs on the background thread.
    fn fetch(&self) -> Result<Snapshot, FetchError>;
}

pub fn all(demo: bool) -> Vec<Box<dyn Provider>> {
    if demo {
        return demo::all();
    }
    vec![Box::new(claude::Claude), Box::new(codex::Codex), Box::new(cursor::Cursor)]
}

/// "max" + "default_claude_max_20x" → "Max 20x"; "prolite" → "Prolite".
fn plan_label(plan: Option<&str>, tier: Option<&str>) -> Option<String> {
    let plan = plan?.trim();
    let mut chars = plan.chars();
    let first = chars.next()?;
    let mut label = first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect::<String>();
    if let Some(multiplier) = tier.and_then(|t| {
        t.split('_').find(|p| p.len() > 1 && p.ends_with('x') && p[..p.len() - 1].bytes().all(|b| b.is_ascii_digit()))
    }) {
        label = format!("{label} {multiplier}");
    }
    Some(label)
}

#[cfg(test)]
mod tests {
    #[test]
    fn plan_labels() {
        assert_eq!(super::plan_label(Some("max"), Some("default_claude_max_20x")).as_deref(), Some("Max 20x"));
        assert_eq!(super::plan_label(Some("pro"), None).as_deref(), Some("Pro"));
        assert_eq!(super::plan_label(Some(" "), None), None);
    }
}
