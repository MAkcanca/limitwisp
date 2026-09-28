//! Portable app state: provider results, the background refresh, and what the overlay should show.
//! The platform layer owns the window and calls in here; nothing in this file touches an OS API.

use crate::providers::{self, FetchError, Provider, Snapshot};
use crate::render::{Row, RowKind};
use crate::settings::Settings;
use crate::util::{self, now_unix};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

/// A click refreshes when the data is older than this (the endpoints rate-limit aggressively).
const CLICK_REFRESH_AGE: i64 = 90;

#[derive(Default)]
struct State {
    visible: bool,
    last: Option<Snapshot>,
    fetched_at: Option<i64>,
    error: Option<String>,
    /// Unix time before which we don't ask this provider again (rate limit).
    cooldown_until: i64,
}

enum Update {
    Provider { index: usize, visible: bool, result: Option<Result<Snapshot, FetchError>> },
    Done,
}

pub struct App {
    pub settings: Settings,
    pub demo: bool,
    providers: Vec<Arc<dyn Provider>>,
    states: Vec<State>,
    loaded: bool,
    refreshing: bool,
    last_refresh: i64,
    tx: Sender<Update>,
    rx: Receiver<Update>,
}

impl App {
    pub fn new(settings: Settings, demo: bool) -> App {
        let providers: Vec<Arc<dyn Provider>> = providers::all(demo).into_iter().map(Arc::from).collect();
        let states = providers.iter().map(|_| State::default()).collect();
        let (tx, rx) = channel();
        App { settings, demo, providers, states, loaded: false, refreshing: false, last_refresh: 0, tx, rx }
    }

    /// Fetches every provider on one short-lived background thread (sequentially: three small requests),
    /// then calls `wake` so the UI thread can pick the results up with [`App::apply_updates`].
    pub fn refresh(&mut self, wake: impl Fn() + Send + 'static) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.last_refresh = now_unix();
        let jobs: Vec<_> = self.providers.iter().cloned().zip(self.states.iter().map(|s| s.cooldown_until)).collect();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("refresh".into()).spawn(move || {
            for (index, (provider, cooldown_until)) in jobs.into_iter().enumerate() {
                let visible = provider.signed_in();
                // Respect rate limits even on manual refresh: asking again only extends the lockout.
                let result = (visible && now_unix() >= cooldown_until).then(|| provider.fetch());
                let _ = tx.send(Update::Provider { index, visible, result });
            }
            let _ = tx.send(Update::Done);
            wake();
        });
        if spawned.is_err() {
            self.refreshing = false;
        }
    }

    pub fn refresh_if_stale(&mut self, wake: impl Fn() + Send + 'static) {
        if now_unix() - self.last_refresh > CLICK_REFRESH_AGE {
            self.refresh(wake);
        }
    }

    /// Applies finished fetches. Returns true if anything changed.
    pub fn apply_updates(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.rx.try_recv() {
            changed = true;
            match update {
                Update::Done => {
                    self.refreshing = false;
                    self.loaded = true;
                }
                Update::Provider { index, visible, result } => {
                    let state = &mut self.states[index];
                    state.visible = visible;
                    match result {
                        Some(Ok(snapshot)) => {
                            state.last = Some(snapshot);
                            state.fetched_at = Some(now_unix());
                            state.error = None;
                        }
                        Some(Err(error)) => {
                            if let Some(wait) = error.retry_after {
                                state.cooldown_until = now_unix() + wait.as_secs() as i64;
                            }
                            state.error = Some(error.message);
                        }
                        None => {}
                    }
                }
            }
        }
        changed
    }

    /// What the overlay shows right now. Each row remembers its provider (for tooltips).
    pub fn rows(&self) -> Vec<Row> {
        let now = now_unix();
        let mut rows = Vec::new();
        for (index, (provider, state)) in self.providers.iter().zip(&self.states).enumerate() {
            if !state.visible {
                continue;
            }
            let first = rows.len();
            match &state.last {
                Some(snapshot) if !snapshot.metrics.is_empty() => {
                    for m in &snapshot.metrics {
                        rows.push(Row {
                            provider: String::new(),
                            source: Some(index),
                            kind: RowKind::Bar {
                                label: m.label.clone(),
                                percent: m.percent as f32,
                                reset: m.resets_at.map(|at| util::countdown(at - now)).unwrap_or_default(),
                                stale: state.error.is_some(),
                            },
                        });
                    }
                }
                last => {
                    let text = state
                        .error
                        .clone()
                        .unwrap_or_else(|| if last.is_some() { "no limits reported" } else { "loading…" }.into());
                    rows.push(Row { provider: String::new(), source: Some(index), kind: RowKind::Message(text) });
                }
            }
            rows[first].provider = provider.name().into();
        }
        if rows.is_empty() {
            let text = if self.loaded { "Sign in to Claude Code, Codex or Cursor" } else { "loading…" };
            rows.push(Row { provider: String::new(), source: None, kind: RowKind::Message(text.into()) });
        }
        rows
    }

    /// Tooltip lines for a provider: name · plan, last update, and the last error.
    pub fn tooltip(&self, source: usize, local_time: impl Fn(i64) -> String) -> Vec<String> {
        let (provider, state) = (&self.providers[source], &self.states[source]);
        let mut lines = vec![match state.last.as_ref().and_then(|s| s.plan.as_deref()) {
            Some(plan) => format!("{} · {plan}", provider.name()),
            None => provider.name().into(),
        }];
        if let Some(at) = state.fetched_at {
            lines.push(format!("Updated {}", local_time(at)));
        }
        if let Some(error) = &state.error {
            lines.push(format!("Last refresh failed: {error}"));
        }
        lines
    }

    /// Seconds until some countdown on screen changes (so the overlay redraws only then).
    pub fn seconds_to_next_change(&self) -> Option<i64> {
        let now = now_unix();
        self.states
            .iter()
            .filter(|s| s.visible)
            .flat_map(|s| s.last.iter().flat_map(|l| &l.metrics))
            .filter_map(|m| m.resets_at)
            .map(|at| util::countdown_next_change(at - now))
            .min()
            .filter(|&s| s < i64::MAX)
    }
}
