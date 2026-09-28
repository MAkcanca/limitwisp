//! Fixed sample data for `--demo` (README screenshots; trying the UI without any logins).

use super::{FetchError, Metric, Provider, Snapshot};
use crate::util::now_unix;

struct Demo {
    name: &'static str,
    plan: &'static str,
    /// (label, percent used, resets in seconds)
    metrics: &'static [(&'static str, f64, i64)],
}

impl Provider for Demo {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signed_in(&self) -> bool {
        true
    }

    fn fetch(&self) -> Result<Snapshot, FetchError> {
        let now = now_unix();
        Ok(Snapshot {
            metrics: self
                .metrics
                .iter()
                .map(|&(label, percent, secs)| Metric::new(label, percent, Some(now + secs)))
                .collect(),
            plan: Some(self.plan.into()),
        })
    }
}

const fn t(d: i64, h: i64, m: i64) -> i64 {
    d * 86400 + h * 3600 + m * 60 + 30
}

pub fn all() -> Vec<Box<dyn Provider>> {
    vec![
        Box::new(Demo {
            name: "Claude",
            plan: "Max 5x",
            metrics: const { &[("5h", 42.0, t(0, 2, 14)), ("7d", 71.0, t(4, 9, 0))] },
        }),
        Box::new(Demo {
            name: "Codex",
            plan: "Plus",
            metrics: const { &[("5h", 93.0, t(0, 0, 38)), ("7d", 55.0, t(5, 20, 0))] },
        }),
        Box::new(Demo { name: "Cursor", plan: "Pro", metrics: const { &[("mo", 23.0, t(12, 6, 0))] } }),
    ]
}
