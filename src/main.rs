//! LimitWisp: a small translucent overlay showing how much of your AI coding plan limits you've used.
//!
//! `--demo` shows sample data; `--anchor X,Y` and `--idle-opacity N` override placement and opacity for
//! one run (used for screenshots).
#![cfg_attr(windows, windows_subsystem = "windows")]
// Until the macOS window layer exists, most of the app is unused there.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

mod app;
mod http;
mod platform;
mod providers;
mod render;
mod settings;
mod text;
mod util;

fn main() {
    std::panic::set_hook(Box::new(|info| util::log(&format!("panic: {info}"))));

    let args: Vec<String> = std::env::args().collect();
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let options = platform::Options {
        anchor: value("--anchor").and_then(|v| {
            let (x, y) = v.split_once(',')?;
            Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
        }),
        idle_opacity: value("--idle-opacity").and_then(|v| v.parse().ok()),
    };
    let demo = args.iter().any(|a| a == "--demo");

    let app = app::App::new(settings::Settings::load(), demo);
    std::process::exit(platform::run(app, options));
}
