//! Draws the overlay (and its tooltip) into premultiplied RGBA bitmaps. Platform-independent: each OS
//! layer only puts the bitmap on screen with a constant opacity on top — the same model WPF composites
//! with, which is what makes this match the original look pixel for pixel.
//!
//! Metrics mirror the WPF layout in device-independent pixels, scaled by the display scale factor.

use crate::text::{Face, TextEngine, TextRun};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

const FONT_SIZE: f32 = 10.5;
const BAR_WIDTH: f32 = 64.0;
const ROW_HEIGHT: f32 = 14.0; // one line of Segoe UI Variable at 10.5
const ROW_MARGIN: f32 = 1.0; // above and below each row
const BORDER: f32 = 1.0;
const PADDING: [f32; 4] = [9.0, 6.0, 10.0, 7.0]; // left, top, right, bottom
const GAP_AFTER_NAME: f32 = 8.0;
const GAP_AFTER_LABEL: f32 = 6.0;
const GAP_BEFORE_PERCENT: f32 = 6.0;
const GAP_BEFORE_RESET: f32 = 8.0;
const STALE_OPACITY: f32 = 0.55;

const TEXT: [u8; 3] = [0xE6, 0xE6, 0xEA];
const DIM: [u8; 3] = [0x8E, 0x8E, 0x96];
const NORMAL: [u8; 3] = [0xE0, 0xE0, 0xE4];
const WARNING: [u8; 3] = [0xF5, 0xB9, 0x42];
const CRITICAL: [u8; 3] = [0xF0, 0x62, 0x5D];

#[derive(Clone, Debug, PartialEq)]
pub enum RowKind {
    /// A limit bar. `stale`: the last refresh failed and this is the previous value (drawn faded).
    Bar { label: String, percent: f32, reset: String, stale: bool },
    /// A status line ("loading…", "offline", "run claude to sign in"), drawn italic and dim.
    Message(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// Shown only on a provider's first row; empty otherwise.
    pub provider: String,
    /// Index of the provider this row belongs to (for tooltips).
    pub source: Option<usize>,
    pub kind: RowKind,
}

/// Variation-axis settings for one font style, e.g. `[("wght", 600.0)]`.
type Axes = &'static [(&'static str, f32)];

pub struct Fonts {
    pub regular: Face,
    pub semibold: Face,
}

impl Fonts {
    /// The system UI font: Segoe UI Variable "Text" on Windows 11 (classic Segoe UI on 10), SF on macOS,
    /// and the first common sans family found on Linux.
    pub fn load() -> Option<Fonts> {
        let candidates: &[(&str, Axes, &str, Axes)] = if cfg!(windows) {
            &[
                (
                    r"C:\Windows\Fonts\SegUIVar.ttf",
                    &[("wght", 400.0), ("opsz", 10.5)],
                    r"C:\Windows\Fonts\SegUIVar.ttf",
                    &[("wght", 600.0), ("opsz", 10.5)],
                ),
                (r"C:\Windows\Fonts\segoeui.ttf", &[], r"C:\Windows\Fonts\seguisb.ttf", &[]),
            ]
        } else if cfg!(target_os = "macos") {
            &[
                (
                    "/System/Library/Fonts/SFNS.ttf",
                    &[("wght", 400.0)],
                    "/System/Library/Fonts/SFNS.ttf",
                    &[("wght", 600.0)],
                ),
                ("/System/Library/Fonts/Helvetica.ttc", &[], "/System/Library/Fonts/Helvetica.ttc", &[]),
            ]
        } else {
            // No fontconfig dependency: the usual locations on Ubuntu, Fedora, Debian and Arch, best first.
            &[
                (
                    "/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf",
                    &[("wght", 400.0)],
                    "/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf",
                    &[("wght", 600.0)],
                ),
                (
                    "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
                    &[("wght", 400.0)],
                    "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
                    &[("wght", 600.0)],
                ),
                (
                    "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
                    &[],
                    "/usr/share/fonts/truetype/inter/Inter-SemiBold.ttf",
                    &[],
                ),
                (
                    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                    &[],
                    "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
                    &[],
                ),
                (
                    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                    &[],
                    "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
                    &[],
                ),
                ("/usr/share/fonts/noto/NotoSans-Regular.ttf", &[], "/usr/share/fonts/noto/NotoSans-SemiBold.ttf", &[]),
                (
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                    &[],
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
                    &[],
                ),
                ("/usr/share/fonts/TTF/DejaVuSans.ttf", &[], "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", &[]),
            ]
        };
        candidates.iter().find_map(|&(regular, rv, semibold, sv)| {
            let regular = Face::load(regular, rv)?;
            let semibold = Face::load(semibold, sv).or_else(|| Face::load(semibold, &[]))?;
            Some(Fonts { regular, semibold })
        })
    }
}

/// The overlay bitmap plus each row's vertical extent (device pixels), for hit-testing tooltips.
pub struct Rendered {
    pub pixmap: Pixmap,
    pub row_bounds: Vec<(i32, i32)>,
}

pub fn render(rows: &[Row], fonts: &Fonts, text: &mut TextEngine, scale: f32) -> Rendered {
    let px = |v: f32| (v * scale).round();
    // WPF's Display text mode (GDI-compatible) renders at whole-pixel sizes: 10.5 → 11 at 100%.
    let size = (FONT_SIZE * scale).round();

    struct Cells {
        name: TextRun,
        label: TextRun,
        pct: TextRun,
        reset: TextRun,
        message: Option<TextRun>,
    }
    let empty = |text: &mut TextEngine| text.shape(&fonts.regular, size, "", false);
    let cells: Vec<Cells> = rows
        .iter()
        .map(|r| {
            let name = text.shape(&fonts.semibold, size, &r.provider, false);
            match &r.kind {
                RowKind::Bar { label, percent, reset, .. } => Cells {
                    name,
                    label: text.shape(&fonts.regular, size, label, false),
                    pct: text.shape(&fonts.regular, size, &format!("{}%", percent.round()), true),
                    reset: text.shape(&fonts.regular, size, reset, true),
                    message: None,
                },
                RowKind::Message(m) => Cells {
                    name,
                    label: empty(text),
                    pct: empty(text),
                    reset: empty(text),
                    message: Some(text.shape(&fonts.regular, size, m, false)),
                },
            }
        })
        .collect();
    let widest = |f: &dyn Fn(&Cells) -> f32| cells.iter().map(f).fold(0.0, f32::max);
    let name_w = widest(&|c| c.name.width);
    let has_bars = rows.iter().any(|r| matches!(r.kind, RowKind::Bar { .. }));

    // Column x positions (device pixels), left to right.
    let x_name = px(BORDER + PADDING[0]);
    let x_label = x_name + if name_w > 0.0 { name_w + px(GAP_AFTER_NAME) } else { 0.0 };
    let bars_right = if has_bars {
        let x_bar = x_label + widest(&|c| c.label.width) + px(GAP_AFTER_LABEL);
        let x_pct_right = x_bar + px(BAR_WIDTH) + px(GAP_BEFORE_PERCENT) + widest(&|c| c.pct.width);
        Some((x_bar, x_pct_right, x_pct_right + px(GAP_BEFORE_RESET) + widest(&|c| c.reset.width)))
    } else {
        None
    };
    let content_right = bars_right
        .map(|b| b.2)
        .unwrap_or(x_label)
        .max(x_label + widest(&|c| c.message.as_ref().map_or(0.0, |m| m.width)));

    let row_pitch = px(ROW_HEIGHT + 2.0 * ROW_MARGIN);
    let width = content_right + px(PADDING[2] + BORDER);
    let height = px(BORDER + PADDING[1]) + rows.len() as f32 * row_pitch + px(PADDING[3] + BORDER);
    let mut pixmap = Pixmap::new(width as u32, height as u32).expect("overlay has a size");

    draw_panel(
        &mut pixmap,
        scale,
        8.0,
        Color::from_rgba8(0x12, 0x12, 0x15, 0xE6),
        Color::from_rgba8(255, 255, 255, 0x1F),
    );

    // Line boxes are laid out with the true 10.5 size (baseline 11.33 DIP), even though glyphs render at 11.
    let ascent = fonts.regular.ascent(FONT_SIZE * scale);
    let mut row_bounds = Vec::with_capacity(rows.len());
    for (i, (row, c)) in rows.iter().zip(&cells).enumerate() {
        let top = px(BORDER + PADDING[1]) + i as f32 * row_pitch + px(ROW_MARGIN);
        row_bounds.push(((top - px(ROW_MARGIN)) as i32, (top - px(ROW_MARGIN) + row_pitch) as i32));
        let baseline = (top + ascent).round() as i32;
        let alpha = if matches!(row.kind, RowKind::Bar { stale: true, .. }) { STALE_OPACITY } else { 1.0 };

        text.draw(&fonts.semibold, size, &c.name, (x_name as i32, baseline), TEXT, alpha, false, &mut pixmap);
        match (&row.kind, bars_right) {
            (RowKind::Message(_), _) => {
                if let Some(message) = &c.message {
                    text.draw(&fonts.regular, size, message, (x_label as i32, baseline), DIM, alpha, true, &mut pixmap);
                }
            }
            (RowKind::Bar { percent, .. }, Some((x_bar, x_pct_right, x_reset_right))) => {
                text.draw(&fonts.regular, size, &c.label, (x_label as i32, baseline), DIM, alpha, false, &mut pixmap);
                let bar_y = top + ((px(ROW_HEIGHT) - px(4.0)) / 2.0).round();
                let track = Rect::from_xywh(x_bar, bar_y, px(BAR_WIDTH), px(4.0)).unwrap();
                fill_rounded(
                    &mut pixmap,
                    track,
                    2.0 * scale,
                    Color::from_rgba8(255, 255, 255, (0x33 as f32 * alpha) as u8),
                );
                let percent = percent.clamp(0.0, 100.0);
                let fill_w = px(BAR_WIDTH * percent / 100.0);
                if fill_w > 0.0 {
                    let [r, g, b] = if percent >= 90.0 {
                        CRITICAL
                    } else if percent >= 70.0 {
                        WARNING
                    } else {
                        NORMAL
                    };
                    let fill = Rect::from_xywh(x_bar, bar_y, fill_w, px(4.0)).unwrap();
                    fill_rounded(&mut pixmap, fill, 2.0 * scale, Color::from_rgba8(r, g, b, (255.0 * alpha) as u8));
                }
                text.draw(
                    &fonts.regular,
                    size,
                    &c.pct,
                    ((x_pct_right - c.pct.width) as i32, baseline),
                    TEXT,
                    alpha,
                    false,
                    &mut pixmap,
                );
                text.draw(
                    &fonts.regular,
                    size,
                    &c.reset,
                    ((x_reset_right - c.reset.width) as i32, baseline),
                    DIM,
                    alpha,
                    false,
                    &mut pixmap,
                );
            }
            (RowKind::Bar { .. }, None) => {}
        }
    }
    Rendered { pixmap, row_bounds }
}

/// A tooltip: lines of text on a dark rounded panel, like the WPF ToolTip style.
pub fn render_tooltip(lines: &[String], fonts: &Fonts, text: &mut TextEngine, scale: f32) -> Pixmap {
    let px = |v: f32| (v * scale).round();
    let (font, size) = (11.5, (11.5 * scale).round());
    let runs: Vec<_> = lines.iter().map(|l| text.shape(&fonts.regular, size, l, false)).collect();
    let line_height = font * 1.33 * scale; // Segoe UI Variable line spacing
    let width = px(1.0 + 8.0) + runs.iter().map(|r| r.width).fold(0.0, f32::max) + px(8.0 + 1.0);
    let height = px(1.0 + 5.0) + (line_height * lines.len() as f32).round() + px(5.0 + 1.0);
    let mut pixmap = Pixmap::new(width as u32, height as u32).expect("tooltip has a size");
    draw_panel(
        &mut pixmap,
        scale,
        6.0,
        Color::from_rgba8(0x1C, 0x1C, 0x21, 0xF0),
        Color::from_rgba8(255, 255, 255, 0x33),
    );
    let ascent = fonts.regular.ascent(font * scale);
    for (i, run) in runs.iter().enumerate() {
        let baseline = (px(1.0 + 5.0) + i as f32 * line_height + ascent).round() as i32;
        text.draw(&fonts.regular, size, run, (px(9.0) as i32, baseline), TEXT, 1.0, false, &mut pixmap);
    }
    pixmap
}

/// One entry of the overlay's right-click menu (used where there's no suitable native menu; Windows
/// uses its own dark menu).
#[cfg_attr(windows, allow(dead_code))]
pub struct MenuItem {
    pub label: &'static str,
    pub checked: bool,
    pub enabled: bool,
    pub separator: bool,
}

#[cfg_attr(windows, allow(dead_code))]
pub struct RenderedMenu {
    pub pixmap: Pixmap,
    /// Vertical extent of each item (device pixels); `None` for separators.
    pub item_bounds: Vec<Option<(i32, i32)>>,
}

#[cfg_attr(windows, allow(dead_code))]
/// A dark popup menu in the WPF ContextMenu style: 12px text, a check column, a soft highlight.
pub fn render_menu(
    items: &[MenuItem],
    hover: Option<usize>,
    fonts: &Fonts,
    text: &mut TextEngine,
    scale: f32,
) -> RenderedMenu {
    let px = |v: f32| (v * scale).round();
    let size = (12.0 * scale).round();
    let runs: Vec<_> = items.iter().map(|i| text.shape(&fonts.regular, size, i.label, false)).collect();
    let (item_h, sep_h) = (px(4.0) + (12.0 * 1.33 * scale).round() + px(4.0), px(9.0));
    let label_x = px(1.0 + 4.0 + 8.0 + 16.0);
    let width = label_x + runs.iter().map(|r| r.width).fold(0.0, f32::max) + px(16.0 + 4.0 + 1.0);
    let height = px(5.0) + items.iter().map(|i| if i.separator { sep_h } else { item_h }).sum::<f32>() + px(5.0);
    let mut pixmap = Pixmap::new(width as u32, height as u32).expect("menu has a size");
    draw_panel(
        &mut pixmap,
        scale,
        6.0,
        Color::from_rgba8(0x1C, 0x1C, 0x21, 0xF0),
        Color::from_rgba8(255, 255, 255, 0x33),
    );

    let ascent = fonts.regular.ascent(12.0 * scale);
    let mut y = px(5.0);
    let mut item_bounds = Vec::with_capacity(items.len());
    for (i, (item, run)) in items.iter().zip(&runs).enumerate() {
        if item.separator {
            let line = Rect::from_xywh(px(5.0 + 6.0), y + px(4.0), width - px(2.0 * (5.0 + 6.0)), px(1.0)).unwrap();
            pixmap.fill_rect(line, &paint(Color::from_rgba8(255, 255, 255, 0x26)), Transform::identity(), None);
            item_bounds.push(None);
            y += sep_h;
            continue;
        }
        if hover == Some(i) && item.enabled {
            let highlight = Rect::from_xywh(px(5.0), y, width - px(10.0), item_h).unwrap();
            fill_rounded(&mut pixmap, highlight, 4.0 * scale, Color::from_rgba8(255, 255, 255, 0x26));
        }
        let baseline = (y + px(4.0) + ascent).round() as i32;
        let color = if item.enabled { TEXT } else { DIM };
        if item.checked {
            // Drawn rather than typed: the UI fonts don't all have a ✓ glyph.
            let (x, mid) = (px(1.0 + 4.0 + 8.0) + 1.0 * scale, y + item_h / 2.0);
            let mut pb = PathBuilder::new();
            pb.move_to(x, mid);
            pb.line_to(x + 3.0 * scale, mid + 3.0 * scale);
            pb.line_to(x + 9.0 * scale, mid - 3.5 * scale);
            if let Some(path) = pb.finish() {
                let [r, g, b] = color;
                let stroke = Stroke {
                    width: 1.4 * scale,
                    line_cap: tiny_skia::LineCap::Round,
                    line_join: tiny_skia::LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(
                    &path,
                    &paint(Color::from_rgba8(r, g, b, 255)),
                    &stroke,
                    Transform::identity(),
                    None,
                );
            }
        }
        text.draw(&fonts.regular, size, run, (label_x as i32, baseline), color, 1.0, false, &mut pixmap);
        item_bounds.push(Some((y as i32, (y + item_h) as i32)));
        y += item_h;
    }
    RenderedMenu { pixmap, item_bounds }
}

/// Painted like WPF's Border: a 1px stroke on the centreline at the full corner radius, and the
/// background only *inside* the border (radius minus half the thickness).
fn draw_panel(pixmap: &mut Pixmap, scale: f32, radius: f32, fill: Color, stroke: Color) {
    let (w, h) = (pixmap.width() as f32, pixmap.height() as f32);
    let (thickness, radius) = (BORDER * scale, radius * scale);
    let half = thickness / 2.0;
    if let Some(border) = Rect::from_ltrb(half, half, w - half, h - half) {
        stroke_rounded(pixmap, border, radius, thickness, stroke);
    }
    if let Some(inner) = Rect::from_ltrb(thickness, thickness, w - thickness, h - thickness) {
        fill_rounded(pixmap, inner, radius - half, fill);
    }
}

fn rounded_path(rect: Rect, radius: f32) -> Option<tiny_skia::Path> {
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let k = r * 0.552_284_8; // cubic Bézier approximation of a quarter circle
    let (l, t, rt, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let mut pb = PathBuilder::new();
    pb.move_to(l + r, t);
    pb.line_to(rt - r, t);
    pb.cubic_to(rt - r + k, t, rt, t + r - k, rt, t + r);
    pb.line_to(rt, b - r);
    pb.cubic_to(rt, b - r + k, rt - r + k, b, rt - r, b);
    pb.line_to(l + r, b);
    pb.cubic_to(l + r - k, b, l, b - r + k, l, b - r);
    pb.line_to(l, t + r);
    pb.cubic_to(l, t + r - k, l + r - k, t, l + r, t);
    pb.close();
    pb.finish()
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    paint
}

fn fill_rounded(pixmap: &mut Pixmap, rect: Rect, radius: f32, color: Color) {
    if let Some(path) = rounded_path(rect, radius) {
        pixmap.fill_path(&path, &paint(color), FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_rounded(pixmap: &mut Pixmap, rect: Rect, radius: f32, width: f32, color: Color) {
    if let Some(path) = rounded_path(rect, radius) {
        let stroke = Stroke { width, ..Stroke::default() };
        pixmap.stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(provider: &str, label: &str, percent: f32, reset: &str, stale: bool) -> Row {
        Row {
            provider: provider.into(),
            source: Some(0),
            kind: RowKind::Bar { label: label.into(), percent, reset: reset.into(), stale },
        }
    }

    fn message(provider: &str, text: &str) -> Row {
        Row { provider: provider.into(), source: Some(1), kind: RowKind::Message(text.into()) }
    }

    /// Renders every row kind at several display scales. Set `LIMITWISP_SNAPSHOTS=<dir>` to save PNGs.
    #[test]
    fn renders_all_row_kinds_at_each_scale() {
        let Some(fonts) = Fonts::load() else { return }; // no system font on this machine
        let mut text = TextEngine::default();
        let rows = [
            bar("Claude", "5h", 42.0, "2h 14m", false),
            bar("", "7d", 71.0, "4d 9h", false),
            bar("Codex", "5h", 93.0, "39m", true),
            message("Cursor", "open Cursor to refresh login"),
        ];
        let out = std::env::var_os("LIMITWISP_SNAPSHOTS").map(std::path::PathBuf::from);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let r = render(&rows, &fonts, &mut text, scale);
            assert_eq!(r.row_bounds.len(), rows.len());
            // Row pitch is 16 DIP; the panel is 1 + 6 + rows + 7 + 1 DIP tall.
            assert_eq!(
                r.pixmap.height() as f32,
                (7.0 * scale).round() + rows.len() as f32 * (16.0 * scale).round() + (8.0 * scale).round()
            );
            let tip = render_tooltip(
                &["Claude · Max 20x".into(), "Updated 16:05".into(), "Last refresh failed: offline".into()],
                &fonts,
                &mut text,
                scale,
            );
            assert!(tip.width() > 100 && tip.height() > 40);
            if let Some(dir) = &out {
                r.pixmap.save_png(dir.join(format!("overlay@{scale}.png"))).unwrap();
                tip.save_png(dir.join(format!("tooltip@{scale}.png"))).unwrap();
            }
        }
        let items = [
            MenuItem { label: "Refresh now", checked: false, enabled: true, separator: false },
            MenuItem { label: "Start at login", checked: true, enabled: true, separator: false },
            MenuItem { label: "Reset position", checked: false, enabled: false, separator: false },
            MenuItem { label: "", checked: false, enabled: false, separator: true },
            MenuItem { label: "Exit", checked: false, enabled: true, separator: false },
        ];
        let menu = render_menu(&items, Some(1), &fonts, &mut text, 1.0);
        assert_eq!(menu.item_bounds.iter().filter(|b| b.is_some()).count(), 4);
        if let Some(dir) = &out {
            menu.pixmap.save_png(dir.join("menu.png")).unwrap();
        }
        let empty = render(
            &[Row { provider: String::new(), source: None, kind: RowKind::Message("loading…".into()) }],
            &fonts,
            &mut text,
            1.0,
        );
        assert!(empty.pixmap.width() > 40);
        if let Some(dir) = &out {
            empty.pixmap.save_png(dir.join("loading.png")).unwrap();
        }
    }
}
