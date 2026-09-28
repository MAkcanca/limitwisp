//! The only OS-specific part: putting the rendered bitmap on screen, input, menus, autostart.
//! Everything else (providers, HTTP, drawing, text) is shared.

/// Command-line overrides, mainly for screenshots.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Where the overlay's pinned corner goes, in physical pixels (`--anchor X,Y`).
    pub anchor: Option<(i32, i32)>,
    /// Idle opacity for this run only (`--idle-opacity 0.95` shows the clicked look).
    pub idle_opacity: Option<f32>,
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::run;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::run;

#[cfg(not(any(windows, target_os = "linux")))]
mod unsupported;
#[cfg(not(any(windows, target_os = "linux")))]
pub use unsupported::run;
