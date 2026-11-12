//! Windows: the overlay is a layered, topmost, never-activating tool window. The bitmap from `render` is
//! pushed with `UpdateLayeredWindow` and one constant alpha for the fade — the way WPF composites its
//! transparent windows. Nothing redraws unless a number, a countdown, or the opacity actually changes.

use super::Options;
use crate::app::App;
use crate::render::{self, Fonts, Rendered, Row};
use crate::text::TextEngine;
use crate::util;
use std::cell::RefCell;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Lives in the large `Win32_UI_Controls` feature; not worth enabling for one constant.
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_FETCHED: u32 = WM_APP + 1;

const TIMER_FADE: usize = 1;
const TIMER_TICK: usize = 2;
const TIMER_REFRESH: usize = 3;
const TIMER_TOOLTIP: usize = 4;

const MENU_REFRESH: usize = 1;
const MENU_STARTUP: usize = 2;
const MENU_RESET: usize = 3;
const MENU_EXIT: usize = 4;

const FADE_IN: Duration = Duration::from_millis(150);
const FADE_OUT: Duration = Duration::from_millis(450);
const TOOLTIP_DELAY_MS: u32 = 500;
const EDGE_MARGIN: f32 = 12.0;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const EMPTY_RECT: RECT = RECT { left: 0, top: 0, right: 0, bottom: 0 };

/// Opacity eased towards a target, like WPF's DoubleAnimation with a QuadraticEase (EaseOut).
struct Fade {
    from: f32,
    to: f32,
    start: Instant,
    duration: Duration,
}

impl Fade {
    fn value(&self) -> f32 {
        let t = if self.duration.is_zero() {
            1.0
        } else {
            (self.start.elapsed().as_secs_f32() / self.duration.as_secs_f32()).min(1.0)
        };
        self.from + (self.to - self.from) * (1.0 - (1.0 - t) * (1.0 - t))
    }

    fn done(&self) -> bool {
        self.start.elapsed() >= self.duration
    }
}

struct Ui {
    hwnd: HWND,
    tooltip: HWND,
    fonts: Fonts,
    text: TextEngine,
    scale: f32,
    idle_opacity: f32,
    active_opacity: f32,
    /// What's on screen now; a redraw with identical rows is skipped.
    rows: Vec<Row>,
    rendered: Option<Rendered>,
    fade: Fade,
    active: bool,
    tracking: bool,
    dragging: bool,
    /// Provider under the cursor (tooltips are per provider).
    hover: Option<usize>,
    /// Where the pinned corner goes on first show; afterwards the window keeps its position.
    initial_anchor: Option<(i32, i32)>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

// Borrow briefly. Never hold these across calls that pump messages (drag loop, menus, DestroyWindow).
fn app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.borrow_mut().as_mut().map(f))
}

fn ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.borrow_mut().as_mut().map(f))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn run(app_state: App, options: Options) -> i32 {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if !app_state.demo && already_running() {
            return 0;
        }
        let Some(fonts) = Fonts::load() else {
            util::log("no usable system font found");
            return 1;
        };
        enable_dark_menus();

        let instance = GetModuleHandleW(std::ptr::null());
        let (overlay_class, tooltip_class) = (wide("LimitWispOverlay"), wide("LimitWispTooltip"));
        let classes: [(&Vec<u16>, WNDPROC); 2] =
            [(&overlay_class, Some(wndproc)), (&tooltip_class, Some(DefWindowProcW))];
        for (class, proc) in classes {
            let wc = WNDCLASSW {
                lpfnWndProc: proc,
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
        }
        let title = wide("LimitWisp");
        let create = |class: &[u16], extra: u32| {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | extra,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        let hwnd = create(&overlay_class, 0);
        let tooltip = create(&tooltip_class, WS_EX_TRANSPARENT); // clicks pass through the tooltip
        if hwnd.is_null() {
            return 1;
        }

        let anchor = options
            .anchor
            .or(app_state.settings.anchor.filter(|&(x, y)| on_any_screen(x, y)))
            .unwrap_or_else(default_anchor);
        // Put the (still invisible) window on the anchor's monitor first so its DPI is the right one.
        SetWindowPos(hwnd, std::ptr::null_mut(), anchor.0, anchor.1, 1, 1, SWP_NOZORDER | SWP_NOACTIVATE);
        let idle = options.idle_opacity.unwrap_or(app_state.settings.idle_opacity);
        let active_opacity = app_state.settings.active_opacity;
        let refresh_minutes = app_state.settings.refresh_minutes;

        APP.with(|a| *a.borrow_mut() = Some(app_state));
        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                hwnd,
                tooltip,
                fonts,
                text: TextEngine::default(),
                scale: scale_of(hwnd),
                idle_opacity: idle,
                active_opacity,
                rows: Vec::new(),
                rendered: None,
                fade: Fade { from: idle, to: idle, start: Instant::now(), duration: Duration::ZERO },
                active: false,
                tracking: false,
                dragging: false,
                hover: None,
                initial_anchor: Some(anchor),
            })
        });

        redraw(true);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Out-of-context: delivered through this thread's message loop. The hook lives as long as the process.
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            std::ptr::null_mut(),
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        SetTimer(hwnd, TIMER_REFRESH, (refresh_minutes * 60_000) as u32, None);
        refresh(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    0
}

/// Kicks off a background refresh; its thread posts `WM_APP_FETCHED` when done.
fn refresh(hwnd: HWND) {
    let target = hwnd as isize;
    app(|a| {
        a.refresh(move || unsafe {
            PostMessageW(target as HWND, WM_APP_FETCHED, 0, 0);
        })
    });
}

fn refresh_if_stale(hwnd: HWND) {
    let target = hwnd as isize;
    app(|a| {
        a.refresh_if_stale(move || unsafe {
            PostMessageW(target as HWND, WM_APP_FETCHED, 0, 0);
        })
    });
}

/// Re-renders only if what's shown changed (or `force`), then schedules the next countdown change.
fn redraw(force: bool) {
    let Some(rows) = app(|a| a.rows()) else { return };
    let changed = ui(|u| {
        if !force && u.rows == rows && u.rendered.is_some() {
            return false;
        }
        u.rendered = Some(render::render(&rows, &u.fonts, &mut u.text, u.scale));
        u.rows = rows;
        true
    });
    if changed == Some(true) {
        present();
    }
    let (hwnd, next) = (ui(|u| u.hwnd), app(|a| a.seconds_to_next_change()).flatten());
    if let Some(hwnd) = hwnd {
        unsafe {
            match next {
                // A little slack so the timer never fires just before the second ticks over.
                Some(secs) => SetTimer(hwnd, TIMER_TICK, (secs.clamp(1, 3600) * 1000 + 50) as u32, None),
                None => KillTimer(hwnd, TIMER_TICK) as usize,
            };
        }
    }
}

/// Pushes the current bitmap at the current opacity. After the first placement it pins to the window's
/// *current* corner — never a stored position — so fades and redraws during a drag can't yank it back.
fn present() {
    ui(|u| unsafe {
        let Some(rendered) = &u.rendered else { return };
        let (w, h) = (rendered.pixmap.width() as i32, rendered.pixmap.height() as i32);
        let (x, y) = match u.initial_anchor.take() {
            Some((ax, ay)) => {
                let (right, bottom) = edges_for_point(ax, ay);
                (if right { ax - w } else { ax }, if bottom { ay - h } else { ay })
            }
            None => {
                let r = window_rect(u.hwnd);
                let (right, bottom) = pinned_edges(r);
                (if right { r.right - w } else { r.left }, if bottom { r.bottom - h } else { r.top })
            }
        };
        push_bitmap(u.hwnd, &rendered.pixmap, x, y, u.fade.value());
    });
}

/// Copies a premultiplied RGBA pixmap into a DIB and hands it to the layered window.
unsafe fn push_bitmap(hwnd: HWND, pixmap: &tiny_skia::Pixmap, x: i32, y: i32, opacity: f32) {
    unsafe {
        let (w, h) = (pixmap.width() as i32, pixmap.height() as i32);
        let screen = GetDC(std::ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down rows
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(mem, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if !dib.is_null() {
            // tiny-skia is premultiplied RGBA; layered windows take premultiplied BGRA.
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(pixmap.data().as_chunks::<4>().0) {
                d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
            }
            let old = SelectObject(mem, dib);
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let (pos, size, src) = (POINT { x, y }, SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
            UpdateLayeredWindow(hwnd, screen, &pos, &size, mem, &src, 0, &blend, ULW_ALPHA);
            SelectObject(mem, old);
            DeleteObject(dib);
        }
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
}

fn start_fade(hwnd: HWND, active: bool) {
    ui(|u| {
        u.active = active;
        let (to, duration) = if active { (u.active_opacity, FADE_IN) } else { (u.idle_opacity, FADE_OUT) };
        u.fade = Fade { from: u.fade.value(), to, start: Instant::now(), duration };
    });
    unsafe { SetTimer(hwnd, TIMER_FADE, 15, None) };
}

// ---- Placement ---------------------------------------------------------------------------------------

/// Windows can push a topmost window under normal ones (fullscreen apps, show desktop) while leaving
/// `WS_EX_TOPMOST` set, and a never-activating window never gets raised again on its own. So re-assert
/// it; the tooltip goes last so it stays above the overlay.
fn raise() {
    let Some((hwnd, tooltip)) = ui(|u| (u.hwnd, u.tooltip)) else { return };
    for w in [hwnd, tooltip] {
        unsafe { SetWindowPos(w, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    raise();
}

fn scale_of(hwnd: HWND) -> f32 {
    unsafe { GetDpiForWindow(hwnd).max(96) as f32 / 96.0 }
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut r = EMPTY_RECT;
    unsafe { GetWindowRect(hwnd, &mut r) };
    r
}

fn work_area(monitor: HMONITOR) -> RECT {
    let mut info =
        MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, rcMonitor: EMPTY_RECT, rcWork: EMPTY_RECT, dwFlags: 0 };
    unsafe { GetMonitorInfoW(monitor, &mut info) };
    info.rcWork
}

/// Which edges stay fixed as the content resizes: those on the side of the screen the window is on.
fn pinned_edges(r: RECT) -> (bool, bool) {
    let area = work_area(unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST) });
    ((r.left + r.right) / 2 > (area.left + area.right) / 2, (r.top + r.bottom) / 2 > (area.top + area.bottom) / 2)
}

fn edges_for_point(x: i32, y: i32) -> (bool, bool) {
    let area = work_area(unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) });
    (x > (area.left + area.right) / 2, y > (area.top + area.bottom) / 2)
}

/// Bottom-right corner of the primary work area, inset by the margin.
fn default_anchor() -> (i32, i32) {
    let area = work_area(unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) });
    let margin = (EDGE_MARGIN * unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0).round() as i32;
    (area.right - margin, area.bottom - margin)
}

/// Guards against a saved position on a monitor that's since been unplugged. The anchor can sit exactly
/// on a screen's far edge (just outside it), so probe both sides.
fn on_any_screen(x: i32, y: i32) -> bool {
    [-2, 2].iter().any(|d| !unsafe { MonitorFromPoint(POINT { x: x + d, y: y + d }, MONITOR_DEFAULTTONULL) }.is_null())
}

/// Saves the pinned corner (so the spot survives content changes and restarts). Not in demo mode.
fn save_anchor(hwnd: HWND) {
    let r = window_rect(hwnd);
    let (right, bottom) = pinned_edges(r);
    let anchor = (if right { r.right } else { r.left }, if bottom { r.bottom } else { r.top });
    app(|a| {
        a.settings.anchor = Some(anchor);
        if !a.demo {
            a.settings.save();
        }
    });
}

fn reset_position() {
    app(|a| {
        a.settings.anchor = None;
        if !a.demo {
            a.settings.save();
        }
    });
    ui(|u| u.initial_anchor = Some(default_anchor()));
    present();
}

fn cursor_inside(hwnd: HWND) -> bool {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    let r = window_rect(hwnd);
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

// ---- Tooltip -----------------------------------------------------------------------------------------

fn hide_tooltip(hwnd: HWND) {
    unsafe { KillTimer(hwnd, TIMER_TOOLTIP) };
    ui(|u| unsafe { ShowWindow(u.tooltip, SW_HIDE) });
}

fn show_tooltip() {
    let Some(source) = ui(|u| u.hover).flatten() else { return };
    let Some(lines) = app(|a| a.tooltip(source, local_time)) else { return };
    ui(|u| unsafe {
        let pixmap = render::render_tooltip(&lines, &u.fonts, &mut u.text, u.scale);
        let (w, h) = (pixmap.width() as i32, pixmap.height() as i32);
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p);
        let area = work_area(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST));
        let gap = (20.0 * u.scale) as i32;
        // Below the pointer like a WPF ToolTip, flipped above when there's no room (the usual case here).
        let y = if p.y + gap + h > area.bottom { p.y - h - (4.0 * u.scale) as i32 } else { p.y + gap };
        let x = p.x.min(area.right - w).max(area.left);
        push_bitmap(u.tooltip, &pixmap, x, y, 1.0);
        ShowWindow(u.tooltip, SW_SHOWNOACTIVATE);
        SetWindowPos(u.tooltip, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    });
}

fn update_hover(hwnd: HWND, y: i32) {
    let source = ui(|u| {
        let rendered = u.rendered.as_ref()?;
        let row = rendered.row_bounds.iter().position(|&(top, bottom)| y >= top && y < bottom)?;
        u.rows.get(row)?.source
    })
    .flatten();
    let changed = ui(|u| std::mem::replace(&mut u.hover, source) != source) == Some(true);
    if changed {
        hide_tooltip(hwnd);
        if source.is_some() {
            unsafe { SetTimer(hwnd, TIMER_TOOLTIP, TOOLTIP_DELAY_MS, None) };
        }
    }
}

// ---- Menu, autostart, single instance ----------------------------------------------------------------

fn show_menu(hwnd: HWND) {
    unsafe {
        let demo = app(|a| a.demo).unwrap_or(false);
        let startup = startup_enabled();
        let menu = CreatePopupMenu();
        let items = [
            (MENU_REFRESH, "Refresh now", MF_STRING),
            (
                MENU_STARTUP,
                "Start with Windows",
                MF_STRING | if startup { MF_CHECKED } else { 0 } | if demo { MF_GRAYED } else { 0 },
            ),
            (MENU_RESET, "Reset position", MF_STRING),
            (0, "", MF_SEPARATOR),
            (MENU_EXIT, "Exit", MF_STRING),
        ];
        let labels: Vec<Vec<u16>> = items.iter().map(|i| wide(i.1)).collect();
        for (item, label) in items.iter().zip(&labels) {
            AppendMenuW(menu, item.2, item.0, label.as_ptr());
        }
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p);
        // A popup menu only closes on outside clicks if its owner is foreground; hand focus back afterwards.
        let previous = GetForegroundWindow();
        SetForegroundWindow(hwnd);
        let cmd =
            TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, p.x, p.y, 0, hwnd, std::ptr::null())
                as usize;
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        if GetForegroundWindow() == hwnd && !previous.is_null() {
            SetForegroundWindow(previous);
        }
        match cmd {
            MENU_REFRESH => refresh(hwnd),
            MENU_STARTUP => set_startup(!startup),
            MENU_RESET => reset_position(),
            MENU_EXIT => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

fn startup_enabled() -> bool {
    let (key, name) = (wide(RUN_KEY), wide("LimitWisp"));
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == ERROR_SUCCESS
    }
}

fn set_startup(enable: bool) {
    let (key, name) = (wide(RUN_KEY), wide("LimitWisp"));
    unsafe {
        if enable {
            let Ok(exe) = std::env::current_exe() else { return };
            let value = wide(&format!("\"{}\"", exe.display()));
            let bytes = (value.len() * 2) as u32;
            RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr().cast(), bytes);
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr());
        }
    }
}

fn already_running() -> bool {
    let name = wide(r"Local\LimitWisp.SingleInstance");
    // The handle is intentionally kept open for the life of the process.
    unsafe { !CreateMutexW(std::ptr::null(), 1, name.as_ptr()).is_null() && GetLastError() == ERROR_ALREADY_EXISTS }
}

/// Dark context menus to match the overlay. uxtheme's `SetPreferredAppMode` (ordinal 135) and
/// `FlushMenuThemes` (136) are undocumented but stable since Windows 10 1903; absent → light menus.
fn enable_dark_menus() {
    unsafe {
        let name = wide("uxtheme.dll");
        let uxtheme = LoadLibraryW(name.as_ptr());
        if uxtheme.is_null() {
            return;
        }
        if let Some(set_mode) = GetProcAddress(uxtheme, 135 as _) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
            set_mode(2); // ForceDark
        }
        if let Some(flush) = GetProcAddress(uxtheme, 136 as _) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(flush);
            flush();
        }
    }
}

/// Local wall-clock time as `HH:MM`.
pub fn local_time(unix: i64) -> String {
    let ticks = (unix as u64).wrapping_mul(10_000_000).wrapping_add(116_444_736_000_000_000);
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let (mut utc, mut local) = (std::mem::zeroed::<SYSTEMTIME>(), std::mem::zeroed::<SYSTEMTIME>());
        if FileTimeToSystemTime(&file_time, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return String::new();
        }
        format!("{:02}:{:02}", local.wHour, local.wMinute)
    }
}

// ---- Window procedure --------------------------------------------------------------------------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
            WM_MOUSEMOVE => {
                if ui(|u| !u.tracking) == Some(true) {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let ok = TrackMouseEvent(&mut tme) != 0;
                    ui(|u| u.tracking = ok);
                }
                update_hover(hwnd, ((lparam >> 16) & 0xFFFF) as i16 as i32); // client y
                return 0;
            }
            WM_MOUSELEAVE => {
                hide_tooltip(hwnd);
                let fade_out = ui(|u| {
                    u.tracking = false;
                    u.hover = None;
                    u.active && !u.dragging
                });
                if fade_out == Some(true) {
                    start_fade(hwnd, false);
                }
                return 0;
            }
            WM_LBUTTONDOWN => {
                hide_tooltip(hwnd);
                start_fade(hwnd, true);
                let before = window_rect(hwnd);
                // Hand the drag to the system move loop; SendMessage returns when the button is released.
                ui(|u| u.dragging = true);
                ReleaseCapture();
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
                ui(|u| {
                    u.dragging = false;
                    u.tracking = false; // the move loop cancels leave-tracking; re-arm on the next move
                });
                let after = window_rect(hwnd);
                if (after.left, after.top) != (before.left, before.top) {
                    save_anchor(hwnd);
                } else {
                    refresh_if_stale(hwnd);
                }
                if !cursor_inside(hwnd) {
                    start_fade(hwnd, false);
                }
                return 0;
            }
            WM_RBUTTONUP => {
                hide_tooltip(hwnd);
                show_menu(hwnd);
                return 0;
            }
            WM_TIMER => {
                match wparam {
                    TIMER_FADE => {
                        present();
                        if ui(|u| u.fade.done()) == Some(true) {
                            KillTimer(hwnd, TIMER_FADE);
                        }
                    }
                    TIMER_TICK => {
                        KillTimer(hwnd, TIMER_TICK);
                        raise(); // catches demotions with no foreground change (e.g. leaving fullscreen)
                        redraw(false);
                    }
                    TIMER_REFRESH => refresh(hwnd),
                    TIMER_TOOLTIP => {
                        KillTimer(hwnd, TIMER_TOOLTIP);
                        show_tooltip();
                    }
                    _ => {}
                }
                return 0;
            }
            WM_APP_FETCHED => {
                if app(|a| a.apply_updates()) == Some(true) {
                    redraw(false);
                }
                return 0;
            }
            WM_DPICHANGED => {
                ui(|u| u.scale = ((wparam >> 16) & 0xFFFF) as f32 / 96.0);
                redraw(true);
                return 0;
            }
            WM_POWERBROADCAST if wparam == PBT_APMRESUMEAUTOMATIC as WPARAM => {
                refresh(hwnd); // numbers are stale after sleep
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
