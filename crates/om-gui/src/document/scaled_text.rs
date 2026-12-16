//! Layer zoom must scale glyph rasterization as well as text geometry.
//! Build atlas glyphs at their final size, then return logical coordinates
//! for document painting and cursor hit testing. Application chrome uses
//! its ordinary font view and is unaffected.
//!
//! Zoomed rasters share epaint's one font atlas with all other text, so a
//! galley gets them only while the atlas has room ([`admit`]); past that
//! its text keeps its 100% raster, which the layer scales: soft, never
//! corrupt. How epaint 0.37 fills the atlas (`texture_atlas.rs`,
//! `fonts.rs`): it is one texture as wide as the renderer's largest texture
//! side (at most 16,384 texels), growing down in shelves, rows as tall as
//! their tallest glyph and one texel apart. `Fonts::begin_pass` clears it
//! only once it is more than [`CLEAR_AT`] full, so a pass may start with
//! that much in use. A glyph that does not fit below the last shelf is
//! written from a third of the way down, over glyphs the pass may be
//! drawing, and the atlas is cleared at the next pass. Its height doubles
//! while the height needed is at least its height, so needing exactly the
//! full side doubles it past the square instead; the limits here stay
//! short of both.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use egui::{
    emath::TSTransform,
    epaint::{
        text::{FontData, FontsView, TextWrapping, MAX_GLYPH_SIZE},
        TextShape,
    },
    text::{Galley, LayoutJob},
    Color32, Pos2,
};

const MAX_ENTRIES: usize = 512;
const MAX_VERTICES: usize = 262_144;
const MAX_TEXT_BYTES: usize = 1_048_576;

/// epaint clears its font atlas at the start of a pass once it is fuller
/// than this share of its side (`Fonts::begin_pass`).
const CLEAR_AT: f32 = 0.8;
/// Zoomed rasters fill the atlas no further than this. The 10% up to
/// [`CLEAR_AT`] is for text a pass lays out at 100% after its zoomed text,
/// so that a frame drawn again is not rasterized anew every pass; the 30%
/// to the end is that text's room before an overflow, more than the 20%
/// egui leaves a pass's new text.
const ZOOMED_LIMIT: f32 = 0.7;
/// A galley that would fit once a clear frees older text, or zoomed text
/// no longer drawn, may fill the atlas to this, past [`CLEAR_AT`], so that
/// epaint clears it at the next pass and the text drawn is rasterized anew.
const RECYCLE_LIMIT: f32 = 0.9;
/// An atlas is recycled for its stale zoomed text only once this old: the
/// estimate counts rasters that text shared with text still drawn, and a
/// frame whose text needs more than the limit is then rasterized anew at
/// most this often.
const RECYCLE_AGE: Duration = Duration::from_secs(1);
/// epaint rasterizes a glyph outline at up to four subpixel offsets
/// (`glyph_atlas.rs`, `SubpixelBin`).
const SUBPIXEL_BINS: usize = 4;
/// The most atlases (epaint font caches) whose zoomed rasters are followed.
const MAX_ATLASES: usize = 4;

struct Entry {
    // The unzoomed job's galley in epaint's cache. epaint drops it when it
    // clears the atlas, so while the cache returns this galley the
    // converted galley's rasters are in the atlas. epaint also drops it
    // after a pass that did not lay the job out: then it is stale.
    source: Weak<Galley>,
    logical: Arc<Galley>,
    atlas: u64,
    /// The share of the atlas's side its zoomed layout added.
    cost: f32,
}

/// The zoomed rasters in one atlas, from the first. Heights are shares of
/// its side.
struct Atlas {
    // An empty galley in epaint's cache, which it drops with the atlas.
    marker: Weak<Galley>,
    // Font data of its definitions: the atlases one egui context makes in
    // turn share it, another context's do not.
    fonts: Option<Weak<FontData>>,
    id: u64,
    since: Instant,
    /// How full it was at the first zoomed text, when last seen, and how
    /// much zoomed text added.
    start: f32,
    seen: f32,
    zoomed: f32,
    /// How full zoomed rasters may fill it: [`ZOOMED_LIMIT`], less the 100%
    /// text laid out among the zoomed text of an atlas epaint cleared for
    /// being full, so that the same frame does not fill this one too.
    limit: f32,
    /// Whether it may be recycled at once: it held much before any zoomed
    /// text, and not just after a clear, so that is likely older text.
    eager: bool,
    /// Where the zoomed rasters laid out are, by variant.
    rasters: HashMap<Variant, Vec<[u16; 2]>>,
}

/// Glyphs zoomed to the same rasters, up to their subpixel offset: one
/// character in one font, size and pixel density, with one 100% raster
/// size (a ligature or alternate form differs in it).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Variant {
    font: u64,
    chr: char,
    plain: [u16; 2],
}

#[derive(Default)]
struct Cache {
    entries: HashMap<(usize, u32), Entry>,
    vertices: usize,
    text_bytes: usize,
    atlases: Vec<Atlas>,
    next_atlas: u64,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
    static CLEARING: Cell<bool> = const { Cell::new(false) };
}

/// Whether zoomed text laid out since the last call filled the atlas past
/// [`CLEAR_AT`]: epaint clears it at the next pass, which should then come
/// without waiting for input, to rasterize the text drawn anew.
pub(super) fn take_clearing() -> bool {
    CLEARING.take()
}

pub(super) fn layout_galley(fonts: &mut FontsView<'_>, job: LayoutJob, scale: f32) -> Arc<Galley> {
    if !scale.is_finite() || scale <= 0.0 || scale == 1.0 {
        return super::rich_text::layout_galley(fonts, job);
    }
    let scale = scale.clamp(0.25, 4.0);
    let logical_job = job;
    // The 100% rasters come first: the fallback needs them, and zoomed
    // rasters may take only the room they leave. epaint keys this galley by
    // the job with a finite wrap width rounded (`galley_cache.rs`), so jobs
    // that round alike share it; the entry also compares the job itself.
    let source = fonts.layout_job(logical_job.clone());
    let key = Arc::downgrade(&source);
    let address = (Arc::as_ptr(&source) as usize, scale.to_bits());
    if let Some(cached) = CACHE.with(|cache| {
        cache
            .borrow()
            .entries
            .get(&address)
            .filter(|entry| Weak::ptr_eq(&entry.source, &key) && *entry.logical.job == logical_job)
            .map(|entry| entry.logical.clone())
    }) {
        return cached;
    }

    let original = super::rich_text::layout_galley(fonts, logical_job.clone());
    let mut scaled_job = logical_job.clone();
    scaled_job.first_row_min_height *= scale;
    for section in &mut scaled_job.sections {
        section.leading_space *= scale;
        let format = &mut section.format;
        format.font_id.size *= scale;
        format.extra_letter_spacing *= scale;
        format.line_height = format.line_height.map(|height| height * scale);
        format.expand_bg *= scale;
        format.underline.width *= scale;
        format.strikethrough.width *= scale;
    }
    // Font hinting can change a near-edge word break when the font size
    // changes. Keep the logical line plan and rasterize each of those
    // lines at the final size. Refuse to reconstruct unsupported shaping
    // or elision rather than changing source character/cursor offsets.
    let Some(forced_job) = force_logical_rows(&scaled_job, &original) else {
        return original;
    };
    let variants = variants(&logical_job, &original, scale);
    // epaint drops this marker with the atlas: it names the atlas.
    let marker = fonts.layout_job(LayoutJob {
        wrap: TextWrapping {
            max_rows: 0,
            ..Default::default()
        },
        ..Default::default()
    });
    let data = fonts.definitions().font_data.values().next();
    let data = data.map(Arc::downgrade);
    let side = fonts.font_image_size()[0] as f32;
    let before = fonts.font_atlas_fill_ratio();
    let Some(atlas) = CACHE.with(|cache| {
        let needed = |rasters: &_| demand(&original, &variants, scale, side, rasters) / side;
        admit(&mut cache.borrow_mut(), &marker, data, before, needed)
    }) else {
        return original;
    };
    let scaled = super::rich_text::layout_galley(fonts, forced_job);
    let after = fonts.font_atlas_fill_ratio();
    if after > CLEAR_AT {
        CLEARING.set(true);
    }
    let cost = (after - before).max(0.0);
    let same_text = scaled.rows.len() == original.rows.len()
        && scaled.rows.iter().zip(&original.rows).all(|(a, b)| {
            a.glyphs
                .iter()
                .map(|g| g.chr)
                .eq(b.glyphs.iter().map(|g| g.chr))
        });
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let Some(atlas) = cache.atlases.iter_mut().find(|a| a.id == atlas) else {
            return;
        };
        atlas.seen = after;
        atlas.zoomed += cost;
        // Glyph for glyph, the rasters are the variants' when the text is.
        let glyphs = scaled.rows.iter().flat_map(|row| &row.glyphs);
        for (variant, glyph) in variants.iter().zip(glyphs).filter(|_| same_text) {
            if glyph.uv_rect.is_nothing() {
                continue;
            }
            let at = atlas.rasters.entry(*variant).or_default();
            if at.len() < SUBPIXEL_BINS && !at.contains(&glyph.uv_rect.min) {
                at.push(glyph.uv_rect.min);
            }
        }
    });
    // epaint draws no glyph whose raster is over `MAX_GLYPH_SIZE` pixels on
    // a side, so large text zoomed in would vanish: such text keeps its
    // unzoomed raster, which the layer scales.
    if !same_text
        || (scale > 1.0
            && scaled.rows.iter().zip(&original.rows).any(|(a, b)| {
                a.glyphs
                    .iter()
                    .zip(&b.glyphs)
                    .any(|(a, b)| a.uv_rect.is_nothing() && !b.uv_rect.is_nothing())
            }))
    {
        return original;
    }
    let mut shape = TextShape::new(Pos2::ZERO, scaled, Color32::PLACEHOLDER);
    let inverse = scale.recip();
    shape.transform(TSTransform::from_scaling(inverse));
    let logical = Arc::make_mut(&mut shape.galley);
    logical.job = Arc::new(logical_job);
    // TextShape::transform scales meshes/rows/intrinsic_size, but not the
    // public glyph metrics. Keep caret and selection in the same units.
    for (row, original_row) in logical.rows.iter_mut().zip(&original.rows) {
        row.ends_with_newline = original_row.ends_with_newline;
        for glyph in &mut Arc::make_mut(&mut row.row).glyphs {
            glyph.pos *= inverse;
            glyph.advance_width *= inverse;
            glyph.line_height *= inverse;
            glyph.font_ascent *= inverse;
            glyph.font_height *= inverse;
            glyph.font_face_ascent *= inverse;
            glyph.font_face_height *= inverse;
            glyph.uv_rect.offset *= inverse;
            glyph.uv_rect.size *= inverse;
            // min/max are atlas texels, and deliberately stay full size.
        }
    }
    let logical = shape.galley;
    let text_bytes = logical.job.text.len();
    if logical.num_vertices <= MAX_VERTICES && text_bytes <= MAX_TEXT_BYTES {
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            // The font cache rounds wrap widths. Different logical jobs
            // can therefore have the same raster key, even at one scale.
            if let Some(previous) = cache.entries.remove(&address) {
                cache.vertices -= previous.logical.num_vertices;
                cache.text_bytes -= previous.logical.job.text.len();
            }
            if cache.entries.len() >= MAX_ENTRIES
                || cache.vertices + logical.num_vertices > MAX_VERTICES
                || cache.text_bytes + text_bytes > MAX_TEXT_BYTES
            {
                cache.entries.clear();
                cache.vertices = 0;
                cache.text_bytes = 0;
            }
            cache.vertices += logical.num_vertices;
            cache.text_bytes += text_bytes;
            cache.entries.insert(
                address,
                Entry {
                    source: key,
                    logical: logical.clone(),
                    atlas,
                    cost,
                },
            );
        });
    }
    logical
}

/// The atlas `marker` names, when it has room for zoomed rasters
/// `needed` (given those in it) of its side, `used` of which is in use:
/// within its limit, or within [`RECYCLE_LIMIT`] when that recycles it,
/// for older text or stale zoomed text that a clear would free.
fn admit(
    cache: &mut Cache,
    marker: &Arc<Galley>,
    fonts: Option<Weak<FontData>>,
    used: f32,
    needed: impl FnOnce(&HashMap<Variant, Vec<[u16; 2]>>) -> f32,
) -> Option<u64> {
    let marker = Arc::downgrade(marker);
    let index = match (cache.atlases.iter()).position(|atlas| Weak::ptr_eq(&atlas.marker, &marker))
    {
        Some(index) => index,
        None => {
            // Seen past `CLEAR_AT`, an atlas of the same fonts was cleared
            // for being full.
            let same = |atlas: &Atlas| match (&atlas.fonts, &fonts) {
                (Some(a), Some(b)) => Weak::ptr_eq(a, b),
                _ => false,
            };
            let cleared: Vec<f32> = (cache.atlases.iter())
                .filter(|atlas| atlas.marker.strong_count() == 0 && atlas.seen > CLEAR_AT)
                .filter(|atlas| same(atlas))
                .map(|atlas| atlas.seen - atlas.zoomed - atlas.start)
                .collect();
            let other = cleared.iter().fold(0.0, |most, &other| other.max(most));
            cache
                .atlases
                .retain(|atlas| atlas.marker.strong_count() > 0);
            if cache.atlases.len() >= MAX_ATLASES {
                cache.atlases.remove(0);
            }
            cache.next_atlas += 1;
            cache.atlases.push(Atlas {
                marker,
                fonts,
                id: cache.next_atlas,
                since: Instant::now(),
                start: used,
                seen: used,
                zoomed: 0.0,
                limit: (ZOOMED_LIMIT - other).max(0.0),
                eager: cleared.is_empty() && used > ZOOMED_LIMIT / 2.0,
                rasters: HashMap::new(),
            });
            cache.atlases.len() - 1
        }
    };
    let atlas = &mut cache.atlases[index];
    atlas.seen = used;
    // An overflowed atlas reports itself full; wait for its clear.
    if used >= 1.0 {
        return None;
    }
    let needed = needed(&atlas.rasters);
    if needed == 0.0 || used + needed <= atlas.limit {
        return Some(atlas.id);
    }
    if used + needed > RECYCLE_LIMIT {
        return None;
    }
    if atlas.eager {
        return Some(atlas.id);
    }
    if atlas.since.elapsed() < RECYCLE_AGE {
        return None;
    }
    // Zoomed text not drawn in the last pass is stale: epaint dropped its
    // source galley.
    let (id, limit) = (atlas.id, atlas.limit);
    let stale: f32 = (cache.entries.values())
        .filter(|entry| entry.atlas == id && entry.source.strong_count() == 0)
        .map(|entry| entry.cost)
        .sum();
    (used - stale + needed <= limit).then_some(id)
}

/// The variant each of `original`'s glyphs has at `scale`, in order.
fn variants(job: &LayoutJob, original: &Galley, scale: f32) -> Vec<Variant> {
    let fonts: Vec<u64> = (job.sections.iter())
        .map(|section| {
            let mut hasher = DefaultHasher::new();
            let format = &section.format;
            (&format.font_id, &format.coords, scale.to_bits()).hash(&mut hasher);
            original.pixels_per_point.to_bits().hash(&mut hasher);
            hasher.finish()
        })
        .collect();
    let (mut byte, mut section) = (0, 0);
    let mut variants = Vec::new();
    // `force_logical_rows` checked that the rows spell the job's text.
    for row in &original.rows {
        for glyph in &row.glyphs {
            while section + 1 < job.sections.len() && job.sections[section].byte_range.end.0 <= byte
            {
                section += 1;
            }
            variants.push(Variant {
                font: fonts.get(section).copied().unwrap_or_default(),
                chr: glyph.chr,
                plain: [0, 1].map(|axis| glyph.uv_rect.max[axis] - glyph.uv_rect.min[axis]),
            });
            byte += glyph.chr.len_utf8();
        }
        byte += usize::from(row.ends_with_newline);
    }
    variants
}

/// The most atlas height, in texels, laying out `original`'s glyphs zoomed
/// by `scale` can add to an atlas `side` texels wide that holds `rasters`.
///
/// A glyph's raster spans its outline's bounds rounded out to whole texels,
/// and hinting may move each edge by a texel: zoomed, it is at most `scale`
/// times its 100% raster and 2 texels, plus 2 for rounding and 2 for
/// hinting. Each variant is rasterized once per subpixel offset it is drawn
/// at, and some offsets may be in the atlas already. A shelf ends where the
/// next raster does not fit, so all but the first and last shelves the new
/// rasters open hold more than the atlas's width less the widest one; and
/// the shelves are no taller than the rasters stacked.
fn demand(
    original: &Galley,
    variants: &[Variant],
    scale: f32,
    side: f32,
    rasters: &HashMap<Variant, Vec<[u16; 2]>>,
) -> f32 {
    let mut counts: HashMap<Variant, (usize, f32)> = HashMap::new();
    let glyphs = original.rows.iter().flat_map(|row| &row.glyphs);
    for (glyph, variant) in glyphs.zip(variants) {
        // A glyph with no 100% raster is inkless, or past epaint's limit
        // already: zoomed in, it stays so; zoomed out, it is counted as
        // three ems, a color glyph's canvas.
        if glyph.uv_rect.is_nothing() && (scale > 1.0 || glyph.chr.is_whitespace()) {
            continue;
        }
        let ems = glyph.font_height * original.pixels_per_point * 3.0;
        counts.entry(*variant).or_insert((0, ems)).0 += 1;
    }
    let most = MAX_GLYPH_SIZE as f32;
    let (mut widths, mut heights, mut widest, mut tallest) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    for (variant, (count, ems)) in counts {
        let resident = rasters.get(&variant).map_or(0, Vec::len);
        let new = count.min(SUBPIXEL_BINS.saturating_sub(resident)) as f32;
        let [width, height] = if variant.plain == [0, 0] {
            [(ems * scale + 4.0).min(most); 2]
        } else {
            (variant.plain).map(|texels| ((f32::from(texels) + 2.0) * scale + 4.0).min(most))
        };
        if new > 0.0 {
            widths += new * (width + 1.0);
            heights += new * (height + 1.0);
            widest = widest.max(width);
            tallest = tallest.max(height);
        }
    }
    let room = side - widest - 1.0;
    if room > 0.0 {
        heights.min((tallest + 1.0) * (2.0 + widths / room))
    } else {
        heights
    }
}

fn force_logical_rows(job: &LayoutJob, original: &Galley) -> Option<LayoutJob> {
    if original.elided || job.justify || job.sections.iter().any(|s| s.leading_space != 0.0) {
        return None;
    }
    let mut reconstructed = String::new();
    for row in &original.rows {
        reconstructed.extend(row.glyphs.iter().map(|glyph| glyph.chr));
        if row.ends_with_newline {
            reconstructed.push('\n');
        }
    }
    if reconstructed != job.text {
        return None;
    }
    let mut forced = job.clone();
    forced.clear();
    forced.wrap.max_width = f32::INFINITY;
    let mut start = 0;
    for (index, row) in original.rows.iter().enumerate() {
        let end = start
            + row
                .glyphs
                .iter()
                .map(|glyph| glyph.chr.len_utf8())
                .sum::<usize>();
        for section in &job.sections {
            let from = section.byte_range.start.0.max(start);
            let to = section.byte_range.end.0.min(end);
            if from < to {
                forced.append(&job.text[from..to], 0.0, section.format.clone());
            }
        }
        if index + 1 < original.rows.len() {
            let format = job.format_at_byte(end.into()).clone();
            forced.append("\n", 0.0, format);
        }
        start = end + usize::from(row.ends_with_newline);
    }
    // Keep a format for an all-empty string too.
    if forced.sections.is_empty() {
        forced.append("", 0.0, job.sections.first()?.format.clone());
    }
    Some(forced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{
        epaint::{
            text::{Fonts, ViewportKey},
            TextOptions,
        },
        text::CharIndex,
        FontFamily, FontId, Vec2,
    };
    use om_layout::ResolvedStyle;

    fn with_fonts(test: impl FnOnce(&mut FontsView<'_>)) {
        let mut fonts = egui::epaint::text::Fonts::new(
            egui::epaint::TextOptions::default(),
            egui::FontDefinitions::default(),
        );
        test(&mut fonts.with_pixels_per_point(2.0));
    }

    #[test]
    fn zoom_uses_larger_atlas_glyphs_with_logical_cursor_coordinates() {
        with_fonts(|fonts| {
            let job = LayoutJob::simple(
                "Welcome!".into(),
                FontId::proportional(12.0),
                Color32::BLACK,
                200.0,
            );
            let plain = super::super::rich_text::layout_galley(fonts, job.clone());
            for scale in [0.5, 1.5, 2.0, 4.0] {
                let zoomed = layout_galley(fonts, job.clone(), scale);
                assert_eq!(*zoomed.job, job);
                assert_eq!(zoomed.pixels_per_point, 2.0);
                assert_eq!(zoomed.rows.len(), plain.rows.len());
                assert!(
                    (zoomed.size() - plain.size()).length() < 1.0,
                    "scale={scale}"
                );
                for row in &zoomed.rows {
                    for (index, glyph) in row.glyphs.iter().enumerate() {
                        let cursor = zoomed.cursor_from_pos(
                            row.pos.to_vec2()
                                + Vec2::new(
                                    glyph.pos.x + glyph.advance_width * 0.1,
                                    row.size.y * 0.5,
                                ),
                        );
                        assert_eq!(cursor.index, CharIndex(index), "scale={scale}");
                    }
                }
                let first = &zoomed.rows[0].glyphs[0];
                let width_px = f32::from(first.uv_rect.max[0] - first.uv_rect.min[0]);
                assert!((width_px - first.uv_rect.size.x * 2.0 * scale).abs() < 0.001);
                if scale > 1.0 {
                    let base = &plain.rows[0].glyphs[0];
                    assert!(
                        first.uv_rect.max[0] - first.uv_rect.min[0]
                            > base.uv_rect.max[0] - base.uv_rect.min[0]
                    );
                }
            }
        });
    }

    /// epaint drops a glyph raster over 1024 pixels: a 200 pt "W" at 400%
    /// and 2 pixels per point would be 1360 wide and vanish.
    #[test]
    fn large_text_zoomed_in_keeps_a_raster() {
        with_fonts(|fonts| {
            let job = LayoutJob::simple(
                "W".into(),
                FontId::proportional(200.0),
                Color32::BLACK,
                f32::INFINITY,
            );
            for scale in [2.0, 4.0] {
                let zoomed = layout_galley(fonts, job.clone(), scale);
                assert!(
                    !zoomed.rows[0].glyphs[0].uv_rect.is_nothing(),
                    "scale={scale}"
                );
            }
        });
    }

    #[test]
    fn zoom_cache_reuses_converted_galley_and_tracks_font_cache_identity() {
        with_fonts(|fonts| {
            let job = LayoutJob::simple(
                "cached".into(),
                FontId::proportional(12.0),
                Color32::BLACK,
                200.0,
            );
            let first = layout_galley(fonts, job.clone(), 1.5);
            let second = layout_galley(fonts, job.clone(), 1.5);
            assert!(Arc::ptr_eq(&first, &second));
            let other_scale = layout_galley(fonts, job.clone(), 2.0);
            assert!(!Arc::ptr_eq(&first, &other_scale));
            with_fonts(|other_fonts| {
                let other_atlas = layout_galley(other_fonts, job, 1.5);
                assert!(!Arc::ptr_eq(&first, &other_atlas));
            });
        });
    }

    #[test]
    fn equal_raster_jobs_do_not_share_different_logical_scales() {
        with_fonts(|fonts| {
            let mut first = LayoutJob::simple(
                "same raster".into(),
                FontId::proportional(12.0),
                Color32::BLACK,
                200.0,
            );
            first.round_output_to_gui = false;
            first.sections[0].format.expand_bg = 0.0;
            let a = layout_galley(fonts, first, 1.5);
            let mut second = LayoutJob::simple(
                "same raster".into(),
                FontId::proportional(9.0),
                Color32::BLACK,
                150.0,
            );
            second.round_output_to_gui = false;
            second.sections[0].format.expand_bg = 0.0;
            let b = layout_galley(fonts, second.clone(), 2.0);
            assert_eq!(*b.job, second);
            assert!((a.size().x * 0.75 - b.size().x).abs() < 0.01);
        });
    }

    #[test]
    fn rounded_raster_width_does_not_replace_the_logical_job() {
        with_fonts(|fonts| {
            let first = LayoutJob::simple(
                "same raster".into(),
                FontId::proportional(12.0),
                Color32::BLACK,
                200.1,
            );
            let a = layout_galley(fonts, first, 0.5);
            let second = LayoutJob::simple(
                "same raster".into(),
                FontId::proportional(12.0),
                Color32::BLACK,
                200.2,
            );
            let b = layout_galley(fonts, second.clone(), 0.5);
            assert_eq!(*b.job, second);
            assert!(!Arc::ptr_eq(&a, &b));
        });
    }

    #[test]
    fn explicit_pitch_snaps_to_the_final_physical_pixel_grid() {
        with_fonts(|fonts| {
            let mut job = LayoutJob::simple(
                "one\ntwo\nthree\nfour".into(),
                FontId::proportional(12.0),
                Color32::BLACK,
                200.0,
            );
            job.sections[0].format.line_height = Some(16.8);
            for scale in [0.5, 1.5, 2.0, 4.0] {
                let zoomed = layout_galley(fonts, job.clone(), scale);
                for (index, row) in zoomed.rows.iter().enumerate() {
                    assert!(
                        (row.pos.y * scale * 2.0 - (index as f32 * 16.8 * scale * 2.0).round())
                            .abs()
                            < 0.001
                    );
                }
            }
        });
    }

    #[test]
    fn zoom_keeps_wrapping_and_multiline_cursor_offsets_in_document_units() {
        with_fonts(|fonts| {
            for text in [
                "A customer gets 5-Samples in the next package",
                "naïve café 👋 e\u{301}\nSecond line of text",
            ] {
                for width in [40.0, 60.0, 90.0, 150.0] {
                    let job = LayoutJob::simple(
                        text.into(),
                        FontId::proportional(12.0),
                        Color32::BLACK,
                        width,
                    );
                    let plain = super::super::rich_text::layout_galley(fonts, job.clone());
                    let expected: Vec<_> = plain.rows.iter().map(|row| row.text()).collect();
                    for scale in [0.5, 1.5, 2.0, 4.0] {
                        let zoomed = layout_galley(fonts, job.clone(), scale);
                        let actual: Vec<_> = zoomed.rows.iter().map(|row| row.text()).collect();
                        assert_eq!(actual, expected, "scale={scale}, width={width}");
                        let mut start = 0;
                        for row in &zoomed.rows {
                            for (index, glyph) in row.glyphs.iter().enumerate() {
                                if glyph.advance_width <= 0.0 {
                                    // Combining/continuation characters share
                                    // a caret position with the next glyph.
                                    continue;
                                }
                                let cursor = zoomed.cursor_from_pos(
                                    row.pos.to_vec2()
                                        + Vec2::new(
                                            glyph.pos.x + glyph.advance_width * 0.1,
                                            row.size.y * 0.5,
                                        ),
                                );
                                assert_eq!(cursor.index, CharIndex(start + index), "scale={scale}");
                            }
                            start += row.glyphs.len() + usize::from(row.ends_with_newline);
                        }
                    }
                }
            }
        });
    }

    /// A font cache with the app's fonts and an atlas `side` texels wide,
    /// as egui makes for a renderer whose largest texture is that.
    fn atlas(side: usize) -> Fonts {
        Fonts::new(options(side), crate::theme::fonts())
    }

    fn options(side: usize) -> TextOptions {
        TextOptions {
            max_texture_side: side,
            ..Default::default()
        }
    }

    /// Whether `galley`'s glyphs are rasterized at `scale` times their size.
    fn zoomed(galley: &Galley, scale: f32) -> bool {
        (galley.rows.iter().flat_map(|row| &row.glyphs))
            .filter(|glyph| !glyph.uv_rect.is_nothing())
            .all(|glyph| {
                let texels = f32::from(glyph.uv_rect.max[0] - glyph.uv_rect.min[0]);
                (texels - glyph.uv_rect.size.x * galley.pixels_per_point * scale).abs() < 0.01
            })
    }

    /// Two glyphs drawn from overlapping atlas rasters: the later was
    /// written over the earlier. One raster drawn twice is one glyph's.
    fn overlap(galleys: &[Arc<Galley>]) -> Option<(char, char)> {
        let mut rasters: Vec<_> = (galleys.iter())
            .flat_map(|galley| galley.rows.iter().flat_map(|row| &row.glyphs))
            .filter(|glyph| !glyph.uv_rect.is_nothing())
            .map(|glyph| (glyph.uv_rect.min, glyph.uv_rect.max, glyph.chr))
            .collect();
        rasters.sort_unstable_by_key(|&(min, max, _)| (min, max));
        rasters.dedup_by_key(|&mut (min, max, _)| (min, max));
        rasters.iter().enumerate().find_map(|(index, a)| {
            (rasters[index + 1..].iter())
                .find(|b| (0..2).all(|axis| a.0[axis] < b.1[axis] && b.0[axis] < a.1[axis]))
                .map(|b| (a.2, b.2))
        })
    }

    /// One pass's zoomed text: `plain` laid out first at 100% (as Preview
    /// lays out its page to find the glyphs that show), then `jobs` zoomed
    /// by `scale`. The galleys drawn, once no glyph was written over
    /// another, drawn or not: the atlas did not overflow.
    fn pass(
        fonts: &mut FontsView<'_>,
        plain: &[LayoutJob],
        jobs: &[LayoutJob],
        scale: f32,
    ) -> Vec<Arc<Galley>> {
        for job in plain {
            fonts.layout_job(job.clone());
        }
        let drawn: Vec<_> = (jobs.iter())
            .map(|job| layout_galley(fonts, job.clone(), scale))
            .collect();
        let fill = fonts.font_atlas_fill_ratio();
        assert!(fill < 1.0, "the atlas overflowed");
        assert_eq!(overlap(&drawn), None, "atlas {fill} full");
        drawn
    }

    fn glyphs(text: impl IntoIterator<Item = char>, size: f32) -> Vec<LayoutJob> {
        (text.into_iter())
            .map(|chr| {
                let font = FontId::proportional(size);
                LayoutJob::simple(chr.to_string(), font, Color32::BLACK, f32::INFINITY)
            })
            .collect()
    }

    fn letters() -> impl Iterator<Item = char> {
        ('A'..='Z')
            .chain('a'..='z')
            .chain('0'..='9')
            .chain('À'..='Ö')
            .chain('Ø'..='ö')
            .chain('ø'..='ÿ')
    }

    /// Zoomed rasters never take the font atlas past its end, where epaint
    /// writes glyphs over glyphs on screen, in the cases that overflowed it
    /// before it had a budget
    /// ([#2223](https://github.com/OpenMaker-Dev/openmaker/issues/2223)).
    /// Text past the budget keeps its 100% raster; with room, it is zoomed.
    #[test]
    fn zoomed_text_stays_within_the_font_atlas() {
        // Preview's poster at 400% and 2.5 pixels per point in egui's
        // smallest atlas: its page of 72-point letters, laid out at 100%
        // first, fills half the atlas, and few zoomed letters fit.
        let poster = glyphs(letters(), 72.0);
        let mut fonts = atlas(2048);
        let drawn = pass(&mut fonts.with_pixels_per_point(2.5), &poster, &poster, 4.0);
        assert!(drawn.iter().any(|galley| !zoomed(galley, 4.0)));
        // With room, every letter of it is zoomed.
        let mut fonts = atlas(8192);
        let drawn = pass(&mut fonts.with_pixels_per_point(1.0), &poster, &poster, 4.0);
        assert!(drawn.iter().all(|galley| zoomed(galley, 4.0)));

        // Layout mode's 11-point field captions at 400%, each of twelve
        // new characters after a shared table name.
        let mut fonts = atlas(2048);
        let mut view = fonts.with_pixels_per_point(2.0);
        let characters: Vec<char> = (view.characters(&FontFamily::Proportional).keys())
            .copied()
            .filter(|chr| !chr.is_control() && !chr.is_whitespace())
            .take(600)
            .collect();
        let captions: Vec<_> = (["D", "A", "B", "C"].iter())
            .flat_map(|prefix| {
                characters.chunks(12).map(move |group| {
                    let text = format!("People::{prefix}{}", String::from_iter(group));
                    LayoutJob::simple(
                        text,
                        FontId::proportional(11.0),
                        Color32::BLACK,
                        f32::INFINITY,
                    )
                })
            })
            .collect();
        let drawn = pass(&mut view, &[], &captions, 4.0);
        assert!(drawn.iter().any(|galley| zoomed(galley, 4.0)));
        assert!(drawn.iter().any(|galley| !zoomed(galley, 4.0)));

        // An editor's hint at 120 points, a character a line, too large to
        // zoom, beside a digit that is zoomed.
        let hint: String = (letters().chain('Ā'..='ŋ'))
            .map(|chr| format!("{chr}\n"))
            .collect();
        let hint = LayoutJob::simple(hint, FontId::proportional(120.0), Color32::BLACK, 150.0);
        let digit = glyphs(['8'], 120.0).remove(0);
        let mut fonts = atlas(4096);
        let drawn = pass(
            &mut fonts.with_pixels_per_point(1.0),
            &[],
            &[hint, digit],
            4.0,
        );
        assert!(!zoomed(&drawn[0], 4.0) && zoomed(&drawn[1], 4.0));

        // One font cache's rasters say nothing of another's on the thread.
        let letters = glyphs(('A'..='Z').chain('a'..='z').chain('0'..='9'), 100.0);
        let mut large = atlas(4096);
        let kept = pass(&mut large.with_pixels_per_point(1.0), &[], &letters, 4.0);
        let mut small = atlas(2048);
        pass(&mut small.with_pixels_per_point(1.0), &[], &letters, 4.0);
        drop(kept);
    }

    /// An ordinary wrapped field at 200% is zoomed on a fresh atlas and
    /// stays so frame after frame, whatever its zoomed wrap width rounds to.
    #[test]
    fn wrapped_field_text_stays_zoomed_frame_after_frame() {
        let text = "The quick brown fox jumps over the lazy dog. ".repeat(25);
        let style = ResolvedStyle {
            font_size: Some(12.0),
            ..Default::default()
        };
        for (text, rows) in [(&text[..], 17), (&text[..1030], 16)] {
            let mut fonts = atlas(2048);
            let mut previous: Option<Arc<Galley>> = None;
            for _ in 0..3 {
                fonts.begin_pass(options(2048), ViewportKey::default());
                let mut view = fonts.with_pixels_per_point(2.0);
                let job = super::super::rich_text::layout_job(&mut view, text, &style, None, 400.0);
                let galley = layout_galley(&mut view, job, 2.0);
                assert_eq!(galley.rows.len(), rows);
                assert!(zoomed(&galley, 2.0));
                if let Some(previous) = previous.replace(galley.clone()) {
                    assert!(Arc::ptr_eq(&previous, &galley));
                }
            }
        }
    }

    /// Zoomed text settles into an atlas that holds from pass to pass, so
    /// the frame is not rasterized anew every pass, and older text does not
    /// keep it from being zoomed.
    #[test]
    fn zoomed_text_settles_into_a_steady_atlas() {
        let letters = glyphs(('A'..='Z').chain('a'..='z').chain('0'..='9'), 100.0);
        let small = glyphs(('A'..='Z').chain('a'..='z'), 30.0);
        let cyrillic = glyphs(
            ('\u{400}'..='\u{4ff}').filter(|chr| !chr.is_control()),
            60.0,
        );
        // Large 100% text laid out among the zoomed text takes the first
        // atlas past epaint's clear; the next zooms less and holds. Text
        // laid out at 100% before, in an atlas not just cleared, is older:
        // the atlas is recycled at once, and then all the text is zoomed.
        for (older, jobs, all) in [(&[][..], &letters, false), (&cyrillic[..], &small, true)] {
            let mut fonts = atlas(2048);
            fonts.begin_pass(options(2048), ViewportKey::default());
            for job in older {
                fonts.with_pixels_per_point(2.0).layout_job(job.clone());
            }
            let mut frames = Vec::new();
            for index in 0..3 {
                if index > 0 {
                    fonts.begin_pass(options(2048), ViewportKey::default());
                }
                frames.push(pass(&mut fonts.with_pixels_per_point(2.0), &[], jobs, 4.0));
            }
            let same = |a: &[Arc<Galley>], b: &[Arc<Galley>]| {
                a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
            };
            assert!(!same(&frames[0], &frames[1]), "the first atlas was cleared");
            assert!(same(&frames[1], &frames[2]));
            assert!(fonts.font_atlas_fill_ratio() <= CLEAR_AT);
            assert_eq!(frames[2].iter().all(|galley| zoomed(galley, 4.0)), all);
        }
    }
}
