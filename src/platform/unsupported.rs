//! macOS: the window layer isn't written yet (no Mac to test on). The shared core — providers, drawing,
//! text — already builds for macOS; what's missing is showing the bitmap: a borderless, non-activating
//! `NSPanel` at floating level whose layer contents is the bitmap, with `alphaValue` for the fade.

use super::Options;
use crate::app::App;

pub fn run(_app: App, _options: Options) -> i32 {
    eprintln!("LimitWisp: the overlay window isn't implemented on this OS yet (Windows and Linux for now).");
    1
}
