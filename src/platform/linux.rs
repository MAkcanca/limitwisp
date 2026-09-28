//! Linux: X11 — and GNOME/KDE Wayland sessions through XWayland. The overlay is a 32-bit ARGB
//! override-redirect window (no decorations, no taskbar entry, never takes focus), so a compositor shows
//! it translucent. The bitmap from `render` is uploaded with `PutImage`, pre-multiplied by the fade
//! opacity. The loop sleeps in `poll()` until an X event or the next timer: idle costs nothing.

use super::Options;
use crate::app::App;
use crate::render::{self, Fonts, MenuItem, Rendered, Row};
use crate::text::TextEngine;
use crate::util;
use std::cell::Cell;
use std::error::Error;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const FADE_IN: Duration = Duration::from_millis(150);
const FADE_OUT: Duration = Duration::from_millis(450);
const FADE_FRAME: Duration = Duration::from_millis(15);
const TOOLTIP_DELAY: Duration = Duration::from_millis(500);
const EDGE_MARGIN: f32 = 12.0;
/// Pointer travel (px) before a press becomes a drag rather than a click.
const DRAG_THRESHOLD: i32 = 3;

type Res<T = ()> = Result<T, Box<dyn Error>>;
/// x, y, width, height in root-window pixels.
type Area = (i32, i32, i32, i32);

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

    fn running(&self) -> bool {
        self.start.elapsed() < self.duration
    }
}

/// One of our windows plus what we last showed in it (re-sent on Expose).
struct Surface {
    id: Window,
    pos: (i32, i32),
    size: (u32, u32),
    mapped: bool,
    shown: Option<(Pixmap, f32)>,
}

struct Drag {
    start_pointer: (i32, i32),
    start_pos: (i32, i32),
    moved: bool,
}

struct Menu {
    items: Vec<MenuItem>,
    actions: Vec<Action>,
    hover: Option<usize>,
    bounds: Vec<Option<(i32, i32)>>,
}

#[derive(Clone, Copy)]
enum Action {
    Refresh,
    ToggleAutostart,
    ResetPosition,
    Exit,
    None,
}

struct Overlay {
    conn: Arc<RustConnection>,
    root: Window,
    gc: Gcontext,
    wake_atom: Atom,
    workarea_atom: Atom,
    main: Surface,
    tooltip: Surface,
    menu_surface: Surface,
    app: App,
    fonts: Fonts,
    text: TextEngine,
    scale: f32,
    idle_opacity: f32,
    active_opacity: f32,
    rows: Vec<Row>,
    rendered: Option<Rendered>,
    fade: Fade,
    active: bool,
    drag: Option<Drag>,
    hover: Option<usize>,
    menu: Option<Menu>,
    tooltip_due: Option<Instant>,
    tick_due: Option<Instant>,
    refresh_due: Instant,
    refresh_every: Duration,
    initial_anchor: Option<(i32, i32)>,
    last_raise: Instant,
    /// `_NET_WORKAREA`, re-read at most every few seconds (it's consulted on every fade frame).
    work_area_cache: Cell<Option<(Instant, Area)>>,
    quit: bool,
}

pub fn run(app: App, options: Options) -> i32 {
    // One instance per user (demo runs are exempt, like on Windows). Held until exit.
    let _lock = if app.demo {
        None
    } else {
        match single_instance_lock() {
            Some(lock) => Some(lock),
            None => return 0,
        }
    };
    let Some(fonts) = Fonts::load() else {
        eprintln!("LimitWisp: no usable font found (install Noto Sans or DejaVu Sans).");
        return 1;
    };
    match Overlay::new(app, fonts, options).and_then(|o| o.run()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("LimitWisp: {e}");
            util::log(&format!("x11: {e}"));
            1
        }
    }
}

impl Overlay {
    fn new(app: App, fonts: Fonts, options: Options) -> Res<Overlay> {
        let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("can't open the X display ({e})"))?;
        let conn = Arc::new(conn);
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        // Translucency needs a 32-bit ARGB visual (and a running compositor to blend it).
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| &d.visuals)
            .find(|v| v.class == VisualClass::TRUE_COLOR)
            .ok_or("no 32-bit ARGB visual (is a compositor running?)")?
            .visual_id;
        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)?;

        let atom = |name: &[u8]| -> Res<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        let (wake_atom, workarea_atom) = (atom(b"LIMITWISP_WAKE")?, atom(b"_NET_WORKAREA")?);
        let (window_type, class_atom) = (atom(b"_NET_WM_WINDOW_TYPE")?, AtomEnum::WM_CLASS);

        let pointer = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let mut surfaces = Vec::new();
        for (events, kind) in [
            (
                pointer | EventMask::LEAVE_WINDOW | EventMask::EXPOSURE | EventMask::VISIBILITY_CHANGE,
                &b"_NET_WM_WINDOW_TYPE_DOCK"[..],
            ),
            (EventMask::EXPOSURE, b"_NET_WM_WINDOW_TYPE_TOOLTIP"),
            (pointer | EventMask::EXPOSURE, b"_NET_WM_WINDOW_TYPE_POPUP_MENU"),
        ] {
            let id = conn.generate_id()?;
            let aux = CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap)
                .override_redirect(1)
                .event_mask(events);
            conn.create_window(32, id, root, 0, 0, 1, 1, 0, WindowClass::INPUT_OUTPUT, visual, &aux)?;
            // Hints for compositors (shadows/animations) and window-matching rules.
            conn.change_property32(PropMode::REPLACE, id, window_type, AtomEnum::ATOM, &[atom(kind)?])?;
            conn.change_property8(PropMode::REPLACE, id, class_atom, AtomEnum::STRING, b"limitwisp\0LimitWisp\0")?;
            surfaces.push(Surface { id, pos: (0, 0), size: (1, 1), mapped: false, shown: None });
        }
        let menu_surface = surfaces.pop().unwrap();
        let tooltip = surfaces.pop().unwrap();
        let main = surfaces.pop().unwrap();
        let gc = conn.generate_id()?;
        conn.create_gc(gc, main.id, &CreateGCAux::new())?;

        let scale = xft_scale(&conn, root);
        let idle = options.idle_opacity.unwrap_or(app.settings.idle_opacity);
        let refresh_every = Duration::from_secs(app.settings.refresh_minutes * 60);
        let mut overlay = Overlay {
            conn,
            root,
            gc,
            wake_atom,
            workarea_atom,
            main,
            tooltip,
            menu_surface,
            active_opacity: app.settings.active_opacity,
            fonts,
            text: TextEngine::default(),
            scale,
            idle_opacity: idle,
            rows: Vec::new(),
            rendered: None,
            fade: Fade { from: idle, to: idle, start: Instant::now(), duration: Duration::ZERO },
            active: false,
            drag: None,
            hover: None,
            menu: None,
            tooltip_due: None,
            tick_due: None,
            refresh_due: Instant::now() + refresh_every,
            refresh_every,
            initial_anchor: None,
            last_raise: Instant::now(),
            work_area_cache: Cell::new(None),
            quit: false,
            app,
        };
        let saved = overlay.app.settings.anchor.filter(|&a| overlay.on_screen(a));
        overlay.initial_anchor = Some(options.anchor.or(saved).unwrap_or_else(|| overlay.default_anchor()));
        Ok(overlay)
    }

    fn run(mut self) -> Res {
        self.redraw(true)?;
        self.refresh();
        let fd = self.conn.stream().as_raw_fd();
        while !self.quit {
            while let Some(event) = self.conn.poll_for_event()? {
                self.handle(event)?;
            }
            self.run_timers()?;
            // Handlers may have read events while waiting for replies; drain them before sleeping.
            while let Some(event) = self.conn.poll_for_event()? {
                self.handle(event)?;
            }
            self.conn.flush()?;
            if self.quit {
                break;
            }
            let timeout = self
                .next_deadline()
                .map_or(-1, |d| d.saturating_duration_since(Instant::now()).as_millis().min(3_600_000) as i32);
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut pfd, 1, timeout) };
        }
        Ok(())
    }

    fn next_deadline(&self) -> Option<Instant> {
        let fade = self.fade.running().then(|| Instant::now() + FADE_FRAME);
        [fade, self.tooltip_due, self.tick_due, Some(self.refresh_due)].into_iter().flatten().min()
    }

    fn run_timers(&mut self) -> Res {
        let now = Instant::now();
        if self.fade.running()
            || self.main.shown.as_ref().is_some_and(|s| (s.1 - self.fade.value()).abs() > f32::EPSILON)
        {
            self.present()?;
        }
        if self.tooltip_due.is_some_and(|d| d <= now) {
            self.tooltip_due = None;
            self.show_tooltip()?;
        }
        if self.tick_due.is_some_and(|d| d <= now) {
            self.tick_due = None;
            self.redraw(false)?;
        }
        if self.refresh_due <= now {
            self.refresh_due = now + self.refresh_every;
            self.refresh();
        }
        Ok(())
    }

    // ---- Data -------------------------------------------------------------------------------------------

    /// Background refresh; its thread wakes this loop with a ClientMessage to our own window.
    fn refresh(&mut self) {
        let (conn, window, atom) = (self.conn.clone(), self.main.id, self.wake_atom);
        self.app.refresh(move || {
            let event = ClientMessageEvent::new(32, window, atom, [0u32; 5]);
            let _ = conn.send_event(false, window, EventMask::NO_EVENT, event);
            let _ = conn.flush();
        });
    }

    /// Re-renders only if what's shown changed (or `force`), then schedules the next countdown change.
    fn redraw(&mut self, force: bool) -> Res {
        let rows = self.app.rows();
        if force || self.rows != rows || self.rendered.is_none() {
            self.rendered = Some(render::render(&rows, &self.fonts, &mut self.text, self.scale));
            self.rows = rows;
            self.present()?;
        }
        self.tick_due = self
            .app
            .seconds_to_next_change()
            .map(|s| Instant::now() + Duration::from_secs(s.clamp(1, 3600) as u64) + Duration::from_millis(50));
        Ok(())
    }

    // ---- Drawing ----------------------------------------------------------------------------------------

    /// Shows the overlay bitmap at the current opacity. After the first placement it pins to the window's
    /// current corner — never a stored position — so redraws during a drag can't yank it back.
    fn present(&mut self) -> Res {
        let Some(rendered) = &self.rendered else { return Ok(()) };
        let (w, h) = (rendered.pixmap.width() as i32, rendered.pixmap.height() as i32);
        let (x, y) = match self.initial_anchor.take() {
            Some((ax, ay)) => {
                let (right, bottom) = self.edges_for_point(ax, ay);
                (if right { ax - w } else { ax }, if bottom { ay - h } else { ay })
            }
            None => {
                let (px, py) = self.main.pos;
                let (pw, ph) = (self.main.size.0 as i32, self.main.size.1 as i32);
                let (right, bottom) = self.edges_for_point(px + pw / 2, py + ph / 2);
                (if right { px + pw - w } else { px }, if bottom { py + ph - h } else { py })
            }
        };
        let (pixmap, opacity) = (rendered.pixmap.clone(), self.fade.value());
        let (conn, gc) = (self.conn.clone(), self.gc);
        show(&conn, gc, &mut self.main, pixmap, (x, y), opacity)
    }

    fn start_fade(&mut self, active: bool) {
        self.active = active;
        let (to, duration) = if active { (self.active_opacity, FADE_IN) } else { (self.idle_opacity, FADE_OUT) };
        self.fade = Fade { from: self.fade.value(), to, start: Instant::now(), duration };
    }

    fn show_tooltip(&mut self) -> Res {
        let Some(source) = self.hover else { return Ok(()) };
        let lines = self.app.tooltip(source, local_time);
        let pixmap = render::render_tooltip(&lines, &self.fonts, &mut self.text, self.scale);
        let (w, h) = (pixmap.width() as i32, pixmap.height() as i32);
        let pointer = self.conn.query_pointer(self.root)?.reply()?;
        let (px, py) = (pointer.root_x as i32, pointer.root_y as i32);
        let (ax, ay, aw, ah) = self.work_area();
        let gap = (20.0 * self.scale) as i32;
        // Below the pointer, flipped above when there's no room (the usual case for a bottom overlay).
        let y = if py + gap + h > ay + ah { py - h - (4.0 * self.scale) as i32 } else { py + gap };
        let x = px.min(ax + aw - w).max(ax);
        let (conn, gc) = (self.conn.clone(), self.gc);
        show(&conn, gc, &mut self.tooltip, pixmap, (x, y), 1.0)
    }

    fn hide_tooltip(&mut self) -> Res {
        self.tooltip_due = None;
        hide(&self.conn, &mut self.tooltip)
    }

    // ---- Menu -------------------------------------------------------------------------------------------

    fn open_menu(&mut self, at: (i32, i32)) -> Res {
        self.hide_tooltip()?;
        let autostart = autostart_enabled();
        let demo = self.app.demo;
        let entries = [
            ("Refresh now", false, true, false, Action::Refresh),
            ("Start at login", autostart, !demo, false, Action::ToggleAutostart),
            ("Reset position", false, true, false, Action::ResetPosition),
            ("", false, false, true, Action::None),
            ("Exit", false, true, false, Action::Exit),
        ];
        let items = entries
            .iter()
            .map(|&(label, checked, enabled, separator, _)| MenuItem { label, checked, enabled, separator })
            .collect();
        let actions = entries.iter().map(|e| e.4).collect();
        self.menu = Some(Menu { items, actions, hover: None, bounds: Vec::new() });
        self.draw_menu(Some(at))?;
        // Grab the pointer so a click anywhere else closes the menu.
        self.conn
            .grab_pointer(
                true,
                self.menu_surface.id,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )?
            .reply()?;
        Ok(())
    }

    fn draw_menu(&mut self, at: Option<(i32, i32)>) -> Res {
        let Some(menu) = &mut self.menu else { return Ok(()) };
        let rendered = render::render_menu(&menu.items, menu.hover, &self.fonts, &mut self.text, self.scale);
        menu.bounds = rendered.item_bounds;
        let (w, h) = (rendered.pixmap.width() as i32, rendered.pixmap.height() as i32);
        let pos = match at {
            Some((px, py)) => {
                let (ax, ay, aw, ah) = self.work_area();
                let x = if px + w > ax + aw { px - w } else { px };
                let y = if py + h > ay + ah { py - h } else { py };
                (x.max(ax), y.max(ay))
            }
            None => self.menu_surface.pos,
        };
        let (conn, gc) = (self.conn.clone(), self.gc);
        show(&conn, gc, &mut self.menu_surface, rendered.pixmap, pos, 1.0)
    }

    fn close_menu(&mut self) -> Res {
        self.menu = None;
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
        hide(&self.conn, &mut self.menu_surface)
    }

    fn menu_item_at(&self, root: (i32, i32)) -> Option<usize> {
        let menu = self.menu.as_ref()?;
        let (x, y) = (root.0 - self.menu_surface.pos.0, root.1 - self.menu_surface.pos.1);
        if x < 0 || x >= self.menu_surface.size.0 as i32 {
            return None;
        }
        menu.bounds
            .iter()
            .position(|b| b.is_some_and(|(top, bottom)| y >= top && y < bottom))
            .filter(|&i| menu.items[i].enabled)
    }

    fn run_action(&mut self, action: Action) -> Res {
        match action {
            Action::Refresh => self.refresh(),
            Action::ToggleAutostart => set_autostart(!autostart_enabled()),
            Action::ResetPosition => {
                self.app.settings.anchor = None;
                if !self.app.demo {
                    self.app.settings.save();
                }
                self.initial_anchor = Some(self.default_anchor());
                self.present()?;
            }
            Action::Exit => self.quit = true,
            Action::None => {}
        }
        Ok(())
    }

    // ---- Events -----------------------------------------------------------------------------------------

    fn handle(&mut self, event: Event) -> Res {
        match event {
            Event::Expose(e) => {
                let (conn, gc) = (self.conn.clone(), self.gc);
                for surface in [&mut self.main, &mut self.tooltip, &mut self.menu_surface] {
                    if surface.id == e.window && e.count == 0 {
                        resend(&conn, gc, surface)?;
                    }
                }
            }
            Event::ClientMessage(e) if e.type_ == self.wake_atom => {
                if self.app.apply_updates() {
                    self.redraw(false)?;
                }
            }
            // Menu open: every pointer event arrives here through the grab.
            Event::MotionNotify(e) if self.menu.is_some() => {
                let hover = self.menu_item_at((e.root_x as i32, e.root_y as i32));
                if let Some(menu) = &mut self.menu
                    && menu.hover != hover
                {
                    menu.hover = hover;
                    self.draw_menu(None)?;
                }
            }
            Event::ButtonPress(e) if self.menu.is_some() => {
                if self.menu_item_at((e.root_x as i32, e.root_y as i32)).is_none() {
                    self.close_menu()?; // click outside (or on a separator) closes it
                }
            }
            Event::ButtonRelease(e) if self.menu.is_some() => {
                if let Some(i) = self.menu_item_at((e.root_x as i32, e.root_y as i32)) {
                    let action = self.menu.as_ref().map_or(Action::None, |m| m.actions[i]);
                    self.close_menu()?;
                    self.run_action(action)?;
                }
            }
            Event::ButtonPress(e) if e.event == self.main.id && e.detail == 1 => {
                self.hide_tooltip()?;
                self.start_fade(true);
                self.drag = Some(Drag {
                    start_pointer: (e.root_x as i32, e.root_y as i32),
                    start_pos: self.main.pos,
                    moved: false,
                });
            }
            Event::ButtonRelease(e) if e.event == self.main.id && e.detail == 3 => {
                self.open_menu((e.root_x as i32, e.root_y as i32))?;
            }
            Event::MotionNotify(e) if self.drag.is_some() => {
                let drag = self.drag.as_mut().unwrap();
                let (dx, dy) = (e.root_x as i32 - drag.start_pointer.0, e.root_y as i32 - drag.start_pointer.1);
                if drag.moved || dx.abs() + dy.abs() > DRAG_THRESHOLD {
                    drag.moved = true;
                    let pos = (drag.start_pos.0 + dx, drag.start_pos.1 + dy);
                    self.conn.configure_window(self.main.id, &ConfigureWindowAux::new().x(pos.0).y(pos.1))?;
                    self.main.pos = pos;
                }
            }
            Event::ButtonRelease(e) if e.event == self.main.id && e.detail == 1 => {
                if let Some(drag) = self.drag.take() {
                    if drag.moved {
                        self.save_anchor();
                    } else {
                        let (conn, window, atom) = (self.conn.clone(), self.main.id, self.wake_atom);
                        self.app.refresh_if_stale(move || {
                            let _ = conn.send_event(
                                false,
                                window,
                                EventMask::NO_EVENT,
                                ClientMessageEvent::new(32, window, atom, [0u32; 5]),
                            );
                            let _ = conn.flush();
                        });
                    }
                }
                let (x, y) = (e.event_x as i32, e.event_y as i32);
                let (w, h) = (self.main.size.0 as i32, self.main.size.1 as i32);
                if x < 0 || y < 0 || x >= w || y >= h {
                    self.start_fade(false);
                }
            }
            Event::MotionNotify(e) if e.event == self.main.id => {
                let source = self.rendered.as_ref().and_then(|r| {
                    let row = r
                        .row_bounds
                        .iter()
                        .position(|&(top, bottom)| (e.event_y as i32) >= top && (e.event_y as i32) < bottom)?;
                    self.rows.get(row)?.source
                });
                if source != self.hover {
                    self.hover = source;
                    self.hide_tooltip()?;
                    self.tooltip_due = source.map(|_| Instant::now() + TOOLTIP_DELAY);
                }
            }
            Event::LeaveNotify(e) if e.event == self.main.id && e.mode == NotifyMode::NORMAL => {
                self.hover = None;
                self.hide_tooltip()?;
                if self.active && self.drag.is_none() && self.menu.is_none() {
                    self.start_fade(false);
                }
            }
            // Keep floating above other windows, without fighting another always-on-top app.
            Event::VisibilityNotify(e)
                if e.window == self.main.id
                    && e.state != Visibility::UNOBSCURED
                    && self.menu.is_none()
                    && !self.tooltip.mapped
                    && self.last_raise.elapsed() > Duration::from_secs(1) =>
            {
                self.last_raise = Instant::now();
                self.conn.configure_window(self.main.id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
            }
            _ => {}
        }
        Ok(())
    }

    // ---- Placement --------------------------------------------------------------------------------------

    /// `_NET_WORKAREA` (screen minus panels) as x, y, width, height; the whole screen if unavailable.
    fn work_area(&self) -> Area {
        if let Some((at, area)) = self.work_area_cache.get()
            && at.elapsed() < Duration::from_secs(5)
        {
            return area;
        }
        let area = self.query_work_area();
        self.work_area_cache.set(Some((Instant::now(), area)));
        area
    }

    fn query_work_area(&self) -> Area {
        let from_wm = self
            .conn
            .get_property(false, self.root, self.workarea_atom, AtomEnum::CARDINAL, 0, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect::<Vec<u32>>()))
            .filter(|v| v.len() == 4 && v[2] > 0 && v[3] > 0);
        match from_wm {
            Some(v) => (v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32),
            None => {
                let s = &self.conn.setup().roots[0];
                (0, 0, s.width_in_pixels as i32, s.height_in_pixels as i32)
            }
        }
    }

    /// Which edges stay fixed as the content resizes: those on the side of the screen the point is on.
    fn edges_for_point(&self, x: i32, y: i32) -> (bool, bool) {
        let (ax, ay, aw, ah) = self.work_area();
        (x > ax + aw / 2, y > ay + ah / 2)
    }

    fn default_anchor(&self) -> (i32, i32) {
        let (ax, ay, aw, ah) = self.work_area();
        let margin = (EDGE_MARGIN * self.scale).round() as i32;
        (ax + aw - margin, ay + ah - margin)
    }

    fn on_screen(&self, (x, y): (i32, i32)) -> bool {
        let s = &self.conn.setup().roots[0];
        (0..=s.width_in_pixels as i32).contains(&x) && (0..=s.height_in_pixels as i32).contains(&y)
    }

    fn save_anchor(&mut self) {
        let (x, y) = self.main.pos;
        let (w, h) = (self.main.size.0 as i32, self.main.size.1 as i32);
        let (right, bottom) = self.edges_for_point(x + w / 2, y + h / 2);
        self.app.settings.anchor = Some((if right { x + w } else { x }, if bottom { y + h } else { y }));
        if !self.app.demo {
            self.app.settings.save();
        }
    }
}

// ---- Surfaces -----------------------------------------------------------------------------------------

/// Moves/resizes a surface if needed, uploads the bitmap at `opacity`, and maps it.
fn show(
    conn: &RustConnection,
    gc: Gcontext,
    surface: &mut Surface,
    pixmap: Pixmap,
    pos: (i32, i32),
    opacity: f32,
) -> Res {
    let size = (pixmap.width(), pixmap.height());
    if surface.pos != pos || surface.size != size {
        let aux = ConfigureWindowAux::new().x(pos.0).y(pos.1).width(size.0).height(size.1);
        conn.configure_window(surface.id, &aux)?;
        surface.pos = pos;
        surface.size = size;
    }
    if !surface.mapped {
        conn.map_window(surface.id)?;
        conn.configure_window(surface.id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        surface.mapped = true;
    }
    surface.shown = Some((pixmap, opacity));
    resend(conn, gc, surface)
}

fn hide(conn: &RustConnection, surface: &mut Surface) -> Res {
    if surface.mapped {
        conn.unmap_window(surface.id)?;
        surface.mapped = false;
    }
    Ok(())
}

/// Uploads the surface's bitmap: premultiplied RGBA → premultiplied BGRA scaled by the opacity, in bands
/// that fit the server's maximum request size.
fn resend(conn: &RustConnection, gc: Gcontext, surface: &Surface) -> Res {
    let Some((pixmap, opacity)) = &surface.shown else { return Ok(()) };
    let (w, h) = (pixmap.width() as usize, pixmap.height() as usize);
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    let mut data = Vec::with_capacity(w * h * 4);
    for &[r, g, b, a] in pixmap.data().as_chunks::<4>().0 {
        data.extend([b, g, r, a].map(|c| (c as u32 * alpha / 255) as u8));
    }
    let stride = w * 4;
    let rows_per_band = (conn.maximum_request_bytes().saturating_sub(64) / stride).max(1);
    for top in (0..h).step_by(rows_per_band) {
        let rows = rows_per_band.min(h - top);
        let band = &data[top * stride..(top + rows) * stride];
        conn.put_image(ImageFormat::Z_PIXMAP, surface.id, gc, w as u16, rows as u16, 0, top as i16, 0, 32, band)?;
    }
    Ok(())
}

// ---- System integration -------------------------------------------------------------------------------

/// Display scale from `Xft.dpi` (what GNOME/KDE set for HiDPI), 1.0 if unset.
fn xft_scale(conn: &RustConnection, root: Window) -> f32 {
    let resources = conn
        .get_property(false, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 1 << 16)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default();
    resources
        .lines()
        .find_map(|l| l.strip_prefix("Xft.dpi:"))
        .and_then(|v| v.trim().parse::<f32>().ok())
        .map_or(1.0, |dpi| (dpi / 96.0).clamp(1.0, 4.0))
}

fn single_instance_lock() -> Option<std::fs::File> {
    let dir = util::config_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let file =
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("instance.lock")).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn autostart_path() -> std::path::PathBuf {
    util::env_dir("XDG_CONFIG_HOME")
        .unwrap_or_else(|| util::home_dir().join(".config"))
        .join("autostart/limitwisp.desktop")
}

fn autostart_enabled() -> bool {
    autostart_path().exists()
}

/// A freedesktop autostart entry (honoured by GNOME, KDE, Xfce and most other desktops).
fn set_autostart(enable: bool) {
    let path = autostart_path();
    if !enable {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=LimitWisp\nComment=AI plan usage overlay\nExec=\"{}\"\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n",
        exe.display()
    );
    if path.parent().is_none_or(|p| std::fs::create_dir_all(p).is_ok()) && std::fs::write(&path, entry).is_ok() {
        return;
    }
    util::log("could not write autostart entry");
}

/// Local wall-clock time as `HH:MM`.
fn local_time(unix: i64) -> String {
    let t = unix as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}
