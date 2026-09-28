//! Text, rendered to match WPF's `TextFormattingMode="Display"` (GDI-compatible) look:
//! - glyphs are drawn at a whole-pixel size (10.5 → 11 at 100%) with full-strength TrueType hinting in
//!   both directions (skrifa's `Mono` target), then anti-aliased by tiny-skia — like GDI grayscale text;
//! - pen positions snap to whole pixels, so widths equal WPF's (verified against WPF's FormattedText).
//!
//! Shaping (glyph ids, kerning) comes from swash.

use skrifa::instance::{Location, Size};
use skrifa::outline::{DrawSettings, HintingInstance, OutlineGlyphCollection, OutlinePen, Target};
use skrifa::{GlyphId, MetadataProvider};
use std::cell::{Ref, RefCell};
use swash::shape::ShapeContext;
use swash::{CacheKey, FontRef, Setting};
use tiny_skia::{FillRule, Mask, PathBuilder, Pixmap, Transform};

/// A font file plus the variation settings for one style (e.g. Segoe UI Variable "Semibold Text").
pub struct Face {
    data: Vec<u8>,
    offset: u32,
    key: CacheKey,
    variations: Vec<Setting<f32>>,
    location: Location,
    /// Hinting state for the last size used; rebuilding it per draw would be wasteful.
    hinting: RefCell<Option<(f32, HintingInstance)>>,
}

impl Face {
    pub fn load(path: &str, variations: &[(&str, f32)]) -> Option<Face> {
        let data = std::fs::read(path).ok()?;
        let font = FontRef::from_index(&data, 0)?;
        let (offset, key) = (font.offset, font.key);
        let location = skrifa::FontRef::new(&data).ok()?.axes().location(variations.iter().copied());
        let variations = variations.iter().map(|&(tag, value)| Setting::from((tag, value))).collect();
        Some(Face { data, offset, key, variations, location, hinting: RefCell::new(None) })
    }

    fn swash(&self) -> FontRef<'_> {
        FontRef { data: &self.data, offset: self.offset, key: self.key }
    }

    fn skrifa(&self) -> skrifa::FontRef<'_> {
        skrifa::FontRef::new(&self.data).expect("validated in load")
    }

    /// Full-strength (GDI-like) hinting state for `size`, rebuilt only when the size changes.
    fn hinting(&self, outlines: &OutlineGlyphCollection, size: f32) -> Option<Ref<'_, HintingInstance>> {
        let stale = self.hinting.borrow().as_ref().is_none_or(|(s, _)| *s != size);
        if stale {
            *self.hinting.borrow_mut() = HintingInstance::new(outlines, Size::new(size), &self.location, Target::Mono)
                .ok()
                .map(|instance| (size, instance));
        }
        Ref::filter_map(self.hinting.borrow(), |h| h.as_ref().map(|(_, instance)| instance)).ok()
    }

    /// Distance from the top of a line box to the baseline at `size` (layout size, not render size).
    pub fn ascent(&self, size: f32) -> f32 {
        self.skrifa().metrics(Size::new(size), &self.location).ascent
    }
}

/// One shaped glyph, positioned relative to the text origin (x in whole pixels).
struct Glyph {
    id: u32,
    x: f32,
}

pub struct TextRun {
    glyphs: Vec<Glyph>,
    pub width: f32,
}

#[derive(Default)]
pub struct TextEngine {
    shaper: ShapeContext,
}

impl TextEngine {
    /// `tabular` turns on OpenType `tnum` (equal-width digits), like WPF's `NumeralAlignment="Tabular"`.
    pub fn shape(&mut self, face: &Face, size: f32, text: &str, tabular: bool) -> TextRun {
        let features: &[(&str, u16)] = if tabular { &[("tnum", 1)] } else { &[] };
        let mut shaper = self
            .shaper
            .builder(face.swash())
            .size(size)
            .variations(face.variations.iter().copied())
            .features(features.iter().copied())
            .build();
        shaper.add_str(text);
        let mut glyphs = Vec::new();
        let mut pen = 0.0f32;
        shaper.shape_with(|cluster| {
            for g in cluster.glyphs {
                glyphs.push(Glyph { id: g.id as u32, x: (pen + g.x).round() });
                pen += g.advance.round();
            }
        });
        TextRun { glyphs, width: pen }
    }

    /// Fills `run`'s hinted glyph outlines with `color` at `opacity`, origin at (x, baseline), anti-aliased.
    /// `italic` slants the outlines (synthetic oblique, as WPF does for fonts without an italic face).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        face: &Face,
        size: f32,
        run: &TextRun,
        (x, baseline): (i32, i32),
        [r, g, b]: [u8; 3],
        opacity: f32,
        italic: bool,
        target: &mut Pixmap,
    ) {
        let font = face.skrifa();
        let outlines = font.outline_glyphs();
        let Some(instance) = face.hinting(&outlines, size) else { return };
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;

        let (w, h) = (target.width() as i32, target.height() as i32);
        for glyph in &run.glyphs {
            let Some(outline) = outlines.get(GlyphId::new(glyph.id)) else { continue };
            let mut pen = PathPen(PathBuilder::new());
            if outline.draw(DrawSettings::hinted(&instance, false), &mut pen).is_err() {
                continue;
            }
            let Some(mut path) = pen.0.finish() else { continue };
            if italic {
                // y is negative above the baseline, so a negative x-skew leans the tops to the right.
                let Some(slanted) = path.transform(Transform::from_row(1.0, 0.0, -0.2, 1.0, 0.0, 0.0)) else {
                    continue;
                };
                path = slanted;
            }
            // Rasterize the glyph's coverage into a small mask, then composite it in the text color.
            let origin = ((x as f32) + glyph.x, baseline as f32);
            let bounds = path.bounds();
            let (left, top) = ((origin.0 + bounds.left()).floor() as i32, (origin.1 + bounds.top()).floor() as i32);
            let (mw, mh) = (bounds.width().ceil() as u32 + 2, bounds.height().ceil() as u32 + 2);
            let Some(mut mask) = Mask::new(mw, mh) else { continue };
            let shift = Transform::from_translate(origin.0 - left as f32, origin.1 - top as f32);
            mask.fill_path(&path, FillRule::Winding, true, shift);

            let pixels = target.data_mut();
            for my in 0..mh as i32 {
                for mx in 0..mw as i32 {
                    let (px, py) = (left + mx, top + my);
                    let coverage = mask.data()[(my * mw as i32 + mx) as usize] as u32 * alpha / 255;
                    if coverage == 0 || px < 0 || py < 0 || px >= w || py >= h {
                        continue;
                    }
                    // Premultiplied "source over": dst = src + dst * (1 - src_alpha).
                    let i = ((py * w + px) * 4) as usize;
                    for (c, channel) in [r, g, b, 255].into_iter().enumerate() {
                        let src = channel as u32 * coverage / 255;
                        pixels[i + c] = (src + pixels[i + c] as u32 * (255 - coverage) / 255) as u8;
                    }
                }
            }
        }
    }
}

/// Collects a glyph outline into a tiny-skia path, flipping font y-up to screen y-down.
struct PathPen(PathBuilder);

impl OutlinePen for PathPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, -y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, -y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.quad_to(cx0, -cy0, x, -y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.cubic_to(cx0, -cy0, cx1, -cy1, x, -y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}
