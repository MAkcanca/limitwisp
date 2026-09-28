//! `settings.json` in the config folder. Edit it to tune the opacity levels or refresh interval.

use crate::util;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Pinned corner of the overlay in physical screen pixels: whichever corner is nearest the screen edge,
    /// so the saved spot stays put however tall the content gets. `None` = default bottom-right.
    pub anchor: Option<(i32, i32)>,
    pub idle_opacity: f32,
    pub active_opacity: f32,
    pub refresh_minutes: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { anchor: None, idle_opacity: 0.4, active_opacity: 0.95, refresh_minutes: 5 }
    }
}

impl Settings {
    pub fn load() -> Settings {
        let d = Settings::default();
        let Some(v) = util::read_json(&util::config_dir().join("settings.json")) else { return d };
        let int = |key: &str| v[key].as_f64().map(|n| n as i32);
        let opacity = |key: &str, default: f32| v[key].as_f64().map(|n| (n as f32).clamp(0.05, 1.0)).unwrap_or(default);
        Settings {
            anchor: int("AnchorX").zip(int("AnchorY")),
            idle_opacity: opacity("IdleOpacity", d.idle_opacity),
            active_opacity: opacity("ActiveOpacity", d.active_opacity),
            refresh_minutes: v["RefreshMinutes"].as_u64().unwrap_or(d.refresh_minutes).max(1),
        }
    }

    pub fn save(&self) {
        let dir = util::config_dir();
        let mut v = json!({
            "IdleOpacity": self.idle_opacity,
            "ActiveOpacity": self.active_opacity,
            "RefreshMinutes": self.refresh_minutes,
        });
        if let Some((x, y)) = self.anchor {
            v["AnchorX"] = Value::from(x);
            v["AnchorY"] = Value::from(y);
        }
        if std::fs::create_dir_all(&dir).is_err() || util::write_json(&dir.join("settings.json"), &v).is_err() {
            util::log("could not save settings");
        }
    }
}
