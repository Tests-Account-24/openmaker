//! Layer zoom must scale glyph rasterization as well as text geometry.
//! Build atlas glyphs at their final size, then return logical coordinates
//! for document painting and cursor hit testing. Application chrome uses
//! its ordinary font view and is unaffected.
//!
//! Zoomed rasters share epaint's one font atlas with all other text, so a
//! galley gets them only while the atlas has room ([`admit`]); past that
//! its text keeps its 100% raster, which the layer scales: soft. How epaint
//! 0.37 fills the atlas (`texture_atlas.rs`, `fonts.rs`): it is one texture
//! as wide as the renderer's largest texture side (at most 16,384 texels),
//! growing down in shelves, rows as tall as their tallest glyph and one
//! texel apart. Each window (egui viewport) has a galley cache of its own,
//! but all share the atlas. `Fonts::begin_pass`, at the start of any
//! window's pass, clears it only once it is more than [`CLEAR_AT`] full, so
//! a pass may start with that much in use. A glyph that does not fit below
//! the last shelf is written from a third of the way down, over glyphs the
//! pass may be drawing, and the atlas is cleared at the next pass. Its
//! height doubles while the height needed is at least its height, so
//! needing exactly the full side doubles it past the square instead; the
//! limits here stay short of both.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Weak},
};

use egui::{
    emath::TSTransform,
    epaint::{
        text::{FontData, FontsView, TextWrapping, MAX_GLYPH_SIZE},
        TextShape,
    },
    text::{ByteIndex, Galley, LayoutJob, LayoutSection},
    Color32, Pos2,
};

const MAX_ENTRIES: usize = 512;
const MAX_VERTICES: usize = 262_144;
const MAX_TEXT_BYTES: usize = 1_048_576;

/// epaint clears its font atlas at the start of a pass once it is fuller
/// than this share of its side (`Fonts::begin_pass`).
const CLEAR_AT: f32 = 0.8;
/// Zoomed rasters fill the atlas no further than this, and never take it
/// past [`CLEAR_AT`] on purpose: OpenMaker draws a window and then the
/// child windows it shows (`show_viewport_immediate`), and a clear at a
/// child's pass would drop the rasters of text the window has laid out but
/// not yet painted. The 10% up to the clear is for text a pass lays out at
/// 100% after its zoomed text, so that a frame drawn again is not
/// rasterized anew every pass; the 30% to the end is that text's room
/// before an overflow, more than the 20% egui leaves a pass's new text.
const ZOOMED_LIMIT: f32 = 0.7;
/// epaint rasterizes a glyph outline at up to four subpixel offsets
/// (`glyph_atlas.rs`, `SubpixelBin`).
const SUBPIXEL_BINS: usize = 4;
/// The most atlases (epaint font caches) whose zoomed rasters are followed.
const MAX_ATLASES: usize = 4;

/// A raster's atlas position, with the bits of the font size it is zoomed
/// to or was zoomed at.
type Raster = (u32, [u16; 2]);

struct Entry {
    // The unzoomed job's galley in epaint's cache. epaint drops it when it
    // clears the atlas, so while the cache returns this galley the
    // converted galley's rasters are in the atlas.
    source: Weak<Galley>,
    logical: Arc<Galley>,
}

/// The zoomed rasters in one atlas, from the first, whichever window and
/// pixel density laid them out. Heights are shares of its side.
struct Atlas {
    // Empty galleys in the galley caches of the windows and densities that
    // laid out zoomed text in it. epaint drops all of them when it clears
    // the atlas, and a window's when a pass of it did not lay it out.
    markers: Vec<Weak<Galley>>,
    // Font data of its definitions: the atlases one egui context makes in
    // turn share it, another context's do not.
    fonts: Option<Weak<FontData>>,
    id: u64,
    /// How full it was at the first zoomed text, when last seen, and how
    /// much zoomed text added.
    start: f32,
    seen: f32,
    zoomed: f32,
    /// How full zoomed rasters may fill it: [`ZOOMED_LIMIT`], less the 100%
    /// text laid out among the zoomed text of an atlas epaint cleared for
    /// being full, so that the same frame does not fill this one too.
    limit: f32,
    /// The glyph outlines zoomed in it, as far as known: the positions of
    /// one outline's 100% rasters (`sources`) and zoomed rasters
    /// (`targets`), at one zoomed font size, map to its index in `rasters`,
    /// which lists the zoomed ones. They are kept apart: a glyph zoomed is
    /// the same glyph's raster at a larger size, which may be another
    /// text's 100% raster and not zoomed itself.
    sources: HashMap<Raster, usize>,
    targets: HashMap<Raster, usize>,
    rasters: Vec<Vec<[u16; 2]>>,
}

impl Atlas {
    /// The 100% raster at `a` and the raster at `b` (atlas positions, with
    /// the bits of the zoomed font size), zoomed if `zoomed` and else
    /// another 100% one, are of one outline. epaint keys a raster by font
    /// face, glyph, pixel density, size in pixels and subpixel offset, so a
    /// raster's position stands for one glyph: two 100% rasters zoomed to
    /// one raster are one outline at two offsets. A 100% raster does not
    /// say its size in points, only in pixels, and two sizes a rounding
    /// apart can share it and still zoom to two; with the zoomed size, it
    /// names one zoomed outline.
    fn join(&mut self, a: Raster, b: Raster, zoomed: bool) {
        let known = (if zoomed { &self.targets } else { &self.sources }).get(&b);
        let index = match (self.sources.get(&a), known) {
            (Some(&index), Some(&other)) if index != other => {
                let all = self.sources.values_mut().chain(self.targets.values_mut());
                for at in all.filter(|at| **at == other) {
                    *at = index;
                }
                let moved = std::mem::take(&mut self.rasters[other]);
                self.rasters[index].extend(moved);
                index
            }
            (Some(&index), _) | (None, Some(&index)) => index,
            (None, None) => {
                self.rasters.push(Vec::new());
                self.rasters.len() - 1
            }
        };
        self.sources.insert(a, index);
        let known = if zoomed {
            &mut self.targets
        } else {
            &mut self.sources
        };
        if known.insert(b, index).is_none() && zoomed {
            self.rasters[index].push(b.1);
        }
    }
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
    let sections = sections(&logical_job, &original);
    let reshaped = reshaped(&original, &sections);
    let sizes: Vec<u32> = (sections.iter())
        .map(|&at| scaled_job.sections[at].format.font_id.size.to_bits())
        .collect();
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
    let mut before = fonts.font_atlas_fill_ratio();
    let Some(atlas) = CACHE.with(|cache| {
        admit(&mut cache.borrow_mut(), &marker, data, before, |atlas| {
            let fits = |atlas: &Atlas, used: f32| {
                let needed = demand(&original, &reshaped, &sizes, scale, side, atlas) / side;
                needed == 0.0 || used + needed <= atlas.limit
            };
            if fits(atlas, before) {
                return true;
            }
            let found = alike(
                fonts,
                &logical_job,
                &original,
                &reshaped,
                &sections,
                atlas.limit,
            );
            for (section, rasters) in found {
                let size = scaled_job.sections[section].format.font_id.size.to_bits();
                for pair in rasters.windows(2) {
                    atlas.join((size, pair[0]), (size, pair[1]), false);
                }
            }
            before = fonts.font_atlas_fill_ratio();
            fits(atlas, before)
        })
    }) else {
        return original;
    };
    let scaled = super::rich_text::layout_galley(fonts, forced_job);
    let after = fonts.font_atlas_fill_ratio();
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
        atlas.zoomed += (after - before).max(0.0);
        if !same_text {
            return;
        }
        // Glyph for glyph, the zoomed rasters are the 100% ones' when the
        // text is, but for glyphs that may have been shaped otherwise.
        let plain = original.rows.iter().flat_map(|row| &row.glyphs);
        let zoomed = scaled.rows.iter().flat_map(|row| &row.glyphs);
        for (((a, b), &reshaped), &size) in plain.zip(zoomed).zip(&reshaped).zip(&sizes) {
            if !reshaped && !a.uv_rect.is_nothing() && !b.uv_rect.is_nothing() {
                atlas.join((size, a.uv_rect.min), (size, b.uv_rect.min), true);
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
                },
            );
        });
    }
    logical
}

/// The atlas `marker` names, `used` of whose side is in use, when zoomed
/// rasters `fit` in it, given those in it and its limit.
fn admit(
    cache: &mut Cache,
    marker: &Arc<Galley>,
    fonts: Option<Weak<FontData>>,
    used: f32,
    fit: impl FnOnce(&mut Atlas) -> bool,
) -> Option<u64> {
    let marker = Arc::downgrade(marker);
    let same = |atlas: &Atlas| match (&atlas.fonts, &fonts) {
        (Some(a), Some(b)) => Weak::ptr_eq(a, b),
        _ => false,
    };
    let live = |atlas: &Atlas| atlas.markers.iter().any(|marker| marker.strong_count() > 0);
    let named = |atlas: &Atlas| {
        atlas
            .markers
            .iter()
            .any(|known| Weak::ptr_eq(known, &marker))
    };
    let index = if let Some(index) = cache.atlases.iter().position(named) {
        index
    } else if let Some(index) = (cache.atlases.iter())
        // Another window's or density's marker is still cached: epaint has
        // not cleared the atlas since, and it has only filled.
        .rposition(|atlas| same(atlas) && live(atlas) && atlas.seen <= used)
    {
        let markers = &mut cache.atlases[index].markers;
        markers.retain(|known| known.strong_count() > 0);
        markers.push(marker);
        index
    } else {
        // Seen past `CLEAR_AT`, an atlas of the same fonts was cleared for
        // being full.
        let other = (cache.atlases.iter())
            .filter(|atlas| same(atlas) && !live(atlas) && atlas.seen > CLEAR_AT)
            .map(|atlas| atlas.seen - atlas.zoomed - atlas.start)
            .fold(0.0, f32::max);
        cache.atlases.retain(live);
        if cache.atlases.len() >= MAX_ATLASES {
            cache.atlases.remove(0);
        }
        cache.next_atlas += 1;
        cache.atlases.push(Atlas {
            markers: vec![marker],
            fonts,
            id: cache.next_atlas,
            start: used,
            seen: used,
            zoomed: 0.0,
            limit: (ZOOMED_LIMIT - other).max(0.0),
            sources: HashMap::new(),
            targets: HashMap::new(),
            rasters: Vec::new(),
        });
        cache.atlases.len() - 1
    };
    let atlas = &mut cache.atlases[index];
    atlas.seen = used;
    // An overflowed atlas reports itself full; wait for its clear.
    if used >= 1.0 {
        return None;
    }
    fit(atlas).then_some(atlas.id)
}

/// Sets of `original`'s 100% rasters (of glyphs not [`reshaped`]) that are
/// one glyph at different subpixel offsets: a character's own glyph, which
/// laying the character out alone at each offset finds. It is looked for
/// where it saves most, for characters drawn more often than there are
/// offsets, from more than one 100% raster, most drawn first.
///
/// A character laid out alone may be rasterized anew, so each is laid out
/// only while a raster of the largest size epaint keeps still fits in the
/// atlas below `limit` of its side: these never overflow it, and a job that
/// is not zoomed after all keeps its 100% rasters intact. Each set comes
/// with the section of `job` it was laid out in.
fn alike(
    fonts: &mut FontsView<'_>,
    job: &LayoutJob,
    original: &Galley,
    reshaped: &[bool],
    sections: &[usize],
    limit: f32,
) -> Vec<(usize, Vec<[u16; 2]>)> {
    let mut seen: HashMap<_, (usize, Vec<_>)> = HashMap::new();
    let glyphs = original.rows.iter().flat_map(|row| &row.glyphs);
    for ((glyph, &reshaped), &section) in glyphs.zip(reshaped).zip(sections) {
        if !reshaped && !glyph.uv_rect.is_nothing() {
            let (count, rasters) = seen.entry((section, glyph.chr)).or_default();
            *count += 1;
            if !rasters.contains(&glyph.uv_rect.min) {
                rasters.push(glyph.uv_rect.min);
            }
        }
    }
    let mut wanted: Vec<_> = (seen.into_iter())
        .filter(|(_, (count, rasters))| *count > SUBPIXEL_BINS && rasters.len() > 1)
        .map(|(key, (count, _))| (count, key))
        .collect();
    wanted.sort_unstable_by(|a, b| b.cmp(a));
    let offset = (SUBPIXEL_BINS as f32 * original.pixels_per_point).recip();
    // A new raster opens at most a row as tall as epaint keeps, past a
    // texel's gap (`texture_atlas.rs`).
    let largest = (MAX_GLYPH_SIZE + 1) as f32 / fonts.font_image_size()[0] as f32;
    let mut found = Vec::new();
    for (_, (section, chr)) in wanted {
        let format = &job.sections[section].format;
        let mut rasters = Vec::new();
        for bin in 0..SUBPIXEL_BINS {
            if fonts.font_atlas_fill_ratio() + largest > limit {
                return found;
            }
            let mut alone = LayoutJob::default();
            alone.append(&chr.to_string(), bin as f32 * offset, format.clone());
            let galley = fonts.layout_job(alone);
            // The text has the character as one glyph (`force_logical_rows`);
            // alone, a font might shape it to more, each a raster.
            let [glyph] = galley.rows.first().map_or(&[][..], |row| &row.glyphs[..]) else {
                return found;
            };
            if glyph.chr == chr && !glyph.uv_rect.is_nothing() {
                rasters.push(glyph.uv_rect.min);
            }
        }
        found.push((section, rasters));
    }
    found
}

/// The section of `job` each of `galley`'s glyphs is in, in order.
fn sections(job: &LayoutJob, galley: &Galley) -> Vec<usize> {
    let (mut byte, mut section, mut sections) = (0, 0, Vec::new());
    // `force_logical_rows` checked that the rows spell the job's text.
    for row in &galley.rows {
        for glyph in &row.glyphs {
            while section + 1 < job.sections.len() && job.sections[section].byte_range.end.0 <= byte
            {
                section += 1;
            }
            sections.push(section);
            byte += glyph.chr.len_utf8();
        }
        byte += usize::from(row.ends_with_newline);
    }
    sections
}

/// Whether each of `galley`'s glyphs, in order, may be another glyph in the
/// zoomed layout's forced rows than its 100% raster shows, given the section
/// each is in. epaint shapes a section's text between hard line breaks as a
/// whole (`text_layout.rs`), and a font's contextual forms and ligatures
/// reach across spaces, by as far as the font says (Inter raises `+`
/// between capitals). The forced rows shape such text on either side of a
/// line it wrapped at apart, so any glyph of it may change. Other text is
/// shaped from the same characters with the same neighbors both times: the
/// forced rows keep the job's sections apart ([`force_logical_rows`]).
fn reshaped(galley: &Galley, sections: &[usize]) -> Vec<bool> {
    let (mut texts, mut paragraph) = (Vec::new(), 0);
    for (index, row) in galley.rows.iter().enumerate() {
        texts.extend(std::iter::repeat_n((paragraph, index), row.glyphs.len()));
        paragraph += usize::from(row.ends_with_newline);
    }
    let texts: Vec<_> = (texts.into_iter().zip(sections))
        .map(|((paragraph, row), &section)| ((section, paragraph), row))
        .collect();
    (texts.chunk_by(|a, b| a.0 == b.0))
        .flat_map(|text| std::iter::repeat_n(text[0].1 != text[text.len() - 1].1, text.len()))
        .collect()
}

/// The most atlas height, in texels, laying out `original`'s glyphs zoomed
/// by `scale`, each to the font size whose bits are in `sizes`, can add to
/// an atlas `side` texels wide, given its zoomed rasters.
///
/// A galley does not say which glyph a character was shaped to (a cluster
/// such as `O` and a combining mark, a ligature, a contextual form), but
/// its 100% raster's position does ([`Atlas::join`]). The glyphs drawn from
/// one 100% raster to one size are zoomed to at most one raster per
/// subpixel offset, less those of that outline already in the atlas. Glyphs
/// that may be shaped otherwise zoomed ([`reshaped`]) are each counted as a
/// new raster, as large as their own 100% raster zoomed.
///
/// A glyph's raster spans its outline's bounds rounded out to whole texels,
/// and hinting may move each edge by a texel: zoomed, it is at most `scale`
/// times its 100% raster and 2 texels, plus 2 for rounding and 2 for
/// hinting. A shelf ends where the next raster does not fit, so all but the
/// first and last shelves the new rasters open hold more than the atlas's
/// width less the widest one; and the shelves are no taller than the
/// rasters stacked.
fn demand(
    original: &Galley,
    reshaped: &[bool],
    sizes: &[u32],
    scale: f32,
    side: f32,
    atlas: &Atlas,
) -> f32 {
    let most = MAX_GLYPH_SIZE as f32;
    let zoom = |texels: u16| ((f32::from(texels) + 2.0) * scale + 4.0).min(most);
    // By known outline, else by 100% raster and size; glyphs counted alone
    // apart.
    let mut groups: HashMap<Result<usize, Raster>, (usize, [f32; 2])> = HashMap::new();
    let mut alone = Vec::new();
    let glyphs = original.rows.iter().flat_map(|row| &row.glyphs);
    for ((glyph, &reshaped), &size) in glyphs.zip(reshaped).zip(sizes) {
        let uv = glyph.uv_rect;
        if uv.is_nothing() {
            // Too small to leave ink, which it may gain zoomed in (Inter's
            // `¹` at 1.5 points and 1 pixel per point), or past epaint's
            // limit already: counted as a square three times its row height
            // (epaint's `font_height`) at the zoomed size, a little more
            // than a color glyph's three-em canvas. A combining mark's
            // empty continuation glyph is counted the same way, so
            // decomposed accents can leave text soft.
            if !glyph.chr.is_whitespace() {
                let ems = glyph.font_height * original.pixels_per_point * 3.0;
                alone.push([(ems * scale + 4.0).min(most); 2]);
            }
            continue;
        }
        let texels = [0, 1].map(|axis| zoom(uv.max[axis] - uv.min[axis]));
        if reshaped {
            alone.push(texels);
            continue;
        }
        let key = atlas.sources.get(&(size, uv.min)).copied();
        let group = groups
            .entry(key.ok_or((size, uv.min)))
            .or_insert((0, texels));
        group.0 += 1;
        group.1 = [0, 1].map(|axis| group.1[axis].max(texels[axis]));
    }
    let new = groups.into_iter().map(|(key, (count, size))| {
        let resident = key.map_or(0, |index| atlas.rasters[index].len());
        (count.min(SUBPIXEL_BINS.saturating_sub(resident)), size)
    });
    let (mut widths, mut heights, mut widest, mut tallest) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    for (count, [width, height]) in new.chain(alone.into_iter().map(|size| (1, size))) {
        if count > 0 {
            widths += count as f32 * (width + 1.0);
            heights += count as f32 * (height + 1.0);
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
                // Not `append`: it joins a section to the last when their
                // formats are equal, as the zoom can make two (line heights
                // a rounding apart), and epaint shapes a section as a whole.
                let at = forced.text.len();
                forced.text += &job.text[from..to];
                forced.sections.push(LayoutSection {
                    byte_range: ByteIndex(at)..ByteIndex(forced.text.len()),
                    ..section.clone()
                });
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
        text::{CharIndex, TextFormat},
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
    /// another, drawn or not: the atlas did not overflow. With all of
    /// `jobs` laid out first, the zoomed text also kept to its budget.
    fn pass(
        fonts: &mut FontsView<'_>,
        plain: &[LayoutJob],
        jobs: &[LayoutJob],
        scale: f32,
    ) -> Vec<Arc<Galley>> {
        for job in plain {
            fonts.layout_job(job.clone());
        }
        let first = fonts.font_atlas_fill_ratio();
        let drawn: Vec<_> = (jobs.iter())
            .map(|job| layout_galley(fonts, job.clone(), scale))
            .collect();
        let fill = fonts.font_atlas_fill_ratio();
        assert!(fill < 1.0, "the atlas overflowed");
        // Needing exactly its side, the atlas doubles and reports half.
        let [width, height] = fonts.font_image_size();
        assert!(height <= width, "the atlas grew to {height} by {width}");
        assert_eq!(overlap(&drawn), None, "atlas {fill} full");
        if plain == jobs {
            assert!(
                fill <= first.max(ZOOMED_LIMIT),
                "atlas {first} → {fill} full"
            );
        }
        drawn
    }

    /// Whether two passes drew the same galleys: their rasters held.
    fn same(a: &[Arc<Galley>], b: &[Arc<Galley>]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
    }

    fn jobs(texts: impl IntoIterator<Item = String>, size: f32) -> Vec<LayoutJob> {
        let font = FontId::proportional(size);
        (texts.into_iter())
            .map(|text| LayoutJob::simple(text, font.clone(), Color32::BLACK, f32::INFINITY))
            .collect()
    }

    fn glyphs(text: impl IntoIterator<Item = char>, size: f32) -> Vec<LayoutJob> {
        jobs(text.into_iter().map(String::from), size)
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
        let captions = (["D", "A", "B", "C"].iter()).flat_map(|prefix| {
            let groups = characters.chunks(12).map(String::from_iter);
            groups.map(move |group| format!("People::{prefix}{group}"))
        });
        let captions = jobs(captions, 11.0);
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
        let alphanumerics = glyphs(('A'..='Z').chain('a'..='z').chain('0'..='9'), 100.0);
        let mut large = atlas(4096);
        let kept = pass(
            &mut large.with_pixels_per_point(1.0),
            &[],
            &alphanumerics,
            4.0,
        );
        let mut small = atlas(2048);
        pass(
            &mut small.with_pixels_per_point(1.0),
            &[],
            &alphanumerics,
            4.0,
        );
        drop(kept);

        // `O` and a combining mark is one cluster, shaped to an outline of
        // its own that still reports `O` and the 100% raster size of the
        // others: eight such pairs, then each eight times over.
        let marks = "\u{300}\u{301}\u{302}\u{306}\u{309}\u{30b}\u{30c}\u{30f}";
        let pairs: Vec<String> = marks.chars().map(|mark| format!("O{mark}")).collect();
        let repeated = pairs.iter().map(|pair| pair.repeat(8));
        let accented = jobs(pairs.iter().cloned().chain(repeated), 62.0);
        let mut fonts = atlas(2048);
        let mut view = fonts.with_pixels_per_point(2.0);
        pass(&mut view, &accented, &accented, 4.0);

        // An option set's 72-point labels, each laid out at 100% just
        // before it is zoomed (`options.rs` now lays out all of them first).
        let cyrillic = ('\u{410}'..='\u{437}').collect();
        let labels = jobs(
            [letters().collect(), "A".into(), "a".into(), cyrillic],
            72.0,
        );
        let mut fonts = atlas(2048);
        pass(&mut fonts.with_pixels_per_point(2.5), &[], &labels, 4.0);

        // A 20-point letter zoomed 4× is the 80-point letter's 100% raster,
        // which says nothing of what the 80-point letter takes zoomed.
        let runs = |size| jobs(('A'..='H').map(|chr| chr.to_string().repeat(16)), size);
        let mixed = [runs(20.0), runs(80.0)].concat();
        let mut fonts = atlas(2048);
        pass(&mut fonts.with_pixels_per_point(2.0), &mixed, &mixed, 4.0);

        // Two sizes a hair apart are one size in pixels at 2.5 pixels per
        // point, so one 100% raster, but zoomed they are two.
        let runs = |size| jobs(letters().map(|chr| chr.to_string().repeat(32)), size);
        let close = [runs(12.999996), runs(12.999997)].concat();
        let mut fonts = atlas(2048);
        pass(&mut fonts.with_pixels_per_point(2.5), &close, &close, 3.0);

        // Inter raises an operator between capitals. Wrapped before the
        // last `I`, the zoomed layout's rows shape `I + ` apart from it and
        // the plus is plain, another glyph than the one its 100% raster
        // shows; unwrapped, the same 100% raster is the raised plus zoomed.
        // A space at a size of its own before each moves the rest to
        // another subpixel offset.
        let spaced = |space: f32, text: &str, width: f32| {
            let mut job = LayoutJob::default();
            job.wrap.max_width = width;
            for (text, size) in [(" ", space), (text, 40.0)] {
                job.append(
                    text,
                    0.0,
                    TextFormat::simple(FontId::proportional(size), Color32::BLACK),
                );
            }
            job
        };
        let operators = |width| {
            ("+×<>±÷≈=−".chars()).flat_map(move |op| {
                ([3.08, 3.17, 3.26, 3.35].into_iter())
                    .map(move |space| spaced(space, &format!("I {op} I"), width))
            })
        };
        let raised: Vec<_> = ((0..16).map(|k| spaced(2.0 + k as f32 * 0.09, "I", f32::INFINITY)))
            .chain(operators(62.0))
            .chain(glyphs(letters(), 13.0))
            .chain(operators(f32::INFINITY))
            .collect();
        let mut fonts = atlas(2048);
        pass(&mut fonts.with_pixels_per_point(2.5), &raised, &raised, 4.0);

        // Line heights a rounding apart keep `I + ` and the last `I` in two
        // sections, shaped apart with a plain plus; zoomed 300% the two
        // formats are one, and joined they would raise the plus, with no
        // wrap. The plain plus and `I` are zoomed first at each offset.
        let parted = |space: usize, parts: &[(&str, Option<f32>)]| {
            let mut job = LayoutJob::default();
            let format = |size: f32, line_height| TextFormat {
                line_height,
                ..TextFormat::simple(FontId::proportional(size), Color32::BLACK)
            };
            job.append(" ", 0.0, format(space as f32, None));
            for &(text, height) in parts {
                job.append(text, 0.0, format(53.0, height));
            }
            job
        };
        let prefixes = ("I+×<>±÷≈=−".chars())
            .flat_map(|chr| (2..18).map(move |space| parted(space, &[(&chr.to_string(), None)])));
        let operators = ("+×<>±÷≈=−".chars()).flat_map(|op| {
            (2..18).map(move |space| {
                parted(
                    space,
                    &[
                        (&format!("I {op} "), Some(53.000008)),
                        ("I", Some(53.00001)),
                    ],
                )
            })
        });
        let joined: Vec<_> = (prefixes.chain(glyphs(letters(), 19.0)))
            .chain(operators)
            .collect();
        let mut fonts = atlas(2048);
        let drawn = pass(&mut fonts.with_pixels_per_point(2.5), &joined, &joined, 3.0);
        // The 144 operator jobs, last, stay sharp.
        assert!(drawn[drawn.len() - 144..]
            .iter()
            .all(|galley| zoomed(galley, 3.0)));

        // Characters each drawn five times at two offsets, in an atlas half
        // full of them: laying each out alone would rasterize more than
        // fits, so the job keeps its 100% rasters, untouched.
        let staggered = (letters().take(120))
            .map(|chr| format!("{chr}\n {chr}\n{chr}\n {chr}\n{chr}\n"))
            .collect();
        let staggered = jobs([staggered], 72.0);
        let mut fonts = atlas(2048);
        let plain = (fonts.with_pixels_per_point(2.0)).layout_job(staggered[0].clone());
        let (fill, before) = (fonts.font_atlas_fill_ratio(), texels(&fonts, &plain));
        let drawn = pass(&mut fonts.with_pixels_per_point(2.0), &[], &staggered, 4.0);
        assert!(!zoomed(&drawn[0], 4.0));
        assert_eq!(fonts.font_atlas_fill_ratio(), fill);
        assert!(texels(&fonts, &plain) == before, "glyphs were written over");

        // Inter's superscript one at 1.5 points and 1 pixel per point
        // leaves no ink at 100%, but zoomed 400% it is 2 by 3 texels, with
        // no room left below 100% `W`s that fill the atlas.
        let filled: Vec<_> = ((0..24).map(|i| 467.0 + i as f32 * 0.001))
            .chain([311.0])
            .flat_map(|size| glyphs(['W'], size))
            .chain(glyphs(['¹'], 1.5))
            .collect();
        let mut fonts = atlas(2048);
        pass(&mut fonts.with_pixels_per_point(1.0), &filled, &filled, 4.0);
    }

    /// The texels of `galley`'s rasters in `fonts`' atlas.
    fn texels(fonts: &Fonts, galley: &Galley) -> Vec<Color32> {
        let image = fonts.texture_atlas().image();
        (galley.rows.iter().flat_map(|row| &row.glyphs))
            .flat_map(|glyph| {
                let ([left, top], [right, bottom]) = (glyph.uv_rect.min, glyph.uv_rect.max);
                (top..bottom).flat_map(move |y| {
                    (left..right).map(move |x| image[(usize::from(x), usize::from(y))])
                })
            })
            .collect()
    }

    /// Windows (egui viewports) have galley caches of their own but share
    /// the one atlas, and its budget: zoomed text never takes the atlas
    /// past epaint's clear, which the next window's pass would make before
    /// the window drawn first paints, and two windows' zoomed text settles
    /// instead of clearing the atlas every frame.
    #[test]
    fn windows_share_one_atlas_budget() {
        let (parent, child) = (ViewportKey::new(1), ViewportKey::new(2));
        // The poster's page and its zoomed letters in the parent window,
        // then one small zoomed letter in a child window.
        let poster = glyphs(letters(), 72.0);
        let mut fonts = atlas(2048);
        fonts.begin_pass(options(2048), parent);
        let mut view = fonts.with_pixels_per_point_for_viewport(2.5, parent);
        let mut drawn = pass(&mut view, &poster, &poster, 4.0);
        let fill = fonts.font_atlas_fill_ratio();
        fonts.begin_pass(options(2048), child);
        let cleared = fonts.font_atlas_fill_ratio() < fill;
        assert!(!cleared, "the child's pass cleared the parent's rasters");
        let mut view = fonts.with_pixels_per_point_for_viewport(2.5, child);
        drawn.extend(pass(&mut view, &[], &glyphs(['A'], 12.0), 4.0));
        assert_eq!(overlap(&drawn), None);

        // A-Z in the parent and a-z in the child, frame after frame.
        let upper = glyphs('A'..='Z', 45.0);
        let lower = glyphs('a'..='z', 45.0);
        let mut fonts = atlas(2048);
        let mut frames: Vec<Vec<Arc<Galley>>> = Vec::new();
        for _ in 0..4 {
            let mut frame = Vec::new();
            for (key, jobs) in [(parent, &upper), (child, &lower)] {
                fonts.begin_pass(options(2048), key);
                let mut view = fonts.with_pixels_per_point_for_viewport(2.0, key);
                frame.extend(pass(&mut view, &[], jobs, 4.0));
            }
            assert_eq!(overlap(&frame), None);
            assert!(fonts.font_atlas_fill_ratio() <= CLEAR_AT);
            frames.push(frame);
        }
        assert!(frames.windows(2).all(|pair| same(&pair[0], &pair[1])));
        assert!(frames[0].iter().any(|galley| zoomed(galley, 4.0)));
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
    /// the frame is not rasterized anew every pass: large 100% text laid
    /// out among the zoomed text takes the first atlas past epaint's clear,
    /// and the next zooms less and holds.
    #[test]
    fn zoomed_text_settles_into_a_steady_atlas() {
        let letters = glyphs(('A'..='Z').chain('a'..='z').chain('0'..='9'), 100.0);
        let mut fonts = atlas(2048);
        let mut frames = Vec::new();
        for _ in 0..3 {
            fonts.begin_pass(options(2048), ViewportKey::default());
            frames.push(pass(
                &mut fonts.with_pixels_per_point(2.0),
                &[],
                &letters,
                4.0,
            ));
        }
        assert!(!same(&frames[0], &frames[1]), "the first atlas was cleared");
        assert!(same(&frames[1], &frames[2]));
        assert!(fonts.font_atlas_fill_ratio() <= CLEAR_AT);
        assert!(frames[2].iter().any(|galley| zoomed(galley, 4.0)));
    }
}
