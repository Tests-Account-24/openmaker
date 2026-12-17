//! Portable vector reports. Pagination is shared with future Preview/printing;
//! this backend embeds the bundled OFL Inter and Liberation Sans fonts,
//! independently of OS fonts.
//! Static layout pictures are decoded once per owner and embedded as image
//! XObjects; nothing else is rasterized.
//! Unsupported content and text overflow fail before any destination is opened.

pub(crate) mod checkbox;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::document::LabelTurn;
use om_layout::pagination::{paginate, BreakGroups, PageSize, ReportPlan};
use om_layout::{
    sliding, BreakField, Color, GraphicFormat, Layout, LayoutObject, LibraryImage,
    LibraryImageFormat, ObjectKind, Part, PartKind, Rect, ResolvedStyle,
};
use pdf_writer::types::{CidFontType, FontFlags, PageMode, SystemInfo, UnicodeCmap};
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Ref, Str};

const REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const BOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
/// Liberation Sans 2.1.5 (SIL OFL 1.1), metric-compatible with Arial.
/// Reports also use it for Helvetica and as an approximation for Optima.
pub(crate) const SANS: &[u8] = include_bytes!("../assets/fonts/LiberationSans-Regular.ttf");
pub(crate) const SANS_BOLD: &[u8] = include_bytes!("../assets/fonts/LiberationSans-Bold.ttf");
/// Liberation Sans Italic and Bold Italic 2.1.5, metric-compatible with
/// Arial Italic and Arial Bold Italic.
pub(crate) const SANS_ITALIC: &[u8] = include_bytes!("../assets/fonts/LiberationSans-Italic.ttf");
pub(crate) const SANS_BOLD_ITALIC: &[u8] =
    include_bytes!("../assets/fonts/LiberationSans-BoldItalic.ttf");

/// The faces report text is set in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ReportFace {
    Inter,
    InterBold,
    /// Liberation Sans for Arial, Helvetica and Optima.
    Sans,
    SansBold,
    SansItalic,
    SansBoldItalic,
}

/// Pro draws condensed upright Optima with the regular face even for bold
/// (layout-model.md 6.5). The stroke widens the ink but not the advance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stretch {
    Normal,
    Condensed,
    CondensedBold,
}

impl Stretch {
    pub(crate) fn scale(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::Condensed | Self::CondensedBold => 0.9,
        }
    }

    pub(crate) fn stroke(self) -> f64 {
        if self == Self::CondensedBold {
            0.5
        } else {
            0.0
        }
    }
}

fn bold(weight: Option<i32>) -> bool {
    weight.is_some_and(|w| w == 2 || w >= 600)
}

impl ReportFace {
    pub(crate) const ALL: [ReportFace; 6] = [
        ReportFace::Inter,
        ReportFace::InterBold,
        ReportFace::Sans,
        ReportFace::SansBold,
        ReportFace::SansItalic,
        ReportFace::SansBoldItalic,
    ];

    /// Choose the bundled face from the first family and the requested
    /// weight and slant. Check glyph coverage on the case-transformed text.
    /// Only upright Optima can fall back to Inter for missing glyphs.
    /// Condensed upright Optima also gets its scale and bold stroke.
    fn of(style: &ResolvedStyle, text: &str) -> Result<(Self, Stretch), ReportError> {
        let bold = bold(style.font_weight);
        let italic = matches!(style.font_style, Some(2 | 3));
        let family = style
            .font_family
            .as_deref()
            .and_then(|families| families.split(',').next())
            .map(|family| {
                family
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_ascii_lowercase()
            });
        if !italic && style.font_stretch == Some(6) && family.as_deref() == Some("optima") {
            let face = Self::Sans.face();
            let font = if text
                .chars()
                .all(|ch| ch.is_ascii() || face.glyph_index(ch).is_some())
            {
                Self::Sans
            } else {
                Self::Inter
            };
            return Ok((
                font,
                if bold {
                    Stretch::CondensedBold
                } else {
                    Stretch::Condensed
                },
            ));
        }
        // Liberation Sans comes closer to the measured Optima caption
        // width (layout-model.md 6.5). Keep Inter for the whole text if
        // switching would lose a glyph.
        if family.as_deref() == Some("optima") && !italic {
            let substitute = if bold { Self::SansBold } else { Self::Sans };
            let face = substitute.face();
            if text
                .chars()
                .all(|ch| ch.is_ascii() || face.glyph_index(ch).is_some())
            {
                return Ok((substitute, Stretch::Normal));
            }
        }
        let sans = matches!(family.as_deref(), Some("arial" | "helvetica"))
            || (italic && family.as_deref() == Some("optima"));
        let face = match (sans, bold, italic) {
            (false, false, false) => ReportFace::Inter,
            (false, true, false) => ReportFace::InterBold,
            (false, _, true) => {
                return Err(ReportError::unsupported(
                    "Italic report text is supported only in Arial, Helvetica and Optima",
                ))
            }
            (true, false, false) => ReportFace::Sans,
            (true, true, false) => ReportFace::SansBold,
            (true, false, true) => ReportFace::SansItalic,
            (true, true, true) => ReportFace::SansBoldItalic,
        };
        Ok((face, Stretch::Normal))
    }

    fn index(self) -> usize {
        self as usize
    }

    fn bytes(self) -> &'static [u8] {
        match self {
            ReportFace::Inter => REGULAR,
            ReportFace::InterBold => BOLD,
            ReportFace::Sans => SANS,
            ReportFace::SansBold => SANS_BOLD,
            ReportFace::SansItalic => SANS_ITALIC,
            ReportFace::SansBoldItalic => SANS_BOLD_ITALIC,
        }
    }

    pub(crate) fn face(self) -> ttf_parser::Face<'static> {
        ttf_parser::Face::parse(self.bytes(), 0).expect("bundled report font")
    }

    /// The page resource name, and the font's PostScript name.
    pub(crate) fn names(self) -> (&'static [u8], &'static [u8]) {
        match self {
            ReportFace::Inter => (b"F1", b"Inter-Regular"),
            ReportFace::InterBold => (b"F2", b"Inter-SemiBold"),
            ReportFace::Sans => (b"F3", b"LiberationSans"),
            ReportFace::SansBold => (b"F4", b"LiberationSans-Bold"),
            ReportFace::SansItalic => (b"F5", b"LiberationSans-Italic"),
            ReportFace::SansBoldItalic => (b"F6", b"LiberationSans-BoldItalic"),
        }
    }

    pub(crate) fn is_sans(self) -> bool {
        !matches!(self, ReportFace::Inter | ReportFace::InterBold)
    }
}

// The interface between a host's data and this renderer lives in
// om-report, so that OpenMaker Server can give its own report content
// (#104).
pub use om_report::{
    in_row, ContentContext, PdfReport, PdfView, PortalRowContext, ReportContent, ReportError,
    ReportText,
};

/// A color as the PDF paints it: RGB, and its opacity in 255ths when it is
/// translucent (8 bits, as Browse's `Color32` keeps it).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Paint {
    rgb: [f32; 3],
    alpha: Option<u8>,
}

/// `color` as a [`Paint`]; `None` when it is fully transparent (nothing is
/// drawn).
fn paint(color: Color) -> Result<Option<Paint>, ReportError> {
    let values = [color.red, color.green, color.blue, color.alpha];
    if values
        .iter()
        .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
    {
        return Err(ReportError::unsupported(
            "Invalid report colors are unsupported",
        ));
    }
    let alpha = (color.alpha * 255.0).round() as u8;
    Ok((alpha != 0).then_some(Paint {
        rgb: [color.red, color.green, color.blue],
        alpha: (alpha != u8::MAX).then_some(alpha),
    }))
}

/// The page resource name of the graphics state with opacity `alpha`.
fn alpha_name(alpha: u8) -> String {
    format!("A{alpha}")
}

/// Before painting with `paint`: a translucent paint opens a graphics state
/// with its opacity (fill and stroke alike, as one paint operation follows),
/// recorded in `alphas` for the page's resources. [`close`] ends it after
/// that operation, so later drawing is opaque again. Returns whether a
/// state was opened. Call it before building the path.
fn open(c: &mut Content, paint: &Paint, alphas: &mut BTreeSet<u8>) -> bool {
    let Some(alpha) = paint.alpha else {
        return false;
    };
    alphas.insert(alpha);
    c.save_state()
        .set_parameters(Name(alpha_name(alpha).as_bytes()));
    true
}
fn close(c: &mut Content, opened: bool) {
    if opened {
        c.restore_state();
    }
}

/// Opens `color` ([`open`]) and sets it as the fill color: `Some(opened)`
/// when it paints anything.
fn fill(
    c: &mut Content,
    color: Option<Color>,
    alphas: &mut BTreeSet<u8>,
) -> Result<Option<bool>, ReportError> {
    let Some(paint) = color.map(paint).transpose()?.flatten() else {
        return Ok(None);
    };
    let opened = open(c, &paint, alphas);
    c.set_fill_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2]);
    Ok(Some(opened))
}
fn pdf_rect(c: &mut Content, r: &Rect, height: f64) {
    c.rect(
        r.left as f32,
        (height - r.bottom) as f32,
        r.width() as f32,
        r.height() as f32,
    );
}
/// Style properties 32-35: the top-right, bottom-right, bottom-left and
/// top-left corner radii (layout-model.md 6.5).
const CORNER_RADII: [i32; 4] = [32, 33, 34, 35];

/// The radius `what`'s four corners share, in points (0 for square
/// corners), read through `property` ([`om_layout::Property::radius_points`]:
/// a length or a `coordVal` of two equal lengths). Corners that differ, an
/// elliptical corner, and a radius in a relative unit (`%`, `em`, `line`)
/// or an automatic value refuse the report: drawing such a frame square,
/// or with guessed corners, would not be what FileMaker shows.
fn corner_radius<'a>(
    property: impl Fn(i32) -> Option<&'a om_layout::Property>,
    what: &str,
) -> Result<f64, ReportError> {
    let mut shared = None;
    for id in CORNER_RADII {
        let corner = match property(id) {
            None => 0.0,
            Some(p) => p
                .radius_points()
                .filter(|radius| *radius >= 0.0)
                .ok_or_else(|| {
                    ReportError::unsupported(format!(
                        "{what} has an elliptical corner or a corner radius in a relative unit \
                         or an automatic value; only circular absolute radii print"
                    ))
                })?,
        };
        match shared {
            None => shared = Some(corner),
            Some(radius) if radius == corner => {}
            Some(_) => {
                return Err(ReportError::unsupported(format!(
                    "{what} has corners of different radii; only equal corners print"
                )))
            }
        }
    }
    Ok(shared.unwrap_or(0.0))
}

/// `radius` reduced to half of `r`'s smaller side, as CSS reduces it.
fn fitted_radius(r: &Rect, radius: f64) -> f64 {
    radius.min(r.width() / 2.0).min(r.height() / 2.0).max(0.0)
}

/// The closed outline of `r` with corners of `radius` (already fitted):
/// four Bézier quarter arcs, as ovals are drawn.
fn rounded_rect(c: &mut Content, r: &Rect, height: f64, radius: f64) {
    let (left, right) = (r.left as f32, r.right as f32);
    let (top, bottom) = ((height - r.top) as f32, (height - r.bottom) as f32);
    let radius = radius as f32;
    let k = 0.552_284_8 * radius;
    c.move_to(left + radius, top)
        .line_to(right - radius, top)
        .cubic_to(
            right - radius + k,
            top,
            right,
            top - radius + k,
            right,
            top - radius,
        )
        .line_to(right, bottom + radius)
        .cubic_to(
            right,
            bottom + radius - k,
            right - radius + k,
            bottom,
            right - radius,
            bottom,
        )
        .line_to(left + radius, bottom)
        .cubic_to(
            left + radius - k,
            bottom,
            left,
            bottom + radius - k,
            left,
            bottom + radius,
        )
        .line_to(left, top - radius)
        .cubic_to(
            left,
            top - radius + k,
            left + radius - k,
            top,
            left + radius,
            top,
        )
        .close_path();
}

/// An object's or part's fill, its image fill (`layers`) and its borders.
/// `radius` is the corners' (`corner_radius`): a rounded frame's fill
/// takes the rounded shape, and its border, which must be the same on every
/// side, follows it inside the bounds. `images` collects the pictures the
/// page draws ([`image_index`]).
fn box_style(
    c: &mut Content,
    r: &Rect,
    height: f64,
    (style, layers): (&ResolvedStyle, &[(Arc<Picture>, Rect)]),
    radius: f64,
    images: &mut Vec<Arc<Picture>>,
    alphas: &mut BTreeSet<u8>,
) -> Result<(), ReportError> {
    let radius = fitted_radius(r, radius);
    if let Some(opened) = fill(c, style.background, alphas)? {
        if radius > 0.0 {
            rounded_rect(c, r, height, radius);
        } else {
            pdf_rect(c, r, height);
        }
        c.fill_nonzero();
        close(c, opened);
    }
    // Between the fill and the border, as Browse paints them: the last
    // layer first, so that the first lies on top, each stretched over its
    // frame and clipped to the rounded one. A square frame needs no clip:
    // an object's layers fill its bounds, and a part's are clipped to it.
    if !layers.is_empty() {
        c.save_state();
        if radius > 0.0 {
            rounded_rect(c, r, height, radius);
            c.clip_nonzero().end_path();
        }
        for (picture, frame) in layers.iter().rev() {
            draw_picture(c, frame, height, images, picture);
        }
        c.restore_state();
    }
    if radius > 0.0 {
        return rounded_border(c, r, height, style, radius, alphas);
    }
    for side in 0..4 {
        let width = style.border_width[side].unwrap_or(0.0);
        if !width.is_finite() || width < 0.0 {
            return Err(ReportError::unsupported("Invalid border width"));
        }
        if width == 0.0 || matches!(style.border_style[side], Some(0 | 1)) {
            continue;
        }
        if !matches!(style.border_style[side], None | Some(5)) {
            return Err(ReportError::unsupported(
                "Only solid report borders are supported",
            ));
        }
        let color = style.border_color[side].unwrap_or(Color {
            alpha: 1.0,
            ..Default::default()
        });
        let Some(paint) = paint(color)? else {
            continue;
        };
        let opened = open(c, &paint, alphas);
        c.set_stroke_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2])
            .set_line_width(width as f32);
        // Keep the complete stroke inside the object's bounds.
        let (l, t, rr, b) = (
            r.left + width / 2.0,
            r.top + width / 2.0,
            r.right - width / 2.0,
            r.bottom - width / 2.0,
        );
        let (x, y, xx, yy) = match side {
            0 => (l, t, rr, t),
            1 => (rr, t, rr, b),
            2 => (rr, b, l, b),
            _ => (l, b, l, t),
        };
        c.move_to(x as f32, (height - y) as f32)
            .line_to(xx as f32, (height - yy) as f32)
            .stroke();
        close(c, opened);
    }
    Ok(())
}

/// A rounded frame's border: one stroke along the rounded outline, inset by
/// half its width so it stays inside the bounds, as the square frame's
/// sides do. Every side must draw the same solid border, or none may.
fn rounded_border(
    c: &mut Content,
    r: &Rect,
    height: f64,
    style: &ResolvedStyle,
    radius: f64,
    alphas: &mut BTreeSet<u8>,
) -> Result<(), ReportError> {
    let mut sides = Vec::with_capacity(4);
    for side in 0..4 {
        let width = style.border_width[side].unwrap_or(0.0);
        if !width.is_finite() || width < 0.0 {
            return Err(ReportError::unsupported("Invalid border width"));
        }
        if width == 0.0 || matches!(style.border_style[side], Some(0 | 1)) {
            sides.push(None);
            continue;
        }
        if !matches!(style.border_style[side], None | Some(5)) {
            return Err(ReportError::unsupported(
                "Only solid report borders are supported",
            ));
        }
        let color = paint(style.border_color[side].unwrap_or(Color {
            alpha: 1.0,
            ..Default::default()
        }))?;
        sides.push(color.map(|color| (width, color)));
    }
    if sides.iter().any(|side| *side != sides[0]) {
        return Err(ReportError::unsupported(
            "A rounded report frame's border differs between its sides; only the same border on \
             every side prints",
        ));
    }
    let Some((width, paint)) = sides[0] else {
        return Ok(());
    };
    if width >= r.width().min(r.height()) {
        return Err(ReportError::unsupported(
            "A rounded report frame's border is too wide for its bounds",
        ));
    }
    let inset = Rect {
        left: r.left + width / 2.0,
        top: r.top + width / 2.0,
        right: r.right - width / 2.0,
        bottom: r.bottom - width / 2.0,
        ..Default::default()
    };
    let opened = open(c, &paint, alphas);
    c.set_stroke_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2])
        .set_line_width(width as f32);
    rounded_rect(
        c,
        &inset,
        height,
        fitted_radius(&inset, radius - width / 2.0),
    );
    c.stroke();
    close(c, opened);
    Ok(())
}

fn covers_text(rich: &om_layout::StyledText) -> bool {
    let runs = &rich.character_runs;
    let text = rich.text.as_str();
    runs.first().is_some_and(|r| r.range.start == 0)
        && runs.last().is_some_and(|r| r.range.end == text.len())
        && runs.windows(2).all(|w| w[0].range.end == w[1].range.start)
        && runs.iter().all(|r| {
            r.range.start < r.range.end
                && text.is_char_boundary(r.range.start)
                && text.is_char_boundary(r.range.end)
        })
}

/// A replacement takes the opening delimiter's character style
/// (layout-model.md 8.2). Only when it replaces the entire object can
/// we use that one style without remapping any remaining literal runs.
fn single_merge_field(object: &LayoutObject, rich: &om_layout::StyledText) -> bool {
    object.kind() == ObjectKind::Text
        && matches!(
            object.text_runs.as_slice(),
            [om_layout::TextRun::MergeField(_)]
        )
        && object.merge_source.as_deref() == Some(rich.text.as_str())
        && covers_text(rich)
}

/// Two stored runs, with no overrides on the second. A field's replacement
/// can change length, so match its stored token before substitution.
enum TextPair<'a> {
    Merge(&'a str),
    Literal { text: &'a str, split: usize },
}

fn text_pair(object: &LayoutObject) -> Option<TextPair<'_>> {
    use om_layout::TextRun;
    let rich = object.rich_text.as_ref()?;
    let [first, second] = rich.character_runs.as_slice() else {
        return None;
    };
    // Only the font and size mask bits are understood for this pair.
    // Leave unknown extensions and other combinations on the refusal path.
    let simple = |s: &om_layout::CharacterStyle, mask| {
        matches!(s.raw.len(), 12 | 13)
            && s.raw.starts_with(&[0, mask])
            && s.raw.get(12).is_none_or(|&extension| extension == 0)
            && s.faces.is_none()
            && s.face_mask.is_none()
            && s.color.is_none()
    };
    if object.kind() != ObjectKind::Text
        || object.slide_up().is_some()
        || object.flags & sliding::LEFT != 0
        || !object.calcs.conditions.is_empty()
        || !covers_text(rich)
        || first.style.font_size.is_none()
        || !simple(&second.style, 0)
        || second.style.font_id.is_some()
        || second.style.font_family.is_some()
        || second.style.font_size.is_some()
    {
        return None;
    }
    match object.text_runs.as_slice() {
        [TextRun::Literal(prefix), TextRun::MergeField(_)]
            if object.merge_source.as_deref() == Some(&rich.text)
                && rich.text.get(first.range.clone()) == Some(prefix)
                && object
                    .stored_merge_field_ranges()
                    .eq([second.range.clone()])
                && !merges(prefix)
                && simple(&first.style, 3)
                && first.style.font_family.is_some() =>
        {
            Some(TextPair::Merge(prefix))
        }
        [TextRun::Literal(text)]
            if text == &rich.text
                && !text.contains("<<")
                && !merges(text)
                && simple(&first.style, 2)
                && first.style.font_id.is_none()
                && first.style.font_family.is_none() =>
        {
            Some(TextPair::Literal {
                text,
                split: first.range.end,
            })
        }
        _ => None,
    }
}

/// `object`'s text style with the conditional formats `conditions` laid
/// over it as Browse lays them: over the theme and local style, and then
/// over the first stored character style, whose font, size, color and faces
/// a condition replaces. Later runs can supply colors or paragraph weights.
fn text_style(
    layout: &Layout,
    object: &LayoutObject,
    conditions: &[usize],
) -> Result<ResolvedStyle, ReportError> {
    let mut style = crate::document::text_style(layout, object, conditions, 1);
    if let Some(rich) = &object.rich_text {
        if let Some(first) = rich.character_runs.first() {
            // Text objects are checked after substitution (paragraph_faces,
            // or text_pair for a supported pair of runs).
            // A button may change color only. A field needs one style.
            if object.kind() != ObjectKind::Text
                && rich.character_runs.iter().any(|r| {
                    r.style != first.style
                        && !(object.kind() == ObjectKind::Button
                            && same_but_color(&r.style, &first.style))
                })
            {
                return Err(ReportError::unsupported(
                    "Mixed character styles are unsupported",
                ));
            }
            let ch = &first.style;
            // The run's own font, as Browse sets it (`rich_text::text_format`):
            // its face, italic included, is chosen by it.
            style.font_family = ch.font_family.clone().or(style.font_family);
            style.font_size = ch.font_size.or(style.font_size);
            style.color = ch.color.or(style.color);
            if let Some(faces) = ch.faces {
                // Bold 256, italic 512, underline 1024 and strikethrough 1
                // ([`decorations`]); word and double underline, case,
                // super- and subscript and the rest are refused. Only the
                // faces the run's mask sets count (a style built without a
                // mask sets them all).
                if faces
                    & ch.face_mask.unwrap_or(u16::MAX)
                    & !(256 | 512 | UNDERLINE | STRIKETHROUGH)
                    != 0
                {
                    return Err(ReportError::unsupported(
                        "Only regular, bold, italic, underlined and struck-through report text \
                         is supported",
                    ));
                }
                style.font_weight = run_weight(ch).or(style.font_weight);
                // Italic as font-style italic (2), upright as normal (1).
                if ch.face_mask.unwrap_or(u16::MAX) & 512 != 0 {
                    style.font_style = Some(if faces & 512 != 0 { 2 } else { 1 });
                }
            }
        }
        if let Some(first) = rich.paragraph_runs.first() {
            if rich.paragraph_runs.iter().any(|r| r.style != first.style) {
                return Err(ReportError::unsupported(
                    "Mixed paragraph styles are unsupported",
                ));
            }
            style.text_align = first.style.text_align.or(style.text_align);
            if let Some(height) = first.style.line_height {
                if style.line_height.is_none() {
                    let (value, unit) = match first.style.line_height_unit.unwrap_or(0) {
                        0 => (f64::from(height), 9),
                        1 => (f64::from(height), 6),
                        2 => (f64::from(height) * 72.0 / 2.54, 6),
                        3 => (f64::from(height) * 72.0, 6),
                        _ => {
                            return Err(ReportError::unsupported(
                                "Unsupported rich paragraph leading units",
                            ))
                        }
                    };
                    style.line_height = Some(om_layout::Length {
                        value,
                        unit,
                        ..Default::default()
                    });
                }
            }
        }
    }
    if !conditions.is_empty() && object.rich_text.is_some() {
        let condition = crate::document::conditional_text_style(layout, object, conditions, 1);
        style.font_family = condition.font_family.or(style.font_family);
        style.font_size = condition.font_size.or(style.font_size);
        style.color = condition.color.or(style.color);
        style.font_weight = condition.font_weight.or(style.font_weight);
        style.font_stretch = condition.font_stretch.or(style.font_stretch);
        style.font_style = condition.font_style.or(style.font_style);
    }
    Ok(style)
}

/// Whether character styles `a` and `b` differ in nothing but their color:
/// the same font, size and faces as decoded, and for stored styles
/// (layout-model.md 8.1) every byte but the color's:
/// the mask without its color bit, the font, face and size slots (masked
/// or not, so an explicit size 0 is not an unset size), and the extension
/// byte. A style built in code (no stored bytes) compares as decoded. A
/// stored style of another length, or one stored beside one built in code,
/// differs.
fn same_but_color(a: &om_layout::CharacterStyle, b: &om_layout::CharacterStyle) -> bool {
    // What Browse and the report draw with, besides the color.
    let decoded = |s: &om_layout::CharacterStyle| {
        let size = s.font_size.map(f64::to_bits);
        (s.font_id, s.font_family.clone(), size, s.faces, s.face_mask)
    };
    if decoded(a) != decoded(b) {
        return false;
    }
    fn without_color(raw: &[u8]) -> Option<(u16, &[u8], &[u8])> {
        match raw {
            [m0, m1, slots @ .., _, _, _, _] if slots.len() == 6 => {
                Some((u16::from_be_bytes([*m0, *m1]) & !0x4, slots, &[]))
            }
            [m0, m1, rest @ ..] if rest.len() == 11 => Some((
                u16::from_be_bytes([*m0, *m1]) & !0x4,
                &rest[..6],
                &rest[10..],
            )),
            _ => None,
        }
    }
    match (a.raw.is_empty(), b.raw.is_empty()) {
        (true, true) => true,
        (false, false) => {
            without_color(&a.raw).is_some() && without_color(&a.raw) == without_color(&b.raw)
        }
        _ => false,
    }
}

/// A change of weight may also select a different file-local font ID
/// for the same resolved family. Keep every other stored attribute,
/// including the size mask, unused slots and extension, identical (8.1).
fn same_but_weight(a: &om_layout::CharacterStyle, b: &om_layout::CharacterStyle) -> bool {
    fn other_faces(s: &om_layout::CharacterStyle) -> (u16, u16) {
        let mask = s.faces.map_or(0, |_| s.face_mask.unwrap_or(u16::MAX)) & !256;
        (mask, s.faces.unwrap_or(0) & mask)
    }
    if a.font_family != b.font_family
        || (a.font_id != b.font_id && a.font_family.as_deref().is_none_or(str::is_empty))
        || a.font_size != b.font_size
        || a.color != b.color
        || other_faces(a) != other_faces(b)
    {
        return false;
    }
    if a.raw.is_empty() && b.raw.is_empty() {
        return true;
    }
    let (x, y) = (&a.raw, &b.raw);
    matches!(x.len(), 12 | 13)
        && x.len() == y.len()
        && x[0] == y[0]
        && x[1] & !0x10 == y[1] & !0x10
        && (x[2..4] == y[2..4] || a.font_id != b.font_id)
        && x[4] & !1 == y[4] & !1
        && x[5..] == y[5..]
}

/// A weight change is supported between paragraphs. Field values can
/// contain their own breaks or be empty. Check all the literal spans
/// against the stored text before mapping the runs as Browse does (8.2).
fn paragraph_faces(
    layout: &Layout,
    object: &LayoutObject,
    text: &ReportText,
    style: &ResolvedStyle,
    conditions: &[usize],
) -> Result<Option<Vec<ReportFace>>, ReportError> {
    let Some(rich) = &object.rich_text else {
        return Ok(None);
    };
    let Some(first) = rich.character_runs.first() else {
        return Ok(None);
    };
    if single_merge_field(object, rich)
        || rich
            .character_runs
            .iter()
            .all(|r| r.style == first.style || same_but_color(&r.style, &first.style))
    {
        return Ok(None);
    }
    let mixed = || ReportError::unsupported("Mixed character styles are unsupported");
    if object.kind() != ObjectKind::Text
        || !covers_text(rich)
        || matches!(style.text_transform, Some(3 | 4))
    {
        return Err(mixed());
    }
    // A family name alone cannot distinguish its typefaces (8). Allow
    // one font ID per authored weight before applying any conditions.
    let base = crate::document::text_style(layout, object, &[], 1).font_weight;
    let mut fonts = [None; 2];
    for run in &rich.character_runs {
        let weight = run_weight(&run.style).or(base);
        let id = fonts[usize::from(bold(weight))].get_or_insert(run.style.font_id);
        if *id != run.style.font_id || !same_but_weight(&run.style, &first.style) {
            return Err(mixed());
        }
    }
    let shown = text.value.as_str();
    let mapped;
    let runs = if let Some(source) = object.merge_source.as_deref() {
        if source != rich.text {
            return Err(mixed());
        }
        let mut fields = text.fields.iter();
        let mut replacements = Vec::new();
        let (mut from, mut to) = (0, 0);
        for range in object.stored_merge_field_ranges() {
            let display = fields.next().ok_or_else(mixed)?;
            if shown.get(to..display.start) != Some(&source[from..range.start])
                || shown.get(display.clone()).is_none()
            {
                return Err(mixed());
            }
            (from, to) = (range.end, display.end);
            replacements.push(om_data::host::layout::TextSubstitution {
                source: range,
                display: display.clone(),
            });
        }
        if fields.next().is_some() || shown[to..] != source[from..] {
            return Err(mixed());
        }
        mapped = crate::document::substitute(rich, shown, &replacements);
        &mapped.character_runs
    } else if shown == rich.text && text.fields.is_empty() {
        &rich.character_runs
    } else {
        return Err(mixed());
    };
    let condition =
        crate::document::conditional_text_style(layout, object, conditions, 1).font_weight;
    let mut current = style.clone();
    let mut faces = Vec::new();
    let mut previous = None;
    let mut at_start = true;
    let mut paragraph_font = None;
    // Lines take the object's stretch, so a condensed bold stroke
    // cannot vary by paragraph.
    let (_, stretch) = ReportFace::of(style, shown)?;
    for run in runs {
        current.font_weight = condition.or_else(|| run_weight(&run.style)).or(base);
        let (face, run_stretch) = ReportFace::of(&current, shown)?;
        if run_stretch != stretch {
            return Err(mixed());
        }
        for ch in shown[run.range.clone()].chars() {
            if ch == '\n' && previous == Some('\r') {
                previous = Some(ch);
                continue;
            }
            if at_start {
                faces.push(face);
                paragraph_font = run.style.font_id;
            } else if !matches!(ch, '\r' | '\n')
                && (faces.last() != Some(&face) || paragraph_font != run.style.font_id)
            {
                return Err(mixed());
            }
            at_start = matches!(ch, '\r' | '\n');
            previous = Some(ch);
        }
    }
    if at_start {
        faces.push(ReportFace::of(style, shown)?.0);
    }
    Ok(Some(faces))
}

fn run_weight(ch: &om_layout::CharacterStyle) -> Option<i32> {
    let faces = ch.faces?;
    (ch.face_mask.unwrap_or(u16::MAX) & 256 != 0).then_some(if faces & 256 != 0 {
        700
    } else {
        400
    })
}

/// The color of each character [`prepare_text_in`] lays out of `value` (CR
/// and LF, which break paragraphs, have none), when `object`'s character
/// runs give its text more than one, as Browse colors them (a run's color,
/// else the object's text color, else black; `rich_text::text_format`).
/// `None` for one color, no text, a single merge field, or a conditional
/// format that sets the color of every run.
///
/// Refused with 3 rather than coloring the wrong characters:
/// - runs that are not the stored text's complete partition, in order, on
///   character boundaries, as the layout decoder gives them;
/// - a field's layout runs: its record value carries its own styles;
/// - a value that differs from the text the runs are stored for (merged
///   text other than a single merge field, symbols, a label calculation)
///   or a case transform.
fn run_colors(
    layout: &Layout,
    object: &LayoutObject,
    value: &str,
    style: &ResolvedStyle,
    conditions: &[usize],
) -> Result<Option<Vec<Color>>, ReportError> {
    let Some(rich) = &object.rich_text else {
        return Ok(None);
    };
    let runs = &rich.character_runs;
    let Some(first) = runs.first() else {
        return Ok(None);
    };
    if value.is_empty()
        || runs.iter().all(|r| r.style.color == first.style.color)
        || single_merge_field(object, rich)
    {
        return Ok(None);
    }
    let text = rich.text.as_str();
    if !covers_text(rich) {
        return Err(ReportError::unsupported(format!(
            "Report object {}'s character runs do not cover its text in order",
            object.id
        )));
    }
    if !matches!(object.kind(), ObjectKind::Text | ObjectKind::Button) {
        return Err(ReportError::unsupported(
            "Mixed character styles are unsupported",
        ));
    }
    if !conditions.is_empty()
        && (crate::document::conditional_text_style(layout, object, conditions, 1).color).is_some()
    {
        return Ok(None);
    }
    if value != text || matches!(style.text_transform, Some(3 | 4)) {
        return Err(ReportError::unsupported(format!(
            "Report object {}'s text is in several colors and is merged, calculated or \
             transformed; only its text as written can print in them",
            object.id
        )));
    }
    let black = Color {
        alpha: 1.0,
        ..Default::default()
    };
    let base = (crate::document::text_style(layout, object, conditions, 1).color).unwrap_or(black);
    let mut colors = Vec::with_capacity(value.len());
    for run in runs {
        let color = run.style.color.unwrap_or(base);
        let chars = text[run.range.clone()].chars();
        colors.extend(chars.filter(|ch| !matches!(ch, '\r' | '\n')).map(|_| color));
    }
    Ok(Some(colors))
}

/// The underline face bit of a character style (layout-model.md 8.1).
const UNDERLINE: u16 = 1024;
/// The strikethrough face bit.
const STRIKETHROUGH: u16 = 1;

/// Whether `object`'s text is underlined and struck through: its character
/// runs' decoration bits, shared across colors and weights, as
/// Browse draws them (`rich_text::text_format`). Supported two-size pairs
/// have no face overrides on either run.
fn decorations(object: &LayoutObject) -> (bool, bool) {
    let faces = (object.rich_text.as_ref())
        .and_then(|rich| rich.character_runs.first())
        .and_then(|run| Some(run.style.faces? & run.style.face_mask.unwrap_or(u16::MAX)))
        .unwrap_or(0);
    (faces & UNDERLINE != 0, faces & STRIKETHROUGH != 0)
}

/// `lines` underlined and struck through as `object`'s runs say
/// ([`decorations`]).
fn decorate(object: &LayoutObject, lines: &mut [TextLine]) {
    let (underline, strike) = decorations(object);
    for line in lines {
        (line.underline, line.strike) = (underline, strike);
    }
}

/// Right-align both runs separately, then shift the first by the
/// advance of the second. The greater rounded ascent fits both native
/// examples (layout-model.md 6.5, 8.2). For merges use the caption's
/// ascent because substituting Liberation Sans for 12 pt Helvetica
/// would otherwise lower the measured baseline by 1 pt.
fn prepare_text_pair(
    layout: &Layout,
    object: &LayoutObject,
    pair: TextPair<'_>,
    value: &str,
    r: &Rect,
    style: &ResolvedStyle,
) -> Result<(Vec<TextLine>, f64, bool), ReportError> {
    let literal = matches!(pair, TextPair::Literal { .. });
    let unsupported = |reason: &str| {
        let what = if literal {
            "two text sizes"
        } else {
            "its merge caption"
        };
        ReportError::unsupported(format!(
            "Report object {} cannot print {what} because {reason}",
            object.id
        ))
    };
    let (prefix, suffix) = match pair {
        TextPair::Merge(prefix) => (
            prefix,
            value
                .strip_prefix(prefix)
                .ok_or_else(|| unsupported("the literal prefix changed"))?,
        ),
        TextPair::Literal { text, split } if text == value => text.split_at(split),
        TextPair::Literal { .. } => return Err(unsupported("the literal text changed")),
    };
    if style.text_align != Some(3) || !matches!(style.vertical_align, None | Some(0)) {
        return Err(unsupported("it needs top and right alignment"));
    }
    if !matches!(style.text_transform, None | Some(0 | 1)) {
        return Err(unsupported("case conversion is unsupported"));
    }
    let not_one_line = || unsupported("both runs must fit on one line");
    if value.contains(['\r', '\n']) {
        return Err(not_one_line());
    }
    let (mut lines, height) = prepare_text(prefix, r, style)?;
    if suffix.is_empty() || lines.is_empty() {
        if lines.len() > 1 {
            return Err(not_one_line());
        }
        return Ok((lines, height, false));
    }
    let base = crate::document::text_style(layout, object, &[], 1);
    let replacement = ResolvedStyle {
        font_family: if literal {
            base.font_family
        } else {
            base.font_family.or_else(|| Some("Helvetica".into()))
        },
        font_size: base.font_size,
        ..style.clone()
    };
    let (mut values, value_height) = prepare_text(suffix, r, &replacement)?;
    let ([caption], [amount]) = (lines.as_mut_slice(), values.as_mut_slice()) else {
        return Err(not_one_line());
    };
    caption.x -= amount.text_box.right - amount.x;
    if caption.x < caption.text_box.left - 0.001 {
        return Err(not_one_line());
    }
    amount.continues = true;
    let baseline = if literal {
        caption.baseline.max(amount.baseline)
    } else {
        caption.baseline
    };
    for (run, check_ink) in [(caption, literal), (amount, true)] {
        // A glyph that fit at its own size can cross the text box
        // when the other run determines the baseline.
        if check_ink {
            let face = run.face.face();
            let unit = run.size / f64::from(face.units_per_em());
            for (glyph, _, _) in &run.glyphs {
                if let Some(ink) = face.glyph_bounding_box(ttf_parser::GlyphId(*glyph)) {
                    if baseline - f64::from(ink.y_max) * unit < run.text_box.top - 0.01
                        || baseline - f64::from(ink.y_min) * unit > run.text_box.bottom + 0.01
                    {
                        return Err(unsupported("the shared baseline would clip a glyph"));
                    }
                }
            }
        }
        run.baseline = baseline;
        run.clip = Some(run.text_box.clone());
    }
    lines.append(&mut values);
    Ok((lines, height.max(value_height), false))
}

/// [`prepare_text_in`] for `object`'s displayed text in `r`, upright (a
/// turned object's from [`label_and_icon`]), in the colors of its character
/// runs ([`run_colors`]) and each paragraph's weight.
fn prepare_object_text(
    layout: &Layout,
    object: &LayoutObject,
    text: &ReportText,
    r: &Rect,
    style: &ResolvedStyle,
    overflow: Overflow,
    conditions: &[usize],
) -> Result<(Vec<TextLine>, f64, bool), ReportError> {
    let value = &text.value;
    if let Some(pair) = text_pair(object) {
        return prepare_text_pair(layout, object, pair, value, r, style);
    }
    let faces = paragraph_faces(layout, object, text, style, conditions)?;
    let colors = run_colors(layout, object, value, style, conditions)?;
    let (mut lines, needed, overflowed) = prepare_styled_text_in(
        value,
        r,
        style,
        overflow,
        colors.as_deref(),
        faces.as_deref(),
    )?;
    decorate(object, &mut lines);
    Ok((lines, needed, overflowed))
}

/// The style text is laid out in: [`text_style`], with the text
/// component's margins (properties 105-108, top, right, bottom, left;
/// layout-model.md 6.5) added to its padding. The starter lists' edit boxes
/// place their text with these: 0.875em above, 0.625em below and 0.25em at
/// the sides. A container's picture and file keep the plain padding.
fn text_box_style(
    layout: &Layout,
    object: &LayoutObject,
    conditions: &[usize],
) -> Result<ResolvedStyle, ReportError> {
    let mut style = text_style(layout, object, conditions)?;
    let size = style.font_size.unwrap_or(12.0);
    // An automatic keyword, a percent or a line count is no concrete inset.
    let Some(margins) = crate::document::text_margins(layout, object, size) else {
        return Err(ReportError::unsupported(format!(
            "Report object {} has a text margin in a relative unit or an automatic value",
            object.id
        )));
    };
    for (padding, margin) in style.padding.iter_mut().zip(margins) {
        *padding = Some(padding.unwrap_or(0.0) + margin);
    }
    // A field's text box is also inset by its border widths. FileMaker Pro
    // 26 clips a starter edit box's, drop-down list's or calendar's text to
    // its frame less 1 point all round and then its margins, though only its
    // bottom border has a style; a pop-up menu's only on the sides it draws
    // a border on (layout-model.md 6.5).
    if object.kind() == ObjectKind::Field {
        let field = object.field_obj.as_ref();
        let pop_up = field.is_some_and(|field| field.display_type == 2);
        for (i, width) in style.border_width.into_iter().enumerate() {
            let width = width.unwrap_or(0.0);
            let drawn = !matches!(style.border_style[i], Some(0 | 1));
            if width.is_finite() && width > 0.0 && (drawn || !pop_up) {
                style.padding[i] = Some(style.padding[i].unwrap_or(0.0) + width.min(1000.0));
            }
        }
        // A field that shows its arrow or calendar icon keeps the icon
        // component's width clear at the right, though a report prints no
        // icon: 30 points on the starters.
        if field.is_some_and(|field| field.has_icon()) {
            if let Some(length) = layout
                .object_property(object, 4, 1, 109)
                .and_then(|p| p.length.as_ref())
            {
                let width = match (length.unit, length.auto_value) {
                    (7, 0 | 1) => Some(length.value * size),
                    _ => length.points(),
                };
                let Some(width) = width.filter(|w| w.is_finite() && *w >= 0.0) else {
                    return Err(ReportError::unsupported(format!(
                        "Report field {} has an icon width in a relative unit or an automatic value",
                        object.id
                    )));
                };
                style.padding[1] = Some(style.padding[1].unwrap_or(0.0) + width.min(1000.0));
            }
        }
    }
    for (pad, inset) in style.padding.iter_mut().zip(label_inset(layout, object)) {
        if inset > 0.0 {
            *pad = Some(pad.unwrap_or(0.0) + inset);
        }
    }
    Ok(style)
}

/// The inset a text object's or button's text has inside its frame, with no
/// border or margin stored for it (top, right, bottom, left). FileMaker Pro
/// 26 clips a starter label's text to its frame less 1 point on every side,
/// and a button's label to its frame less 2 points above and 1 at the left
/// (layout-model.md 6.5). Most of the starters' label-only buttons store
/// just that padding on their inner border (component 2), which Browse
/// reserves. So a button side whose inner border stores padding takes that
/// instead ([`label_and_icon`]), and none of this inset: inferred.
fn label_inset(layout: &Layout, object: &LayoutObject) -> [f64; 4] {
    match object.kind() {
        ObjectKind::Text => [1.0; 4],
        ObjectKind::Button => {
            let stored = inner_padding(layout, object);
            let inset = [2.0, 0.0, 0.0, 1.0];
            std::array::from_fn(|i| if stored[i].is_some() { 0.0 } else { inset[i] })
        }
        _ => [0.0; 4],
    }
}

/// The distance between baselines, also used to space checkbox labels.
fn line_pitch(style: &ResolvedStyle, size: f64, natural: f64) -> Result<f64, ReportError> {
    let pitch = match &style.line_height {
        None => natural.max(size * 1.2),
        Some(l) if l.unit == 9 => natural * l.value,
        Some(l) if matches!(l.unit, 0 | 6 | 8) => l.value,
        _ => {
            return Err(ReportError::unsupported(
                "Unsupported report line height units",
            ))
        }
    };
    if !pitch.is_finite() || pitch < natural {
        return Err(ReportError::unsupported(
            "Report leading would overlap lines",
        ));
    }
    Ok(pitch)
}

/// Wrapped lines of `value` in `r`, and the height of `r` its lines need
/// (padding included; zero for no text): a shrinking field's printed height.
/// Text that does not fit `r` refuses the report.
fn prepare_text(
    value: &str,
    r: &Rect,
    style: &ResolvedStyle,
) -> Result<(Vec<TextLine>, f64), ReportError> {
    prepare_text_in(value, r, style, Overflow::Refuse).map(|(lines, needed, _)| (lines, needed))
}

/// What [`prepare_text_in`] does with text taller than its box.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Overflow {
    Refuse,
    /// Lay the text out from the top of the box and keep the lines that
    /// start inside it, for the caller to clip to the box: a field prints
    /// only what fits within its bounds, as FileMaker prints it. A glyph
    /// wider than the box takes a line of its own and is cut too.
    Clip,
}

/// What `object`'s text does when it does not fit. A field prints only what
/// fits within its bounds, as FileMaker prints it (Claris: sliding exists to
/// print more). A text object or button label is cut at its text box too:
/// Pro clips every label's text to it (layout-model.md 6.5). A field
/// beside its sliding caption can shrink but cannot grow (5.8).
fn overflow_of(object: &LayoutObject, sliding_without_caption: bool) -> Overflow {
    match object.kind() {
        ObjectKind::Field if !sliding_without_caption => Overflow::Clip,
        ObjectKind::Text | ObjectKind::Button => Overflow::Clip,
        _ => Overflow::Refuse,
    }
}

/// [`prepare_text`], and whether the text overflowed `r` (only with
/// [`Overflow::Clip`]).
fn prepare_text_in(
    value: &str,
    r: &Rect,
    style: &ResolvedStyle,
    overflow: Overflow,
) -> Result<(Vec<TextLine>, f64, bool), ReportError> {
    prepare_styled_text_in(value, r, style, overflow, None, None)
}

/// Lay out each paragraph in its face and each glyph in its color.
/// The two weights of a family share the same vertical metrics.
fn prepare_styled_text_in(
    value: &str,
    r: &Rect,
    style: &ResolvedStyle,
    overflow: Overflow,
    colors: Option<&[Color]>,
    faces: Option<&[ReportFace]>,
) -> Result<(Vec<TextLine>, f64, bool), ReportError> {
    if value.is_empty() {
        return Ok((Vec::new(), 0.0, false));
    }
    let size = style.font_size.unwrap_or(12.0);
    if !size.is_finite() || !(1.0..=512.0).contains(&size) {
        return Err(ReportError::unsupported("Invalid report font size"));
    }
    let transformed = match style.text_transform {
        None | Some(0 | 1) => value.to_owned(),
        Some(3) => value.to_uppercase(),
        Some(4) => value.to_lowercase(),
        _ => {
            return Err(ReportError::unsupported(
                "Unsupported report text transform",
            ))
        }
    };
    let (report_face, stretch) = ReportFace::of(style, &transformed)?;
    let face = report_face.face();
    let unit = size / f64::from(face.units_per_em());
    let horizontal_unit = unit * stretch.scale();
    let radius = stretch.stroke() / 2.0;
    let ascent = f64::from(face.ascender()) * unit;
    let descent = -f64::from(face.descender()) * unit;
    // Pro 26 sets a first baseline a whole number of points below the top
    // of its text box: the ascent, rounded (12 for 13-point Arial, 14 for
    // 16-point; layout-model.md 6.5).
    let first_baseline = ascent.round();
    let pitch = line_pitch(style, size, ascent + descent)?;
    let pad = style.padding.map(|p| p.unwrap_or(0.0));
    if pad.iter().any(|p| !p.is_finite() || *p < 0.0) {
        return Err(ReportError::unsupported("Invalid text padding"));
    }
    let width = r.width() - pad[1] - pad[3];
    let available = r.height() - pad[0] - pad[2];
    // Normalize FileMaker paragraphs. Prefer whitespace breaks, falling back
    // to character breaks for long tokens. Preserve all characters.
    let normalized = transformed.replace("\r\n", "\n").replace('\r', "\n");
    let alternate = faces
        .and_then(|v| v.iter().find(|&&f| f != report_face))
        .map(|&id| (id, id.face()));
    if alternate.as_ref().is_some_and(|(_, other)| {
        other.units_per_em() != face.units_per_em()
            || other.ascender() != face.ascender()
            || other.descender() != face.descender()
    }) {
        return Err(ReportError::unsupported(
            "Mixed report fonts have different line heights",
        ));
    }
    // Only weight can vary, so there are at most two faces.
    let font = |id| match &alternate {
        _ if id == report_face => Ok(&face),
        Some((other, font)) if id == *other => Ok(font),
        _ => Err(ReportError::unsupported(
            "Mixed report fonts are unsupported",
        )),
    };
    type MeasuredLine = (Vec<(u16, f64, char)>, f64, ReportFace);
    let mut lines: Vec<MeasuredLine> = Vec::new();
    for (index, paragraph) in normalized.split('\n').enumerate() {
        let report_face = match faces {
            None => report_face,
            Some(faces) => *faces.get(index).ok_or_else(|| {
                ReportError::unsupported("Report weights do not match its paragraphs")
            })?,
        };
        let face = font(report_face)?;
        let mut glyphs = Vec::new();
        for ch in paragraph.chars() {
            // These ranges need shaping/bidi or combining mark positioning.
            if ch.is_control()
                || matches!(ch as u32, 0x300..=0x36f | 0x590..=0x1cff | 0x200b..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 | 0xfb1d..=0xfdff | 0xfe70..=0xfeff)
            {
                return Err(ReportError::unsupported(format!(
                    "Report text requires unsupported shaping or control character U+{:04X}",
                    ch as u32
                )));
            }
            let glyph = face.glyph_index(ch).ok_or_else(|| {
                ReportError::unsupported(format!(
                    "The report font has no glyph for U+{:04X}",
                    ch as u32
                ))
            })?;
            let advance = f64::from(face.glyph_hor_advance(glyph).unwrap_or(0)) * horizontal_unit;
            if advance > width && (overflow == Overflow::Refuse || width <= 0.0) {
                return Err(ReportError::unsupported(
                    "A report glyph is wider than its text box",
                ));
            }
            glyphs.push((glyph.0, advance, ch));
        }
        if glyphs.is_empty() {
            lines.push((Vec::new(), 0.0, report_face));
        }
        let mut start = 0;
        while start < glyphs.len() {
            let (mut end, mut used, mut word_end) = (start, 0.0, None);
            while end < glyphs.len() && used + glyphs[end].1 <= width + 0.001 {
                used += glyphs[end].1;
                end += 1;
                if glyphs[end - 1].2.is_whitespace() {
                    word_end = Some(end);
                }
            }
            if end < glyphs.len() {
                end = word_end.unwrap_or(end);
            }
            // A glyph wider than the box (only when clipping) is a line.
            if end == start {
                end = start + 1;
            }
            let line = &glyphs[start..end];
            lines.push((line.to_vec(), line.iter().map(|g| g.1).sum(), report_face));
            start = end;
        }
    }
    let required = ascent + descent + (lines.len() - 1) as f64 * pitch;
    let overflowed = required > available + 0.01;
    if overflowed && overflow == Overflow::Refuse {
        return Err(ReportError::unsupported(
            "Report text overflows its object; enlarge the box or reduce the font size",
        ));
    }
    let dy = match style.vertical_align {
        // Overflowing text starts at the top of its box.
        _ if overflowed => 0.0,
        None | Some(0) => 0.0,
        Some(1) => (available - required) / 2.0,
        Some(2) => available - required,
        _ => {
            return Err(ReportError::unsupported(
                "Unsupported vertical text alignment",
            ))
        }
    };
    let needed = pad[0] + required + pad[2];
    // Clipped text is also cut where its rounded baseline carries the last
    // line's descent past the box, or a glyph wider than the box past its
    // sides, though the exact metrics fit.
    let cut = overflowed
        || overflow == Overflow::Clip
            && (dy + first_baseline + descent + (lines.len() - 1) as f64 * pitch
                > available + 0.01
                || lines.iter().any(|(_, used, _)| *used > width + 0.001));
    let color = style.color.unwrap_or(Color {
        alpha: 1.0,
        ..Default::default()
    });
    if colors.is_none() && paint(color)?.is_none() {
        return Ok((Vec::new(), needed, overflowed));
    }
    let left = r.left + pad[3];
    let right = (r.right - pad[1]).max(left);
    let text_top = r.top + pad[0];
    let text_bottom = (r.bottom - pad[2]).max(text_top);
    let text_box = Rect {
        left,
        top: text_top,
        right,
        bottom: text_bottom,
        ..Default::default()
    };
    let mut output = Vec::new();
    // The colors of the characters laid out so far, line by line.
    let mut colored = 0;
    for (i, (glyphs, used, report_face)) in lines.into_iter().enumerate() {
        let face = font(report_face)?;
        // A line that starts below the box shows nothing of itself.
        let top = text_top + i as f64 * pitch;
        if overflowed && top >= r.bottom {
            break;
        }
        let dx = match style.text_align {
            None | Some(0 | 1) => 0.0,
            Some(2) => (width - used) / 2.0,
            Some(3) => width - used,
            _ => {
                return Err(ReportError::unsupported(
                    "Justified report text is unsupported",
                ))
            }
        };
        // A glyph whose outline reaches past the text box's sides (an
        // italic overhang, say), though its advance fits, is cut there, as
        // Pro clips text to its box.
        let mut pen = left + dx;
        let mut spills = false;
        for (glyph, advance, _) in &glyphs {
            if let Some(ink) = face.glyph_bounding_box(ttf_parser::GlyphId(*glyph)) {
                spills |= pen + f64::from(ink.x_min) * horizontal_unit - radius < left - 0.01
                    || pen + f64::from(ink.x_max) * horizontal_unit + radius > right + 0.01;
            }
            pen += advance;
        }
        let line = TextLine {
            glyphs,
            x: left + dx,
            baseline: text_top + dy + first_baseline + i as f64 * pitch,
            size,
            face: report_face,
            stretch,
            color,
            // Cut at the text box: the field's frame less the padding and
            // text margins above and below. FileMaker Pro 26 keeps a wrapped
            // second line in its PDF's text but shows none of it (#536).
            // Ink that spills past the box's sides is cut at its sides
            // (a label's frame less its 1-point inset, layout-model.md 6.5),
            // and only there: a line that fits keeps the frame's height, so
            // an accent above the box is not cut for a bearing at its side.
            spans: Vec::new(),
            underline: false,
            strike: false,
            continues: false,
            text_box: text_box.clone(),
            clip: (cut || spills).then(|| Rect {
                top: if cut { text_top } else { r.top },
                bottom: if cut { text_bottom } else { r.bottom },
                left: if spills { left } else { r.left },
                right: if spills { right } else { r.right },
                ..r.clone()
            }),
        };
        let mut line = line;
        if let Some(colors) = colors {
            let count = line.glyphs.len();
            let line_colors = colors.get(colored..colored + count).ok_or_else(|| {
                ReportError::unsupported("Report text colors do not match its characters")
            })?;
            colored += count;
            for (k, color) in line_colors.iter().enumerate() {
                paint(*color)?;
                if line.spans.last().is_none_or(|(_, last)| last != color) {
                    line.spans.push((k, *color));
                }
            }
        }
        output.push(line);
    }
    Ok((output, needed, overflowed))
}

/// Embeds `face`, whose glyphs `map` names, as six objects from `base`.
pub(crate) fn embed(pdf: &mut Pdf, face_id: ReportFace, base: i32, map: &BTreeMap<u16, char>) {
    let id = |offset| Ref::new(base + offset);
    let name = Name(face_id.names().1);
    let info = SystemInfo {
        registry: Str(b"Adobe"),
        ordering: Str(b"Identity"),
        supplement: 0,
    };
    pdf.type0_font(id(0))
        .base_font(name)
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(id(1))
        .to_unicode(id(4));
    let face = face_id.face();
    let scale = 1000.0 / f32::from(face.units_per_em());
    let mut cid = pdf.cid_font(id(1));
    cid.subtype(CidFontType::Type2)
        .base_font(name)
        .system_info(info)
        .font_descriptor(id(2))
        .cid_to_gid_map_predefined(Name(b"Identity"));
    cid.widths().consecutive(
        0,
        (0..face.number_of_glyphs()).map(|g| {
            f32::from(face.glyph_hor_advance(ttf_parser::GlyphId(g)).unwrap_or(0)) * scale
        }),
    );
    cid.finish();
    let bbox = face.global_bounding_box();
    let mut flags = FontFlags::NON_SYMBOLIC;
    if face.is_italic() {
        flags |= FontFlags::ITALIC;
    }
    pdf.font_descriptor(id(2))
        .name(name)
        .flags(flags)
        .bbox(pdf_writer::Rect::new(
            f32::from(bbox.x_min) * scale,
            f32::from(bbox.y_min) * scale,
            f32::from(bbox.x_max) * scale,
            f32::from(bbox.y_max) * scale,
        ))
        .italic_angle(face.italic_angle())
        .ascent(f32::from(face.ascender()) * scale)
        .descent(f32::from(face.descender()) * scale)
        .cap_height(f32::from(face.capital_height().unwrap_or(face.ascender())) * scale)
        .stem_v(80.0)
        .font_file2(id(3));
    pdf.stream(id(3), face_id.bytes())
        .pair(Name(b"Length1"), face_id.bytes().len() as i32);
    let mut cmap = UnicodeCmap::new(Name(b"Unicode"), info);
    for (&glyph, &ch) in map {
        cmap.pair(glyph, ch);
    }
    pdf.stream(id(4), &cmap.finish());
}

/// Measured with the advances of the bundled face the PDF embeds.
#[derive(Clone, Debug)]
pub(crate) struct TextLine {
    pub glyphs: Vec<(u16, f64, char)>,
    pub x: f64,
    pub baseline: f64,
    pub size: f64,
    pub face: ReportFace,
    pub stretch: Stretch,
    pub color: Color,
    /// Where the line's color changes, by glyph, when its characters are in
    /// more than one ([`run_colors`]): from each glyph on, that color.
    /// Empty for a line in `color`.
    pub spans: Vec<(usize, Color)>,
    /// Whether the line is underlined, and struck through ([`decorations`],
    /// drawn as [`Self::decorations`] places them).
    pub underline: bool,
    pub strike: bool,
    /// Whether the line is a second run on the line before it, on its
    /// baseline in its own size: a merge caption's value, or a literal's
    /// second size ([`prepare_text_pair`]). Preview reads the two as one.
    pub continues: bool,
    /// The bounds for decoration strokes, including when the glyphs fit
    /// and have no clip.
    text_box: Rect,
    /// The box overflowing text is cut at ([`Overflow::Clip`]): its field's
    /// text box, between the padding and margins above and below, across
    /// the field's width; `None` when the text fits.
    pub clip: Option<Rect>,
}
impl TextLine {
    /// The underline and strikethrough rectangles the line fills, each in
    /// its part's color, with the bundled face's own metrics (`post`
    /// underline and OS/2 strikeout position and thickness, the position the
    /// stroke's top above the baseline) [I: FileMaker Pro's positions and
    /// thicknesses are unmeasured]. They run under the line's glyphs from
    /// its start to its last that is not a space, so a wrapped line's
    /// trailing space is not underlined [I]. Strokes stay within the text box.
    pub(crate) fn decorations(&self) -> Vec<(Rect, Color)> {
        let face = self.face.face();
        let unit = self.size / f64::from(face.units_per_em());
        let strokes = [
            (self.underline, face.underline_metrics()),
            (self.strike, face.strikeout_metrics()),
        ];
        let end = (self.glyphs.iter())
            .rposition(|g| !g.2.is_whitespace())
            .map_or(0, |last| last + 1);
        let mut out = Vec::new();
        for (on, metrics) in strokes {
            let Some(metrics) = metrics.filter(|_| on && end > 0) else {
                continue;
            };
            let stroke_top = self.baseline - f64::from(metrics.position) * unit;
            let top = stroke_top.max(self.text_box.top);
            let bottom =
                (stroke_top + f64::from(metrics.thickness) * unit).min(self.text_box.bottom);
            if bottom <= top {
                continue;
            }
            let mut first = 0;
            for (glyphs, color, x) in self.parts() {
                let count = glyphs.len().min(end.saturating_sub(first));
                first += glyphs.len();
                let width: f64 = glyphs[..count].iter().map(|g| g.1).sum();
                let left = x.max(self.text_box.left);
                let right = (x + width).min(self.text_box.right);
                if right > left {
                    let rect = Rect {
                        left,
                        top,
                        right,
                        bottom,
                        ..Default::default()
                    };
                    out.push((rect, color));
                }
            }
        }
        out
    }

    /// The box the line takes: from its start across its glyphs' advances,
    /// and from its face's ascent above the baseline to its descent below,
    /// at the line's size. Preview's accessible label for the line covers it
    /// [I: what FileMaker Pro's Preview exposes is unmeasured].
    pub(crate) fn extent(&self) -> Rect {
        let face = self.face.face();
        let unit = self.size / f64::from(face.units_per_em());
        Rect {
            left: self.x,
            top: self.baseline - f64::from(face.ascender()) * unit,
            right: self.x + self.glyphs.iter().map(|g| g.1).sum::<f64>(),
            bottom: self.baseline - f64::from(face.descender()) * unit,
            ..Default::default()
        }
    }

    /// The line's parts of one color: its glyphs, their color, and where the
    /// first starts.
    pub(crate) fn parts(&self) -> impl Iterator<Item = (&[(u16, f64, char)], Color, f64)> + '_ {
        // Without spans, the whole line in `color`.
        let span = |i: usize| self.spans.get(i).copied().unwrap_or((0, self.color));
        let mut x = self.x;
        (0..self.spans.len().max(1)).map(move |i| {
            let (start, color) = span(i);
            let end = self
                .spans
                .get(i + 1)
                .map_or(self.glyphs.len(), |next| next.0);
            let glyphs = self.glyphs.get(start..end).unwrap_or(&[]);
            let at = x;
            x += glyphs.iter().map(|g| g.1).sum::<f64>();
            (glyphs, color, at)
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ReportObject {
    pub kind: ObjectKind,
    pub bounds: Rect,
    /// The visible portal row, in page coordinates. Clip the entire object
    /// after laying it out at its full size, including its frame and icons.
    pub row_clip: Option<Rect>,
    pub style: ResolvedStyle,
    pub text: Vec<TextLine>,
    pub turn: LabelTurn,
    pub checks: Vec<checkbox::Mark>,
    /// A static Graphic's decoded picture. Like Browse (egui's
    /// `Image::paint_at`), both backends stretch it over the whole `bounds`,
    /// above the object's own fill and borders. A container field's picture
    /// goes where `placed` says instead.
    pub picture: Option<Arc<Picture>>,
    /// A container field's picture: the content box it is clipped to and
    /// where its graphic format places it (data-format.md).
    pub placed: Option<[Rect; 2]>,
    /// A container field's file: where its icon goes, its name in `text`.
    pub file_icon: Option<Rect>,
    /// The radius the frame's corners share, in points (0 for square), as
    /// `corner_radius` read it; both backends fit it to `bounds`.
    pub radius: f64,
    /// A button's icon and the square it fills, drawn over the frame and
    /// under the label, stretched like a picture.
    pub icon: Option<(Arc<Picture>, Rect)>,
    /// A line's start and end points in layout points ([`line_endpoints`]);
    /// `None` for other objects.
    pub line: Option<[(f64, f64); 2]>,
    /// Its style's image fill ([`Pictures::fill_images`]).
    pub images: Vec<(Arc<Picture>, Rect)>,
}

/// A line's endpoints within `r`: it starts at the left edge with
/// `kLineStartLeft` (`0x1000`), else the right, and at the top with
/// `kLineStartTop` (`0x2000`), else the bottom, and ends at the opposite
/// corner (layout-model.md 5.3.1). Without either bit, or with both, a
/// sloped line runs from top left to bottom right; with one, from bottom
/// left to top right.
fn line_endpoints(r: &Rect, flags: u64) -> [(f64, f64); 2] {
    let (left, top) = (flags & 0x1000 != 0, flags & 0x2000 != 0);
    let x = |start| if start { r.left } else { r.right };
    let y = |start| if start { r.top } else { r.bottom };
    [(x(left), y(top)), (x(!left), y(!top))]
}

/// The widest/tallest decoded report picture, in pixels. It keeps a picture
/// within every Preview texture and bounds the samples a PDF embeds.
const MAX_PICTURE_SIDE: u32 = 8192;

/// A decoded library image, shared by Preview and PDF/Print.
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    /// Oriented RGBA samples, row 0 at the top, with straight (not
    /// premultiplied) alpha: decoded exactly as Browse decodes them.
    pub rgba: Vec<u8>,
    pub opaque: bool,
    /// Preview's upload of these samples, released with the picture.
    pub texture: OnceLock<egui::TextureHandle>,
    /// A container picture's key: pictures with the same key have the same
    /// samples, so a document embeds them once ([`image_index`]).
    container: Option<ContainerKey>,
}
impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Picture")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("opaque", &self.opaque)
            .finish_non_exhaustive()
    }
}

mod static_picture;
pub mod svg_worker;
pub(crate) mod visibility;

/// An SVG drawn at `size` pixels as Browse draws it (what the worker does
/// not draw left out): in the SVG worker, or in this process in unit
/// tests (`static_picture::svg`).
pub(crate) fn browse_svg(data: &[u8], size: [u32; 2]) -> Result<Picture, String> {
    static_picture::svg(data, Some(size), svg_worker::Unsupported::Skip)
}

/// Static layout pictures have their own bounded decoder; SVG pictures are
/// never tinted or passed through the button-icon renderer.
fn decode_picture(key: u64, image: &LibraryImage) -> Result<Picture, ReportError> {
    static_picture::decode(key, image, None)
}

/// Container data's picture for a frame of `size` points, bounded as Browse
/// bounds it (16,384 pixels a side, 256 MiB per decode), turned by its EXIF
/// orientation and kept at most at 300 pixels an inch of the size it prints
/// at, `print_scale` times `size` (Page Setup's scale), and at most
/// [`MAX_PICTURE_SIDE`]; `None` when it does not decode, which prints the
/// field empty as Browse shows it.
fn decode_container_picture(
    data: &[u8],
    format: GraphicFormat,
    size: (f64, f64),
    print_scale: f64,
    clockwise: bool,
) -> Option<(Picture, [f64; 4])> {
    use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
    let decoded = std::panic::catch_unwind(|| {
        let mut reader = ImageReader::new(std::io::Cursor::new(data))
            .with_guessed_format()
            .ok()?;
        if !matches!(
            reader.format()?,
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::Gif
                | ImageFormat::Bmp
                | ImageFormat::Tiff
                | ImageFormat::WebP
        ) {
            return None;
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(256 << 20);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().ok()?;
        let orientation = decoder.orientation().ok()?;
        let mut picture = DynamicImage::from_decoder(decoder).ok()?;
        picture.apply_orientation(orientation);
        Some(picture)
    })
    .ok()
    .flatten()?;
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return None;
    }
    // A picture pixel is a point, as in Browse.
    let frame = if clockwise { (size.1, size.0) } else { size };
    let placed = format.place((f64::from(width), f64::from(height)), frame);
    let wanted = |points: f64, pixels: u32| {
        (points * print_scale * 300.0 / 72.0)
            .ceil()
            .clamp(1.0, f64::from(pixels))
    };
    let scale = (wanted(placed[2], width) / f64::from(width))
        .min(wanted(placed[3], height) / f64::from(height))
        .min(f64::from(MAX_PICTURE_SIDE) / f64::from(width.max(height)));
    let picture = if scale < 1.0 {
        let side = |pixels: u32| ((f64::from(pixels) * scale).round() as u32).max(1);
        decoded.resize_exact(
            side(width),
            side(height),
            image::imageops::FilterType::CatmullRom,
        )
    } else {
        decoded
    };
    // Rotate only the bounded raster. The placement is in the unturned
    // frame, so its bottom edge becomes the left edge of the image.
    let rgba = picture.into_rgba8();
    let (rgba, placed) = if clockwise {
        let [x, y, w, h] = placed;
        (image::imageops::rotate90(&rgba), [size.0 - y - h, x, h, w])
    } else {
        (rgba, placed)
    };
    let (width, height) = rgba.dimensions();
    let rgba = rgba.into_raw();
    Some((
        Picture {
            width,
            height,
            opaque: rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == u8::MAX),
            rgba,
            texture: OnceLock::new(),
            container: None,
        },
        placed,
    ))
}

/// Pictures decoded for one owner (a Preview session's layout, or one report
/// document), by library key. An entry is reused only for the identical
/// encoded image, so a key reused by another file, layout or snapshot decodes
/// its own bytes instead of showing stale pixels.
#[derive(Default)]
pub(crate) struct Pictures(
    RefCell<BTreeMap<PictureKey, DecodedPicture>>,
    RefCell<ContainerCache>,
    RefCell<BTreeMap<IconKey, DecodedPicture>>,
    /// Where SVG pictures and icons are drawn apart
    /// ([`Pictures::drawn_apart`]).
    Option<Drawing>,
    /// For the screen: Preview's pictures ([`Pictures::drawn_apart`]),
    /// sampled for the layout's own size whatever Page Setup's scale
    /// ([`Pictures::sampling`]).
    bool,
);

/// What is drawn apart: a static picture or a button icon, by its cache
/// key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ApartKey {
    Picture(PictureKey),
    Icon(IconKey),
}

/// A drawing waiting for the drawing thread.
type ApartJob = Box<dyn FnOnce(&LibraryImage) -> Result<Arc<Picture>, ReportError> + Send>;

/// How many drawings wait at most, all Preview windows together: a request
/// past them drops the oldest, whose window is told so that it asks again
/// if it still shows it.
const APART_QUEUED: usize = 8;
/// How many drawn pictures one session keeps waiting to be taken; the
/// oldest goes first.
const APART_DRAWN: usize = 8;

/// One Preview session's SVG pictures and icons drawn apart, on the
/// process's one drawing thread ([`DRAWER`]): it draws one picture at a
/// time, oldest request first, runs only while some wait, and draws
/// nothing for a session that is gone or was cleared since it asked.
#[derive(Default)]
pub(crate) struct Drawing(Arc<Mutex<Owner>>);

#[derive(Default)]
struct Owner {
    /// Drawn and not taken yet, oldest first, at most [`APART_DRAWN`].
    drawn: std::collections::VecDeque<(ApartKey, DecodedPicture)>,
    /// Asked for in this generation and not drawn yet (waiting or being
    /// drawn): asked again, they are not drawn twice.
    pending: BTreeSet<ApartKey>,
    /// Bumped when the pictures are cleared: what was asked before is not
    /// kept.
    generation: u64,
    /// Called after each drawing of this session ends, kept or not, for
    /// Preview to draw its page again.
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Which session (while it lasts), picture and generation a drawing is
/// for.
struct Ticket {
    owner: std::sync::Weak<Mutex<Owner>>,
    key: ApartKey,
    generation: u64,
}

/// A drawing asked for.
struct DrawJob {
    ticket: Ticket,
    image: LibraryImage,
    draw: ApartJob,
}

/// The drawings waiting for the drawing thread, and whether it runs.
struct Drawer {
    queue: std::collections::VecDeque<DrawJob>,
    running: bool,
}

static DRAWER: Mutex<Drawer> = Mutex::new(Drawer {
    queue: std::collections::VecDeque::new(),
    running: false,
});

impl Ticket {
    /// Ends the drawing: keeps what it drew, if anything, for a session
    /// that still waits for it, and with `tell` tells the session, which
    /// asks again on its next repaint for what it still needs.
    fn end(self, drawn: Option<DecodedPicture>, tell: bool) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let notify = {
            let mut owner = lock(&owner);
            if owner.generation == self.generation {
                owner.pending.remove(&self.key);
                if let Some(drawn) = drawn {
                    if owner.drawn.len() >= APART_DRAWN {
                        owner.drawn.pop_front();
                    }
                    owner.drawn.push_back((self.key, drawn));
                }
            }
            owner.notify.clone().filter(|_| tell)
        };
        if let Some(notify) = notify {
            notify();
        }
    }

    /// Whether its session is still there and asks in the same
    /// generation.
    fn live(&self) -> bool {
        self.owner
            .upgrade()
            .is_some_and(|owner| lock(&owner).generation == self.generation)
    }
}

/// The drawing thread: draws what waits, oldest first, skipping what no
/// session waits for any more, and ends when nothing waits. A drawing that
/// panics is an error, so its picture never stays pending.
fn run_drawer() {
    loop {
        let DrawJob {
            ticket,
            image,
            draw,
        } = {
            let mut drawer = lock(&DRAWER);
            match drawer.queue.pop_front() {
                Some(job) => job,
                None => {
                    drawer.running = false;
                    return;
                }
            }
        };
        if !ticket.live() {
            ticket.end(None, true);
            continue;
        }
        let picture = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| draw(&image)))
            .unwrap_or_else(|_| {
                Err(ReportError::unsupported(
                    "A report picture could not be drawn",
                ))
            });
        ticket.end(Some((image, picture)), true);
    }
}

impl Drawing {
    /// The picture `draw` makes of `image` for `key`, once drawn (taken out
    /// of here for the caller's cache); pending until then. A drawing of
    /// bytes the layout no longer has is drawn again.
    fn take_or_start(
        &self,
        key: ApartKey,
        image: &LibraryImage,
        draw: impl FnOnce(&LibraryImage) -> Result<Arc<Picture>, ReportError> + Send + 'static,
    ) -> Result<Arc<Picture>, ReportError> {
        let generation = {
            let mut owner = lock(&self.0);
            if let Some(at) = owner.drawn.iter().position(|(k, _)| *k == key) {
                if let Some((_, (source, picture))) = owner.drawn.remove(at) {
                    if source == *image {
                        return picture;
                    }
                }
            }
            if !owner.pending.insert(key) {
                return Err(drawing_pictures());
            }
            owner.generation
        };
        let job = DrawJob {
            ticket: Ticket {
                owner: Arc::downgrade(&self.0),
                key,
                generation,
            },
            image: image.clone(),
            draw: Box::new(draw),
        };
        let (dropped, start) = {
            let mut drawer = lock(&DRAWER);
            let dropped = (drawer.queue.len() >= APART_QUEUED)
                .then(|| drawer.queue.pop_front())
                .flatten();
            drawer.queue.push_back(job);
            let start = !drawer.running;
            drawer.running = true;
            (dropped, start)
        };
        if let Some(dropped) = dropped {
            dropped.ticket.end(None, true);
        }
        if start {
            if let Err(error) = std::thread::Builder::new()
                .name("om-preview-pictures".into())
                .spawn(run_drawer)
            {
                let waiting: Vec<DrawJob> = {
                    let mut drawer = lock(&DRAWER);
                    drawer.running = false;
                    drawer.queue.drain(..).collect()
                };
                // Untold: a repaint would only ask again and fail again.
                for job in waiting {
                    job.ticket.end(None, false);
                }
                return Err(ReportError::unsupported(format!(
                    "Preview could not start drawing its pictures: {error}"
                )));
            }
        }
        Err(drawing_pictures())
    }

    /// Keeps `picture`, drawn here and taken, to be taken again: one its
    /// caller could not keep (past the static-picture budget) is not drawn
    /// again on every repaint.
    fn keep(
        &self,
        key: ApartKey,
        image: &LibraryImage,
        picture: Result<Arc<Picture>, ReportError>,
    ) {
        let mut owner = lock(&self.0);
        if owner.drawn.len() >= APART_DRAWN {
            owner.drawn.pop_front();
        }
        owner.drawn.push_back((key, (image.clone(), picture)));
    }

    /// Calls `notify` after each drawing ends, once one is set.
    fn on_drawn(&self, notify: impl FnOnce() -> Arc<dyn Fn() + Send + Sync>) {
        let mut owner = lock(&self.0);
        if owner.notify.is_none() {
            owner.notify = Some(notify());
        }
    }

    /// Throws away what is drawn and what was asked for: a drawing asked
    /// before is not kept, and the same picture asked for again is drawn
    /// anew rather than waiting for it.
    fn clear(&self) {
        let mut owner = lock(&self.0);
        owner.generation = owner.generation.wrapping_add(1);
        owner.drawn.clear();
        owner.pending.clear();
    }
}

/// `mutex`'s value, also after a thread panicked holding it: the maps it
/// guards stay whole.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The error a page gives while one of its SVG pictures is being drawn
/// apart: pending (code -1, as for data still loading), so Preview says so
/// and draws the page again later.
fn drawing_pictures() -> ReportError {
    ReportError {
        code: -1,
        message: "Loading report pictures…".into(),
    }
}
/// A library picture's key, and for SVG the raster size in pixels it is
/// drawn at.
type PictureKey = (u64, Option<[u32; 2]>);
type DecodedPicture = (LibraryImage, Result<Arc<Picture>, ReportError>);
/// Container data's MD5, its frame's size in hundredths of a point, its
/// graphic format, print scale (its bits) and clockwise turn.
type ContainerKey = ([u8; 16], [u64; 2], u16, u64, bool);
/// The picture and where it goes in the frame; `None` for data that does
/// not decode.
type ContainerPicture = Option<(Arc<Picture>, [f64; 4])>;
/// A button icon's library key, tint and side in pixels.
type IconKey = (u64, Option<[u8; 4]>, u32);
impl std::fmt::Debug for Pictures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let containers = self.1.borrow();
        f.debug_set()
            .entries(self.0.borrow().keys())
            .entries(containers.shown.keys().chain(&containers.failed))
            .entries(self.2.borrow().keys())
            .finish()
    }
}

/// The decoded container samples a report document keeps, in bytes
/// ([`ContainerCache`]).
const CONTAINER_BUDGET: usize = 512 << 20;

/// The undecodable container data a [`ContainerCache`] remembers, so that
/// data repeated on every page is not decoded again each time. Such an
/// entry holds no samples, so the budget alone would keep every one.
const KEPT_FAILURES: usize = 64;

/// Container pictures decoded for one owner. Past `budget` bytes of
/// samples the least recently used go first, and a picture larger than the
/// budget is shown but not kept. A document embeds a picture that has gone
/// once its page is written, and a later page that shows it again uses that
/// image ([`render_planned`]), so it keeps about the budget however many
/// pictures it prints, and at any Page Setup scale, which multiplies what
/// each one holds ([`decode_container_picture`]).
struct ContainerCache {
    /// Each picture, where it goes in its frame, and its last use.
    shown: BTreeMap<ContainerKey, (Arc<Picture>, [f64; 4], u64)>,
    /// The keys by last use, least recent first.
    order: BTreeMap<u64, ContainerKey>,
    /// Data that did not decode, the latest last, at most
    /// [`KEPT_FAILURES`].
    failed: std::collections::VecDeque<ContainerKey>,
    /// The pictures let go or not kept since [`ContainerCache::take_gone`].
    gone: Vec<ContainerKey>,
    uses: u64,
    /// The samples `shown` holds, in bytes.
    held: usize,
    budget: usize,
    /// After each page a document wrote with this cache, the samples only
    /// its writer still held, in bytes ([`render_planned`]).
    #[cfg(test)]
    writer_only: Vec<usize>,
}

impl Default for ContainerCache {
    fn default() -> Self {
        ContainerCache::with_budget(CONTAINER_BUDGET)
    }
}

impl ContainerCache {
    fn with_budget(budget: usize) -> Self {
        ContainerCache {
            shown: BTreeMap::new(),
            order: BTreeMap::new(),
            failed: Default::default(),
            gone: Vec::new(),
            uses: 0,
            held: 0,
            budget,
            #[cfg(test)]
            writer_only: Vec::new(),
        }
    }

    /// What is kept for `key`, its picture now the most recently used.
    fn get(&mut self, key: &ContainerKey) -> Option<ContainerPicture> {
        if let Some((picture, placed, used)) = self.shown.get_mut(key) {
            self.order.remove(used);
            self.uses += 1;
            *used = self.uses;
            self.order.insert(self.uses, *key);
            return Some(Some((picture.clone(), *placed)));
        }
        self.failed.contains(key).then_some(None)
    }

    fn insert(&mut self, key: ContainerKey, shown: &ContainerPicture) {
        let Some((picture, placed)) = shown else {
            if self.failed.len() == KEPT_FAILURES {
                self.failed.pop_front();
            }
            self.failed.push_back(key);
            return;
        };
        if let Some((old, _, used)) = self.shown.remove(&key) {
            self.order.remove(&used);
            self.held -= old.rgba.len();
        }
        let bytes = picture.rgba.len();
        if bytes > self.budget {
            self.gone.push(key);
            return;
        }
        while self.held + bytes > self.budget {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some((gone, ..)) = self.shown.remove(&oldest) {
                self.held -= gone.rgba.len();
                self.gone.push(oldest);
            }
        }
        self.uses += 1;
        self.order.insert(self.uses, key);
        self.held += bytes;
        self.shown
            .insert(key, (picture.clone(), *placed, self.uses));
    }

    /// The keys of the pictures let go or not kept since last asked.
    fn take_gone(&mut self) -> Vec<ContainerKey> {
        std::mem::take(&mut self.gone)
    }

    fn clear(&mut self) {
        self.shown.clear();
        self.order.clear();
        self.failed.clear();
        self.gone.clear();
        self.held = 0;
    }
}

/// Icon pixels per point: the side of an icon's raster is this many times
/// its printed side (288 pixels an inch), so it stays sharp on paper.
const ICON_SCALE: f64 = 4.0;

/// An SVG icon tinted as Browse tints it (`document::tinted_image`) and
/// drawn as Browse draws it (in the SVG worker, what it does not draw left
/// out) into `side` x `side` pixels, stretched as Browse stretches it into
/// its square.
fn rasterize_icon(
    key: u64,
    image: &LibraryImage,
    tint: Option<egui::Color32>,
    side: u32,
) -> Result<Picture, ReportError> {
    let data = if image.data.len() as u64 > static_picture::MAX_BYTES {
        Err("SVG input exceeds the picture limit".to_owned())
    } else {
        Ok(crate::document::tinted_image(image, tint))
    };
    data.and_then(|data| {
        static_picture::svg(&data, Some([side, side]), svg_worker::Unsupported::Skip)
    })
    .map_err(|error| {
        ReportError::unsupported(format!(
            "Library image {key} could not be drawn for the report: {error}"
        ))
    })
}

/// `object`'s printed lines for `text` in [`label_and_icon`]'s label box,
/// none when it gives none or leaves a button's text no room, and a
/// button's icon square.
fn label_text_and_icon(
    layout: &Layout,
    object: &LayoutObject,
    text: &ReportText,
    bounds: &Rect,
    style: &ResolvedStyle,
    overflow: Overflow,
    conditions: &[usize],
) -> Result<(Vec<TextLine>, Option<Rect>), ReportError> {
    // A label above or below its icon gets a box as high as its lines,
    // as in Browse, so it sits at the top of that box whatever its
    // alignment.
    let stacked = object
        .button
        .as_ref()
        .is_some_and(|b| b.library_key != 0 && matches!(b.display_type, 2 | 3));
    let style = match stacked {
        true => std::borrow::Cow::Owned(ResolvedStyle {
            vertical_align: Some(0),
            ..style.clone()
        }),
        false => std::borrow::Cow::Borrowed(style),
    };
    // A button's label shows only where its text padding leaves room, as
    // in Browse (`paint_turned_text`); its print insets count here too.
    // A label with room is laid out and cut to its box. Padding that is
    // not a length is left for the layout to refuse.
    let pad = style.padding.map(|p| p.unwrap_or(0.0));
    let room = |r: &Rect| {
        object.button.is_none()
            || pad.iter().any(|p| !p.is_finite() || *p < 0.0)
            || (r.width() - pad[1] - pad[3] > 0.0 && r.height() - pad[0] - pad[2] > 0.0)
    };
    let height = |inner: &Rect| {
        // A label without room does not print. Its box takes all the
        // icon and its gap leave, as Browse's measure of it nearly always
        // does: its padding fills the box, or at no width it sets a
        // character a line.
        if !room(inner) {
            return Ok(f64::INFINITY);
        }
        let (lines, needed, _) = prepare_object_text(
            layout,
            object,
            text,
            inner,
            &style,
            Overflow::Clip,
            conditions,
        )?;
        Ok(lines_height(&lines, needed, inner, &style))
    };
    let (label, icon) = label_and_icon(layout, object, bounds, &text.value, height)?;
    let lines = match label {
        Some(label) if room(&label) => {
            prepare_object_text(layout, object, text, &label, &style, overflow, conditions)?.0
        }
        _ => Vec::new(),
    };
    Ok((lines, icon))
}

/// The height of a box `lines` fit in without being cut, top-aligned in
/// `r` with the padding of `style`: `needed`, or more when the first
/// baseline, rounded to a whole point, carries the last line's descent
/// lower ([`prepare_styled_text_in`]).
fn lines_height(lines: &[TextLine], needed: f64, r: &Rect, style: &ResolvedStyle) -> f64 {
    let Some(last) = lines.last() else {
        return needed;
    };
    let face = last.face.face();
    let descent = -f64::from(face.descender()) * last.size / f64::from(face.units_per_em());
    let below = style.padding[2].unwrap_or(0.0);
    needed.max(last.baseline + descent + below - r.top)
}

/// The box `object`'s label is laid out in, `None` when no label shows,
/// and a button's icon square, placed as Browse places them
/// (`paint_label_icon`), by [`crate::document::button_inner_box`] and
/// [`crate::document::button_icon_and_label`]: a button with a label
/// reserves its inner border's padding, and its icon goes on the side its
/// display type names. A label above or below its icon is as high as
/// `label_height` measures it in the box the padding leaves. A Text object
/// takes its whole frame.
///
/// A turned Text object or button ([`LabelTurn`]) is laid out upright in
/// its frame with the width and height exchanged for a quarter turn, as
/// Browse lays it out. Its label box stays upright: both painters turn the
/// lines about the frame's center ([`ReportObject::turn`]). Its icon
/// square is where the turn takes it, and the painters turn the icon in it.
fn label_and_icon(
    layout: &Layout,
    object: &LayoutObject,
    bounds: &Rect,
    label: &str,
    label_height: impl FnOnce(&Rect) -> Result<f64, ReportError>,
) -> Result<(Option<Rect>, Option<Rect>), ReportError> {
    let turn = LabelTurn::read(object).unwrap_or_default();
    let center = (
        (bounds.left + bounds.right) / 2.0,
        (bounds.top + bounds.bottom) / 2.0,
    );
    let upright = turned_rect(turn, center, bounds);
    let Some(button) = &object.button else {
        return Ok((Some(upright), None));
    };
    let has_label = !label.is_empty();
    let padding = match has_label {
        true => inner_padding(layout, object),
        false => [None; 4],
    };
    let Some(inner) = crate::document::button_inner_box(&upright, padding) else {
        return Ok((None, None));
    };
    if button.library_key == 0 {
        return Ok((Some(inner), None));
    }
    let height = match has_label && matches!(button.display_type, 2 | 3) {
        true => label_height(&inner)?,
        false => 0.0,
    };
    let (icon, label) = crate::document::button_icon_and_label(
        &inner,
        (button.icon_size, button.display_type),
        has_label,
        padding,
        || height,
    );
    let label = (label.width() > 0.0 && label.height() > 0.0).then_some(label);
    Ok((label, Some(turned_rect(turn, center, &icon))))
}

/// The padding a button's inner border (component 2) stores, top, right,
/// bottom and left, as Browse reads it (`paint_label_icon`).
fn inner_padding(layout: &Layout, object: &LayoutObject) -> [Option<f64>; 4] {
    crate::document::formatted_style(layout, object, &[], 2, 1).padding
}

/// `r` turned by `turn` about `center`, in page points: the rectangle its
/// turned corners enclose, as `LabelTurn::rect` turns Browse's.
fn turned_rect(turn: LabelTurn, center: (f64, f64), r: &Rect) -> Rect {
    if turn == LabelTurn::Upright {
        return r.clone();
    }
    let point = |x: f64, y: f64| {
        let (dx, dy) = turn.offset(x - center.0, y - center.1);
        (center.0 + dx, center.1 + dy)
    };
    let (a, b) = (point(r.left, r.top), point(r.right, r.bottom));
    Rect {
        left: a.0.min(b.0),
        right: a.0.max(b.0),
        top: a.1.min(b.1),
        bottom: a.1.max(b.1),
        ..Default::default()
    }
}

/// The PDF matrix that turns user space by `turn` about (`x`, `y`), in PDF
/// coordinates, whose y axis points up: the turn [`turned_rect`] applies
/// on the page.
fn pdf_turn(turn: LabelTurn, x: f32, y: f32) -> [f32; 6] {
    // The page's y axis points down: take each PDF axis there and back.
    // Adding zero clears the sign of a negated zero.
    let (a, b) = turn.offset(1.0_f32, 0.0);
    let (c, d) = turn.offset(0.0_f32, -1.0);
    let [a, b, c, d] = [a + 0.0, -b + 0.0, c + 0.0, -d + 0.0];
    [a, b, c, d, x - (a * x + c * y), y - (b * x + d * y)]
}
impl Pictures {
    /// Preview's pictures: an SVG picture or icon not drawn yet is drawn in
    /// the SVG worker from the session's drawing thread ([`Drawing`]), which
    /// can take seconds (`svg_worker`), and the page is pending
    /// ([`drawing_pictures`]) until it is, so the window keeps painting and
    /// taking input meanwhile. PDF and Print draw in line
    /// ([`Pictures::default`]).
    pub fn drawn_apart() -> Pictures {
        Pictures(
            Default::default(),
            // Preview keeps every container picture it showed until its
            // pictures are cleared.
            RefCell::new(ContainerCache::with_budget(usize::MAX)),
            Default::default(),
            Some(Drawing::default()),
            true,
        )
    }

    /// A document's pictures keeping at most `budget` bytes of container
    /// samples.
    #[cfg(test)]
    pub(crate) fn with_container_budget(budget: usize) -> Pictures {
        Pictures {
            1: RefCell::new(ContainerCache::with_budget(budget)),
            ..Pictures::default()
        }
    }

    /// The container samples kept, in bytes.
    #[cfg(test)]
    pub(crate) fn container_bytes(&self) -> usize {
        let cache = self.1.borrow();
        cache
            .shown
            .values()
            .map(|(shown, ..)| shown.rgba.len())
            .sum()
    }

    /// After each page a document wrote with these pictures, the samples
    /// only its writer still held, in bytes.
    #[cfg(test)]
    pub(crate) fn writer_only(&self) -> Vec<usize> {
        self.1.borrow().writer_only.clone()
    }

    /// The scale pictures are sampled for on a page printed at `scale`
    /// (Page Setup's): a document's at the size they print at on the
    /// sheet, Save Records as PDF's too, whose page in layout points
    /// prints on the sheet at `scale` ([`PdfPage::Layout`]); Preview's
    /// at the layout's own size, as before scales other than 100%. Preview
    /// shows a page no larger than the sheet at 100% zoom and magnifies
    /// above it as zooming in does, so larger samples would only grow its
    /// textures past the display's limit and keep one more of each in its
    /// cache per scale.
    fn sampling(&self, scale: f64) -> f64 {
        if self.4 {
            1.0
        } else {
            scale
        }
    }

    pub fn clear(&mut self) {
        self.0.get_mut().clear();
        self.1.get_mut().clear();
        self.2.get_mut().clear();
        if let Some(drawing) = &self.3 {
            drawing.clear();
        }
    }

    /// Has `notify` made (once) and called after each picture drawn apart
    /// is ready: Preview asks for a repaint then, rather than polling.
    pub fn on_drawn(&self, notify: impl FnOnce() -> Arc<dyn Fn() + Send + Sync>) {
        if let Some(drawing) = &self.3 {
            drawing.on_drawn(notify);
        }
    }

    /// Button `object`'s icon, library image `key`, `side` pixels square:
    /// an SVG tinted and rasterized as Browse paints it, a PNG or JPEG
    /// decoded as a picture.
    fn icon(
        &self,
        layout: &Layout,
        object: &LayoutObject,
        key: u64,
        tint: Option<Color>,
        side: u32,
    ) -> Result<Arc<Picture>, ReportError> {
        let image = layout.library_images.get(&key).ok_or_else(|| {
            ReportError::unsupported(format!(
                "The icon of report button {} (library image {key}) is missing",
                object.id
            ))
        })?;
        let tint = tint.map(crate::document::color);
        let cache_key = (key, tint.map(|c| c.to_array()), side);
        let mut decoded = self.2.borrow_mut();
        if let Some((source, picture)) = decoded.get(&cache_key) {
            if source == image {
                return picture.clone();
            }
        }
        // An icon past the SVG limit is refused in line, never copied.
        let apart = self
            .3
            .as_ref()
            .filter(|_| image.data.len() as u64 <= static_picture::MAX_BYTES);
        let picture = match (image.format, apart) {
            (LibraryImageFormat::Svg, Some(drawing)) => {
                match drawing.take_or_start(ApartKey::Icon(cache_key), image, move |image| {
                    rasterize_icon(key, image, tint, side).map(Arc::new)
                }) {
                    Err(error) if error.code == -1 => return Err(error),
                    drawn => drawn,
                }
            }
            (LibraryImageFormat::Svg, None) => rasterize_icon(key, image, tint, side).map(Arc::new),
            _ => decode_picture(key, image).map(Arc::new),
        };
        decoded.insert(cache_key, (image.clone(), picture.clone()));
        picture
    }

    /// What container data shows in a frame of `size` points, printed at
    /// `print_scale`: its picture and where the format places it ([left,
    /// top, width, height] in the frame), `Some(None)` for data that does
    /// not decode, `None` for data without a picture (a file).
    fn container(
        &self,
        data: &om_data::calc::Container,
        format: GraphicFormat,
        size: (f64, f64),
        print_scale: f64,
        clockwise: bool,
    ) -> Option<ContainerPicture> {
        let (_, bytes) = om_data::containers::picture_stream(data)?;
        let md5 = match &data.library {
            Some(library) => library.md5,
            None => om_data::containers::md5([(b"".as_slice(), bytes)]),
        };
        let hundredths = |v: f64| (v.max(0.0) * 100.0).round() as u64;
        let key = (
            md5,
            [hundredths(size.0), hundredths(size.1)],
            format.0,
            print_scale.to_bits(),
            clockwise,
        );
        if let Some(shown) = self.1.borrow_mut().get(&key) {
            return Some(shown);
        }
        let shown = decode_container_picture(bytes, format, size, print_scale, clockwise).map(
            |(picture, placed)| {
                let container = Some(key);
                (
                    Arc::new(Picture {
                        container,
                        ..picture
                    }),
                    placed,
                )
            },
        );
        self.1.borrow_mut().insert(key, &shown);
        Some(shown)
    }

    /// Static picture `object` of `layout`; an SVG rasterized for the size
    /// it prints at, `print_scale` times its frame.
    fn get(
        &self,
        layout: &Layout,
        object: &LayoutObject,
        print_scale: f64,
    ) -> Result<Arc<Picture>, ReportError> {
        let key = object.graphic.as_ref().map_or(0, |g| g.library_key);
        let size = object.bounds.as_ref().map(|b| (b.width(), b.height()));
        self.library(layout, key, size, print_scale, || {
            format!(
                "The picture of report object {} (library image {key}) is missing",
                object.id
            )
        })
    }

    /// The image fill of `style` (its `background-image` layers,
    /// [`ResolvedStyle::background_images`]) on `frame`, the first on top,
    /// each stretched over the frame as Browse draws them. Each image is
    /// read as a static picture of that frame's size ([`Pictures::get`]),
    /// from the same cache, so a raster image decodes once whatever frames
    /// show it. A layer whose image is missing or does not decode refuses
    /// the page, as such a picture does: PDF and Print refuse the job, and
    /// Preview shows the pages that do not draw the layer. Browse leaves out
    /// a missing image, but one with a known signature that does not decode
    /// reaches `egui::Image::paint_at`, which paints egui's error mark
    /// (`document.rs`'s `paint_box_with`). A frame with no area draws none.
    /// `what` names the frame in a refusal.
    fn fill_images(
        &self,
        layout: &Layout,
        style: &ResolvedStyle,
        frame: &Rect,
        print_scale: f64,
        what: impl Fn() -> String,
    ) -> Result<Vec<(Arc<Picture>, Rect)>, ReportError> {
        let keys = style.background_images.as_deref().unwrap_or_default();
        let side = |points: f64| points.is_finite() && points > 0.0;
        if keys.is_empty() || !side(frame.width()) || !side(frame.height()) {
            return Ok(Vec::new());
        }
        let size = Some((frame.width(), frame.height()));
        keys.iter()
            .map(|&key| {
                let picture = self.library(layout, key, size, print_scale, || {
                    format!(
                        "The image fill of {} (library image {key}) is missing",
                        what()
                    )
                })?;
                Ok((picture, frame.clone()))
            })
            .collect()
    }

    /// Library image `key` of `layout` as a static picture for a frame of
    /// `size` points, an SVG rasterized for `print_scale` times it. A key
    /// the library does not hold refuses with `missing`.
    fn library(
        &self,
        layout: &Layout,
        key: u64,
        size: Option<(f64, f64)>,
        print_scale: f64,
        missing: impl FnOnce() -> String,
    ) -> Result<Arc<Picture>, ReportError> {
        let image =
            (layout.library_images.get(&key)).ok_or_else(|| ReportError::unsupported(missing()))?;
        let size = if image.format == LibraryImageFormat::Svg {
            let (width, height) =
                size.ok_or_else(|| ReportError::unsupported("A report SVG picture has no bounds"))?;
            Some(static_picture::raster_size(
                width * print_scale,
                height * print_scale,
            )?)
        } else {
            None
        };
        let cache_key = (key, size);
        let mut decoded = self.0.borrow_mut();
        if let Some((source, picture)) = decoded.get(&cache_key) {
            if source == image {
                return picture.clone();
            }
        }
        // A picture past the SVG limit is refused in line, never copied.
        let apart = self
            .3
            .as_ref()
            .filter(|_| image.data.len() as u64 <= static_picture::MAX_SVG_BYTES);
        let picture = match (apart, size) {
            (Some(drawing), Some(_)) => {
                match drawing.take_or_start(ApartKey::Picture(cache_key), image, move |image| {
                    static_picture::decode(key, image, size).map(Arc::new)
                }) {
                    Err(error) if error.code == -1 => return Err(error),
                    drawn => drawn,
                }
            }
            _ => static_picture::decode(key, image, size).map(Arc::new),
        };
        let retained: usize = decoded
            .values()
            .map(|(source, p)| {
                source
                    .data
                    .len()
                    .saturating_add(p.as_ref().map_or(0, |p| p.rgba.len()))
            })
            .sum();
        if retained
            .saturating_add(picture.as_ref().map_or(0, |p| p.rgba.len()))
            .saturating_add(image.data.len())
            > 512 << 20
        {
            // Drawn apart, it is kept there to be refused again, not drawn
            // again on every repaint.
            if let (Some(drawing), Some(_)) = (apart, size) {
                drawing.keep(ApartKey::Picture(cache_key), image, picture);
            }
            return Err(ReportError::unsupported(
                "Report static pictures exceed the 512 MiB static-picture cache budget",
            ));
        }
        decoded.insert(cache_key, (image.clone(), picture.clone()));
        picture
    }
}
#[derive(Clone, Debug)]
pub(crate) struct ReportPart {
    pub bounds: Rect,
    pub style: ResolvedStyle,
    pub objects: Vec<ReportObject>,
    /// Its style's image fill ([`Pictures::fill_images`]). A piece of a
    /// body split across pages stretches it over the whole body, of which
    /// `bounds` shows a piece.
    pub images: Vec<(Arc<Picture>, Rect)>,
}
#[derive(Clone, Debug)]
pub(crate) struct ReportPage {
    pub parts: Vec<ReportPart>,
}

impl ReportPage {
    /// Every picture the page draws: image fills, static and container
    /// pictures and button icons.
    pub(crate) fn pictures(&self) -> impl Iterator<Item = &Arc<Picture>> {
        self.parts.iter().flat_map(|part| {
            let objects = part.objects.iter().flat_map(|object| {
                let icon = object.icon.iter().map(|(icon, _)| icon);
                let fill = object.images.iter().map(|(picture, _)| picture);
                object.picture.iter().chain(icon).chain(fill)
            });
            part.images
                .iter()
                .map(|(picture, _)| picture)
                .chain(objects)
        })
    }
}

type SourceObject<'a> = (&'a LayoutObject, Rect, usize);

/// A found set's record ids and the sorted groups read for them.
pub(crate) type FoundSetGroups = (std::sync::Arc<[u64]>, Vec<BreakGroups>);

/// Grouping reads every found record's sort values once per found set, and
/// each sub-summary value reads its summary's found-set run; both are linear
/// in the found set, so grouped reports are bounded explicitly. Measuring
/// parts that sliding resizes is linear too and shares the bound.
pub(crate) const MAX_GROUPED_RECORDS: u64 = 10_000;

/// Keep the layout's occurrence-qualified keys for pagination and the
/// corresponding found-set sort ids for grouping, in the same order.
pub(crate) struct ReportBreaks {
    keys: Vec<BreakField>,
    pub sort_fields: Vec<u64>,
}

impl ReportBreaks {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

pub(crate) fn report_breaks(
    layout: &Layout,
    schema: &om_data::host::CalcSchema,
    occurrence: u64,
) -> Result<ReportBreaks, ReportError> {
    use om_data::host::{JoinOp, UNRESOLVED_SORT_FIELD};
    let keys = om_layout::pagination::report_breaks(layout).map_err(ReportError::unsupported)?;
    let table = schema.table_of(occurrence).map(|t| t.id);
    let mut sort_fields = Vec::with_capacity(keys.len());
    for field in &keys {
        let def = schema
            .field(field.occurrence, field.field)
            .ok_or_else(|| ReportError::unsupported("The sub-summary break field is missing"))?;
        if def.summary.is_some() || def.value_type == om_data::calc::ValueType::Container {
            return Err(ReportError::unsupported(
                "Summary and container sub-summary break fields are unsupported",
            ));
        }
        if schema.table_of(field.occurrence).map(|t| t.id) == table {
            sort_fields.push(field.field);
        } else if table.is_some()
            && !def.global
            && schema.external_occurrence(field.occurrence).is_none()
            && schema.external_occurrence(occurrence).is_none()
            && schema.occurrence_table_file(field.occurrence)
                == schema.occurrence_table_file(occurrence)
            && schema.relationships().iter().any(|rel| {
                let pair = (rel.left, rel.right);
                (pair == (occurrence, field.occurrence) || pair == (field.occurrence, occurrence))
                    && matches!(rel.predicates.as_slice(), [p] if p.op == JoinOp::Equal)
            })
        {
            // Field numbers are table-local. A local sort cannot activate
            // this break. If the sort has any unresolved key, found_groups
            // will match the marker and refuse before reading group values.
            sort_fields.push(UNRESOLVED_SORT_FIELD);
        } else {
            return Err(ReportError::unsupported(
                "Unsupported related sub-summary break field",
            ));
        }
    }
    Ok(ReportBreaks { keys, sort_fields })
}

/// A failure of `FileCalc::found_groups` as a report refusal.
pub(crate) fn group_error(error: om_data::host::GroupError) -> ReportError {
    use om_data::host::GroupError;
    ReportError {
        code: 3,
        message: match error {
            GroupError::RelatedSortKey => {
                "Sub-summary groups on or after a related-field sort key are unsupported".into()
            }
            GroupError::UnevaluableKey => {
                "A sub-summary group's sort key could not be calculated on every record".into()
            }
            GroupError::VariableKey => "Sub-summary groups by a calculation that may read \
                variables are unsupported: the records were not sorted with them"
                .into(),
            GroupError::Calc(error) => format!(
                "The report groups could not be read (error {})",
                error.code()
            ),
        },
    }
}

/// The groups of the found set at the `breaks` it is sorted by, for the
/// `selected` record ids in output order: the whole found set in its order,
/// or records of it (the current record keeps its group in the found set).
pub(crate) fn selected_groups(
    breaks: &ReportBreaks,
    found: &om_data::host::FoundGroups,
    selected: &[u64],
) -> Result<Vec<BreakGroups>, ReportError> {
    let stale = || ReportError::unsupported("The found set changed while grouping the report");
    let positions: Vec<usize> = if selected.len() == found.records.len() {
        if selected != &found.records[..] {
            return Err(stale());
        }
        (0..selected.len()).collect()
    } else {
        selected
            .iter()
            .map(|id| found.records.iter().position(|r| r == id).ok_or_else(stale))
            .collect::<Result<_, _>>()?
    };
    Ok(breaks
        .keys
        .iter()
        .zip(&found.breaks)
        .filter_map(|(field, sorted)| {
            let (depth, groups) = sorted.as_ref()?;
            Some(BreakGroups {
                field: *field,
                depth: *depth,
                groups: positions.iter().map(|&p| groups[p]).collect(),
            })
        })
        .collect())
}
fn report_objects<'a>(
    layout: &'a Layout,
    paper: &PageSize,
    fronts: &BTreeMap<u64, u64>,
) -> Result<Vec<SourceObject<'a>>, ReportError> {
    walk_report_objects(layout, paper, fronts, &mut Err)
}

/// Layout Setup's "Delineate fields on current record only": bit 0 of the
/// layout's options (layout-model.md 4.2).
fn delineates_current_record_only(layout: &Layout) -> bool {
    layout.def.as_ref().is_some_and(|def| def.flags & 0x1 != 0)
}

/// The panel each tab control of `layout` shows in the window `content`
/// reports for ([`ReportContent::front_panel`]), by control.
fn chosen_panels(layout: &Layout, content: &mut impl ReportContent) -> BTreeMap<u64, u64> {
    (layout.objects.objects.iter())
        .filter(|o| o.kind() == ObjectKind::TabControl)
        .filter_map(|control| Some((control.id, content.front_panel(control)?)))
        .collect()
}

/// Every refusal [`report_objects`] would give for `layout`, not only the
/// first: each refused object's, then the layout's own; and the ids of the
/// objects it would print. A refused object's contents are not checked.
/// For tools that rank what blocks reports.
#[cfg(test)]
pub(crate) fn report_object_refusals(
    layout: &Layout,
    paper: &PageSize,
) -> (Vec<ReportError>, Vec<u64>) {
    let mut refusals = Vec::new();
    let placed = walk_report_objects(layout, paper, &BTreeMap::new(), &mut |error| {
        refusals.push(error);
        Ok(())
    })
    .map(|objects| objects.iter().map(|(object, _, _)| object.id).collect())
    .unwrap_or_default();
    (refusals, placed)
}

/// [`report_objects`], passing each refusal to `refuse`: an error it
/// returns ends the walk, otherwise the walk goes on without the object.
fn walk_report_objects<'a>(
    layout: &'a Layout,
    paper: &PageSize,
    fronts: &BTreeMap<u64, u64>,
    refuse: &mut dyn FnMut(ReportError) -> Result<(), ReportError>,
) -> Result<Vec<SourceObject<'a>>, ReportError> {
    let mut objects: Vec<SourceObject<'a>> = Vec::new();
    let mut omitted_portal_parts = BTreeSet::new();
    let mut visited = BTreeSet::new();
    // Match Browse: roots define stacking, and each object is followed by
    // its contents, depth first in `childkey` order; unattached top-level
    // objects follow in storage order. Each start is walked with an
    // explicit stack, and an object is reached once, however its
    // containers list it.
    let starts = layout
        .objects
        .root
        .iter()
        .filter_map(|id| layout.objects.get(*id))
        .chain(layout.objects.objects.iter().filter(|o| o.parent.is_none()));
    // A child another container claimed is reached there.
    let contents = |object: &'a LayoutObject| {
        object
            .children
            .iter()
            .rev()
            .filter_map(|&id| layout.objects.get(id))
            .filter(move |child| child.parent == Some(object.id))
    };
    for start in starts {
        let mut stack = vec![(start, None)];
        while let Some((object, via)) = stack.pop() {
            if !visited.insert(object.id) {
                continue;
            }
            let placed = match report_object(
                layout,
                paper,
                object,
                via,
                &objects,
                &mut omitted_portal_parts,
            ) {
                Ok(placed) => placed,
                Err(error) => {
                    refuse(error)?;
                    None
                }
            };
            match placed {
                Some(source) => {
                    objects.push(source);
                    // A tab control prints its front panel only, as Browse
                    // paints only the active one; the others are neither
                    // printed nor checked.
                    if object.kind() == ObjectKind::TabControl {
                        let front = front_panel(layout, object, fronts.get(&object.id).copied());
                        let control = objects.len() - 1;
                        for child in contents(object) {
                            if child.kind() == ObjectKind::TabPanel && Some(child.id) != front {
                                let mut skipped = vec![child];
                                while let Some(hidden) = skipped.pop() {
                                    if visited.insert(hidden.id) {
                                        skipped.extend(contents(hidden));
                                    }
                                }
                            } else {
                                stack.push((child, Some(control)));
                            }
                        }
                    }
                    // Only a group's, a portal's and a front tab panel's
                    // contents print (the others refuse); a portal's print
                    // in each row.
                    if matches!(
                        object.kind(),
                        ObjectKind::Group | ObjectKind::Portal | ObjectKind::TabPanel
                    ) {
                        let group = objects.len() - 1;
                        stack.extend(contents(object).map(|child| (child, Some(group))));
                    }
                }
                // Omitted objects (including children below the first
                // portal row) and refused objects contribute no descendants.
                None => {
                    let mut skipped: Vec<_> = contents(object).collect();
                    while let Some(child) = skipped.pop() {
                        if visited.insert(child.id) {
                            skipped.extend(contents(child));
                        }
                    }
                }
            }
        }
    }
    // What no walk reached is inside another kind of container (or a
    // containment cycle): refused, so nothing nested disappears silently.
    if layout
        .objects
        .objects
        .iter()
        .any(|object| !visited.contains(&object.id))
    {
        refuse(ReportError::unsupported(
            "Nested report objects are unsupported",
        ))?;
    }
    // Fixed fields above all sliding rows left the row spacing unchanged
    // when they fell beyond the printable width (layout-model.md 5.8).
    // Only sliding up based on all objects above was measured.
    let mut first_slide = vec![f64::INFINITY; layout.parts.len()];
    for (object, rect, part) in &objects {
        let up = object.slide_up();
        if object.flags & sliding::LEFT != 0 || up.is_some_and(|s| s.directly_above) {
            first_slide[*part] = f64::NEG_INFINITY;
        } else if up.is_some() {
            first_slide[*part] = first_slide[*part].min(rect.top);
        }
    }
    let part_of = |object: &LayoutObject| {
        let rect = layout.absolute_bounds(object.id)?;
        layout.parts.iter().position(|p| {
            rect.top >= p.top
                && rect.top < p.bottom()
                && !matches!(
                    p.kind(),
                    PartKind::TopNavigation | PartKind::BottomNavigation
                )
        })
    };
    let beyond: BTreeSet<usize> = (layout.objects.objects.iter())
        .filter_map(|o| {
            let r = layout.absolute_bounds(o.id)?;
            if !beyond_page(o, &r, paper) {
                return None;
            }
            let part = part_of(o)?;
            let fixed_above = o.kind() == ObjectKind::Field
                && o.children.is_empty()
                && o.parent.is_none_or(|id| {
                    layout
                        .objects
                        .get(id)
                        .is_some_and(|p| p.kind() == ObjectKind::Group)
                })
                && o.flags & (sliding::UP | sliding::LEFT) == 0
                && o.calcs.hide.is_none()
                && r.right.is_finite()
                && r.right > r.left
                && r.bottom > r.top
                && r.bottom < first_slide[part];
            (!fixed_above).then_some(part)
        })
        .collect();
    // Likewise whether an object hidden when printing still holds back
    // what slides up below it.
    let hidden: BTreeSet<usize> = (layout.objects.objects.iter())
        .filter(|o| o.flags & sliding::NON_PRINTING != 0)
        .filter_map(part_of)
        .collect();
    let mut conditional: BTreeSet<usize> = objects
        .iter()
        .filter(|(object, _, _)| object.calcs.hide.is_some())
        .map(|(_, _, part)| *part)
        .collect();
    // With only unconditional labels and lines set to slide up, there
    // is no sliding field to shrink and start a movement. The signature
    // area stays put with either visibility result (layout-model.md 5.8).
    conditional.retain(|&part| {
        !matches!(
            layout.parts[part].kind(),
            PartKind::Body | PartKind::TrailingGrandSummary
        ) || objects.iter().any(|(o, _, p)| {
            *p == part
                && (o.flags & sliding::LEFT != 0
                    || o.slide_up().is_some_and(|slide| {
                        slide.resize_part
                            || o.calcs.hide.is_some()
                            || !matches!(o.kind(), ObjectKind::Text | ObjectKind::Line)
                    }))
        })
    });
    for (parts, what) in [
        (&beyond, "objects beyond the printable width"),
        (&hidden, "objects hidden when printing"),
        (&omitted_portal_parts, "omitted portal objects"),
        (&conditional, "conditionally hidden objects"),
    ] {
        if parts.is_empty() {
            continue;
        }
        // Only what prints can slide: a slider that is itself left out (or
        // inside what is) moves nothing.
        if let Some((object, way)) = objects.iter().find_map(|(o, _, _)| {
            let part = part_of(o).filter(|part| parts.contains(part))?;
            Some((o, sliding_way(layout, o, part)?))
        }) {
            refuse(ReportError::unsupported(format!(
                "Report object {} slides {way} in a part with {what}; how those slide is \
                 unmeasured",
                object.id
            )))?;
        }
    }
    // Which FileMaker applies first, sliding left or sliding up, is
    // unmeasured; a part where objects do both is refused.
    for (a, _, pa) in &objects {
        let left = a.flags & sliding::LEFT != 0
            && layout.parts.get(*pa).is_some_and(|p| slides_in(p.kind()));
        if !left {
            continue;
        }
        if let Some((b, _, _)) = objects
            .iter()
            .find(|(b, _, pb)| pb == pa && slide_in_part(layout, b, *pb).is_some())
        {
            refuse(ReportError::unsupported(format!(
                "Report objects {} and {} slide left and up in one part; which FileMaker \
                 applies first is unmeasured",
                a.id, b.id
            )))?;
        }
    }
    // With "all objects above", even a label in another column can
    // hold back a row. Only the two rows may meet at the shared edge.
    // Check once per upper row. A second lower row is itself a neighbour.
    for (upper, a, part) in &objects {
        if repeated_field(upper).is_none() || slide_in_part(layout, upper, *part).is_none() {
            continue;
        }
        let Some((lower, b, _)) = objects
            .iter()
            .find(|(other, r, p)| p == part && stacked_rows(upper, a, other, r))
        else {
            continue;
        };
        let band = b.top - SLIDE_EPSILON..=a.bottom + SLIDE_EPSILON;
        if let Some((other, _, _)) = objects.iter().find(|(o, r, p)| {
            p == part
                && o.id != upper.id
                && o.id != lower.id
                && (band.contains(&r.top) || band.contains(&r.bottom))
        }) {
            refuse(ReportError::unsupported(format!(
                "Report object {} meets the overlap between repeating rows {} and {}",
                other.id, upper.id, lower.id
            )))?;
        }
    }
    // Without shrinking fields or merge text, labels and lines have no space
    // to close up. A backdrop, caption or fixed field can share their bounds
    // (layout-model.md 5.8). Sliding left has its own movement rules.
    let shrinking: BTreeSet<_> = objects
        .iter()
        .filter(|(o, _, p)| {
            slide_in_part(layout, o, *p).is_some()
                && (o.kind() == ObjectKind::Field
                    || (o.kind() == ObjectKind::Text && !plain_caption(o)))
        })
        .map(|(_, _, p)| *p)
        .collect();
    let stationary = |o: &LayoutObject| {
        matches!(
            o.kind(),
            ObjectKind::Line | ObjectKind::Rectangle | ObjectKind::Field
        ) || plain_caption(o)
    };
    // Keep only the measured overlap between aligned rows of repetitions.
    // Their order in the object store need not be their order on paper.
    for (i, (a, ra, pa)) in objects.iter().enumerate() {
        for (b, rb, pb) in &objects[i + 1..] {
            let way = sliding_way(layout, a, *pa).or(sliding_way(layout, b, *pb));
            if pa == pb
                && way.is_some()
                && ra.left < rb.right - SLIDE_EPSILON
                && rb.left < ra.right - SLIDE_EPSILON
                && ra.top < rb.bottom - SLIDE_EPSILON
                && rb.top < ra.bottom - SLIDE_EPSILON
                && !stacked_rows(a, ra, b, rb)
                && !stacked_rows(b, rb, a, ra)
            {
                if way == Some("up")
                    && ((!shrinking.contains(pa) && stationary(a) && stationary(b))
                        || caption_row(a, ra, b, rb))
                {
                    continue;
                }
                refuse(ReportError::unsupported(format!(
                    "Report objects {} and {} overlap and one slides {}; \
                     overlapping sliding objects are unsupported",
                    a.id,
                    b.id,
                    way.unwrap_or("up")
                )))?;
            }
        }
    }
    Ok(objects)
}

/// Print the same panel that Browse shows, even before the first paint.
fn front_panel(layout: &Layout, control: &LayoutObject, chosen: Option<u64>) -> Option<u64> {
    let panels = control.children.iter().copied().filter(|id| {
        layout
            .objects
            .get(*id)
            .is_some_and(|o| o.kind() == ObjectKind::TabPanel && o.parent == Some(control.id))
    });
    om_data::host::layout_objects::window_panel(control, chosen, panels)
}

/// Tab control `control`'s tabs at `rect` (its page bounds), as Browse
/// draws them (`document::tab_headers`): each panel's tab at its stored
/// left edge and width, the control's tab height high, in the panel's style
/// (state 7 for the front tab, 1 for the others), its label centered in
/// the panel's text style, else the control's size and color.
fn tab_headers(
    layout: &Layout,
    control: &LayoutObject,
    rect: &Rect,
    (index, front): (usize, Option<u64>),
    laid: &mut Vec<LaidOutObject>,
) -> Result<(), ReportError> {
    let height = f64::from(control.tab.as_ref().map_or(30, |tab| tab.tab_height.max(1)));
    let mut left = rect.left;
    for panel in (control.children.iter()).filter_map(|id| layout.objects.get(*id)) {
        if panel.kind() != ObjectKind::TabPanel || panel.parent != Some(control.id) {
            continue;
        }
        let info = panel.tab_panel.as_ref();
        let width = f64::from(info.map_or(100, |tab| tab.tab_width.max(1)));
        let x = info.map_or(left, |tab| rect.left + f64::from(tab.tab_left_edge));
        let bounds = Rect {
            left: x,
            top: rect.top,
            right: x + width,
            bottom: rect.top + height,
            ..Default::default()
        };
        let state = if Some(panel.id) == front { 7 } else { 1 };
        let mut text = crate::document::text_style(layout, panel, &[], state);
        let control_text = crate::document::text_style(layout, control, &[], state);
        text.font_size = text.font_size.or(control_text.font_size);
        text.color = text.color.or(control_text.color);
        text.text_align = Some(2);
        text.vertical_align = Some(1);
        let label = panel.text.as_deref().unwrap_or("");
        // Rounded as the panel's style rounds it, as Browse draws a tab.
        let radius = corner_radius(
            |id| layout.object_property(panel, 1, state, id),
            &format!("Report tab {}", panel.id),
        )?;
        laid.push(LaidOutObject {
            index,
            row_clip: None,
            text: prepare_text(label, &bounds, &text)?.0,
            bounds,
            conditions: Vec::new(),
            icon: None,
            fill: Some((
                crate::document::formatted_style(layout, panel, &[], 1, state),
                radius,
            )),
            checks: Vec::new(),
            container: None,
        });
        left = x + width;
    }
    Ok(())
}

/// A portal's rows, as Browse lays them out (`document::portals`): inside
/// the frame's borders, each its height over its number of rows. Its first
/// row shows the related record its initial row names.
struct PortalGeometry {
    /// The frame inside its borders.
    viewport: Rect,
    row_height: f64,
    /// Index of the related record in the first row.
    first: usize,
    /// The rows the viewport shows.
    rows: usize,
    /// What a first-row object moves by in the first row: the frame's
    /// left and top border widths.
    offset: (f64, f64),
}

fn portal_geometry(layout: &Layout, portal: &LayoutObject, rect: &Rect) -> Option<PortalGeometry> {
    let options = portal.portal.as_ref()?;
    let style = layout.object_style(portal, 1, 1);
    let [top, right, bottom, left] = style.portal_row_insets();
    let viewport = Rect {
        left: rect.left + left,
        top: rect.top + top,
        right: rect.right - right,
        bottom: rect.bottom - bottom,
        ..Default::default()
    };
    if !(viewport.width() > 0.0 && viewport.height() > 0.0) {
        return None;
    }
    let count = options.num_rows.clamp(1.0, 10_000.0);
    let row_height = ((rect.height() - top - bottom).max(1.0) / count).max(1.0);
    Some(PortalGeometry {
        // Less a rounding error: a frame of exactly n rows shows n, not n
        // and a sliver of another.
        rows: (viewport.height() / row_height - 1e-6)
            .ceil()
            .clamp(1.0, 10_000.0) as usize,
        row_height,
        first: options.initial_row.saturating_sub(1).max(0) as usize,
        offset: (left, top),
        viewport,
    })
}

/// Claris: only objects within the margins print. One wholly beyond the
/// printable width is left out with what it holds; the part's clip cuts one
/// that crosses it (inferred). A line on the edge is not beyond it: half its
/// stroke is inside.
fn beyond_page(object: &LayoutObject, rect: &Rect, paper: &PageSize) -> bool {
    let width = paper.printable_width();
    rect.left > width || (rect.left == width && object.kind() != ObjectKind::Line)
}

/// One object's place in the report: its absolute bounds and part, after
/// the checks every report object passes. `via` is the index in `objects`
/// of the group the object was reached through, `None` for a top-level
/// object. `None` omits the object and its contents when hidden for
/// printing, in a navigation part, wholly beyond the printable width
/// or when it is a label or field below its portal's first row.
fn report_object<'a>(
    layout: &'a Layout,
    paper: &PageSize,
    object: &'a LayoutObject,
    via: Option<usize>,
    objects: &[SourceObject<'a>],
    omitted_portal_parts: &mut BTreeSet<usize>,
) -> Result<Option<SourceObject<'a>>, ReportError> {
    // Hide when printing leaves the object, and what it holds, out of
    // every printed page (Claris, "Removing blank spaces in printouts";
    // layout-model.md 5.8), whatever else it is set to do or wherever it
    // is: nothing else about it is checked.
    if object.flags & sliding::NON_PRINTING != 0 {
        return Ok(None);
    }
    // Whether a tab control draws the caption of a panel hidden when
    // printing is unmeasured.
    if object.kind() == ObjectKind::TabControl
        && (object.children.iter())
            .filter_map(|id| layout.objects.get(*id))
            .any(|panel| panel.flags & sliding::NON_PRINTING != 0)
    {
        return Err(ReportError::unsupported(format!(
            "Report tab control {} has a panel hidden when printing; how its tab prints is \
             unmeasured",
            object.id
        )));
    }
    let rect = layout
        .absolute_bounds(object.id)
        .ok_or_else(|| ReportError::unsupported("A report object has no geometry"))?;
    let group = via.map(|index| &objects[index]);
    let in_portal = group.filter(|(container, _, _)| container.kind() == ObjectKind::Portal);
    // A child can start above the row by the width of the frame border.
    // Its portal determines the part even at a part boundary.
    let part = match in_portal {
        Some((_, _, part)) => *part,
        None => layout
            .parts
            .iter()
            .position(|p| rect.top >= p.top && rect.top < p.bottom())
            .ok_or_else(|| ReportError::unsupported("An object is outside the report parts"))?,
    };
    match (object.parent, group) {
        (None, None) => {}
        // A group's member prints with its group, in the group's part.
        (Some(parent), Some((container, _, container_part)))
            if parent == container.id && part == *container_part => {}
        (Some(_), Some(_)) => {
            return Err(ReportError::unsupported(format!(
                "Report object {} is not in its group's part",
                object.id
            )))
        }
        _ => {
            return Err(ReportError::unsupported(
                "Nested report objects are unsupported",
            ))
        }
    }
    if group.is_none()
        && matches!(
            layout.parts[part].kind(),
            PartKind::TopNavigation | PartKind::BottomNavigation
        )
    {
        return Ok(None);
    }
    if beyond_page(object, &rect, paper) {
        return Ok(None);
    }
    // Claris names the parts that never slide up; how an object set to
    // slide left moves in one of them is unmeasured.
    if object.flags & sliding::LEFT != 0
        && !layout.parts.get(part).is_some_and(|p| slides_in(p.kind()))
    {
        return Err(ReportError::unsupported(format!(
            "Report object {} slides left in a header, footer or title part; \
             how it slides there is unmeasured",
            object.id
        )));
    }
    if let Some(way) = sliding_way(layout, object, part) {
        if checkbox::is_set(object) {
            return Err(ReportError::unsupported(
                "Sliding checkbox sets in reports are unsupported",
            ));
        }
        // A portal's rows have its height; how its objects would slide in
        // a row, or a tab control, is unmeasured.
        if in_portal.is_some()
            || matches!(
                object.kind(),
                ObjectKind::Portal | ObjectKind::TabControl | ObjectKind::TabPanel
            )
        {
            return Err(ReportError::unsupported(format!(
                "Report object {} slides {way} in a portal; sliding portals is unsupported",
                object.id
            )));
        }
        // How FileMaker slides a group, or one of its members, is unmeasured.
        if group.is_some() || object.kind() == ObjectKind::Group {
            return Err(ReportError::unsupported(format!(
                "Report object {} slides {way} in a group; sliding groups is unsupported",
                object.id
            )));
        }
    }
    if !(matches!(
        object.kind(),
        ObjectKind::Text
            | ObjectKind::Field
            | ObjectKind::Rectangle
            | ObjectKind::RoundedRectangle
            | ObjectKind::Line
            | ObjectKind::Oval
            | ObjectKind::Graphic
            | ObjectKind::Button
            | ObjectKind::Group
            | ObjectKind::Portal
            | ObjectKind::TabControl
            | ObjectKind::TabPanel
    ) || is_web_viewer(object))
        || (in_portal.is_some()
            && (matches!(
                object.kind(),
                ObjectKind::Group | ObjectKind::Portal | ObjectKind::TabControl
            ) || is_web_viewer(object)))
        // A panel is a tab control's, and a tab control holds panels only.
        || (object.kind() == ObjectKind::TabPanel)
            != group.is_some_and(|(container, _, _)| container.kind() == ObjectKind::TabControl)
    {
        return Err(ReportError::unsupported(format!(
            "Unsupported report object or calculation: {} ({:?})",
            object.id,
            object.kind()
        )));
    }
    if let Some(field) = repeated_field(object) {
        // The record reader addresses repetitions 1 through 255. Check
        // the entire range before expanding, including a negative count
        // whose magnitude cannot be represented as a signed integer.
        let first = field.field_spec.as_ref().map_or(-1, |s| s.repetition);
        if first < 0
            || field.num_of_reps.unsigned_abs() > 256u32.saturating_sub(first.max(1) as u32)
        {
            return Err(ReportError::unsupported(
                "Invalid repeating report field range",
            ));
        }
        // A portal lays out its children separately. It must never receive
        // an unsplit field and silently print only its first repetition.
        // A hide condition is decided once for the whole field, before any
        // cell is read (visibility.rs).
        if in_portal.is_some()
            || field.display_type != 0
            || object.flags & sliding::LEFT != 0
            || (field.num_of_reps > 0 && object.slide_up().is_some())
        {
            return Err(ReportError::unsupported(format!(
                "Unsupported placement or control for repeating report field {}",
                object.id
            )));
        }
    }
    // LayoutObject.flags 0x4 enables Hide object when. Its Find-mode
    // option (0x100) has no effect in Preview or Print (layout-model.md
    // 5.5.2).
    let hide = object.flags & 0x4 != 0;
    let options = object.flags & !printed_flags(object.kind()) & !alignment_flags(layout, object);
    // Text and buttons turn by a quarter or half turn as Browse turns them
    // ([`label_and_icon`]); popover buttons and button bars do not print.
    // How a turned object slides or sits in a portal row is unmeasured.
    let unsupported_turn = match LabelTurn::read(object) {
        None if !clockwise_picture(object) => true,
        Some(LabelTurn::Upright) => false,
        _ => in_portal.is_some() || sliding_way(layout, object, part).is_some(),
    };
    let unsupported = if unsupported_turn {
        Some("rotation".to_owned())
    } else if options != 0 {
        Some(format!("object options {options:#x}"))
    } else if object.has_undecodable_calcs() {
        Some("calculations OpenMaker cannot read".to_owned())
    } else if hide != object.calcs.hide.is_some() {
        Some("inconsistent hide condition and flags".to_owned())
    } else if object.calcs.label.is_some() {
        Some("a label calculation".to_owned())
    } else if !object.calcs.conditions.is_empty()
        && !matches!(
            object.kind(),
            ObjectKind::Text | ObjectKind::Field | ObjectKind::Button
        )
    {
        Some("conditional formatting".to_owned())
    } else {
        None
    };
    if let Some(what) = unsupported {
        return Err(ReportError::unsupported(format!(
            "Unsupported report object or calculation: {} ({:?}), {what}",
            object.id,
            object.kind()
        )));
    }
    // A button prints as Browse draws it: its frame, its icon and its
    // label. Contents, or a field this version does not decode, could
    // change that appearance; so could a group's undecoded field.
    match object.kind() {
        ObjectKind::Button => match &object.button {
            // Display type 1, "Image only", prints its icon alone and
            // centered; 2 to 5 above, below, left or right of the label, as
            // Browse places them ([`label_and_icon`], layout-model.md 5.6.1).
            // Browse places any other type's icon at the left; no file has
            // shown one.
            Some(button) if button.library_key != 0 && !(1..=5).contains(&button.display_type) => {
                return Err(ReportError::unsupported(format!(
                    "Report button {} places its icon by display type {}; only display types 1 \
                     to 5 print",
                    object.id, button.display_type
                )))
            }
            Some(button) if button.other.is_empty() && object.children.is_empty() => {}
            _ => {
                return Err(ReportError::unsupported(format!(
                    "Unsupported report button options: {}",
                    object.id
                )))
            }
        },
        ObjectKind::Group if object.group.as_ref().is_none_or(|g| !g.other.is_empty()) => {
            return Err(ReportError::unsupported(format!(
                "Unsupported report group options: {}",
                object.id
            )))
        }
        ObjectKind::Group => {}
        ObjectKind::TabControl
            if object
                .tab
                .as_ref()
                .is_none_or(|tab| !tab.other.is_empty() || tab.tab_height < 1) =>
        {
            return Err(ReportError::unsupported(format!(
                "Unsupported report tab control options: {}",
                object.id
            )))
        }
        ObjectKind::TabPanel
            if object
                .tab_panel
                .as_ref()
                .is_none_or(|panel| !panel.other.is_empty() || panel.tab_width < 1) =>
        {
            return Err(ReportError::unsupported(format!(
                "Unsupported report tab panel options: {}",
                object.id
            )))
        }
        ObjectKind::Portal => match &object.portal {
            // A portal of the layout's own table shows the found set, which
            // a report's record does not read.
            Some(portal)
                if portal.other.is_empty()
                    && portal.num_rows.is_finite()
                    && portal.num_rows >= 1.0
                    && om_layout::occurrence_id(portal.table_alias_key).is_some_and(
                        |related| {
                            Some(related)
                                != (layout.def.as_ref())
                                    .and_then(|d| om_layout::occurrence_id(d.table_alias_key))
                        },
                    ) =>
            {
                portal_sort(object)?;
            }
            _ => {
                return Err(ReportError::unsupported(format!(
                    "Unsupported report portal options: {}",
                    object.id
                )))
            }
        },
        _ => {}
    }
    // Browse paints only the library key's image and, like it, leaves
    // pictFormat to the stream's own signature. A mix color or undecoded
    // option might change the picture's appearance.
    if object.kind() == ObjectKind::Graphic
        && object
            .graphic
            .as_ref()
            .is_none_or(|g| g.library_key == 0 || g.mix_color != 0 || !g.other.is_empty())
    {
        return Err(ReportError::unsupported(format!(
            "Unsupported report picture options: {}",
            object.id
        )));
    }
    if matches!(object.kind(), ObjectKind::Text | ObjectKind::Button) {
        merged_refusal(object)?;
    }
    // Both painters use f32. A clipped object's full size still has to
    // be representable, even when only a sliver falls inside the row.
    // An object may extend below the part that holds its top: Pro printed
    // such labels (layout-model.md 4.3), and the page decides how
    // ([`prepare_page`]).
    if [
        rect.top,
        rect.left,
        rect.bottom,
        rect.right,
        rect.width(),
        rect.height(),
    ]
    .iter()
    .any(|&n| !(n as f32).is_finite())
        || rect.width() < 0.0
        || rect.height() < 0.0
        || (in_portal.is_none() && rect.left < 0.0)
    {
        return Err(ReportError::unsupported(
            "A report object crosses its page bounds",
        ));
    }
    if let Some((portal, portal_rect, _)) = in_portal {
        let outside = || {
            ReportError::unsupported(format!(
                "Report object {} is outside its portal's first row",
                object.id
            ))
        };
        let rows = portal_geometry(layout, portal, portal_rect).ok_or_else(outside)?;
        // Both the child and the row get the same border inset.
        let right = portal_rect.left + rows.viewport.width();
        let bottom = portal_rect.top + rows.row_height.min(rows.viewport.height());
        let width = rect.right.min(right) - rect.left.max(portal_rect.left);
        let height = rect.bottom.min(bottom) - rect.top.max(portal_rect.top);
        // A saved label or field can sit farther down inside the portal.
        // Pro left it out at one row pitch (layout-model.md 5.3.2).
        if matches!(object.kind(), ObjectKind::Text | ObjectKind::Field)
            && object.children.is_empty()
            && width > 0.0
            && rect.height() > 0.0
            && rect.top >= bottom
            && rect.bottom <= portal_rect.bottom
        {
            // A child can extend sideways beyond the portal. It might
            // still hold back objects that slide in the enclosing part.
            omitted_portal_parts.insert(part);
            return Ok(None);
        }
        // An edge contact counts for a line's stroke or an object with
        // zero extent on that axis.
        let intersects = |overlap: f64, extent: f64| {
            overlap > 0.0
                || (overlap == 0.0 && (extent == 0.0 || object.kind() == ObjectKind::Line))
        };
        if !intersects(width, rect.width()) || !intersects(height, rect.height()) {
            return Err(outside());
        }
    }
    Ok(Some((object, rect, part)))
}

/// The slide-up bits a report object may carry ([`sliding`]).
const SLIDE_UP_FLAGS: u64 = sliding::UP | sliding::RESIZE_PART | sliding::DIRECTLY_ABOVE;
/// `kLocked` (layout-model.md 5.2.1) prevents edits in Layout mode.
/// Like tab order, it has no effect on the printed object.
const LAYOUT_LOCK: u64 = 0x2;
/// `kTabOrderOmit` (layout-model.md 5.2.1, read by
/// `LayoutObject::GetTabOrderOmitted`): the object is left out of the tab
/// order, which nothing printed shows.
const TAB_ORDER_OMIT: u64 = 0x8;
/// Pro saves `kSelected` on the selected layout object (layout-model.md
/// 5.2.1, 10.5). Selection belongs to Layout mode.
const SELECTED: u64 = 0x0040_0000;
/// `kLineStartLeft` and `kLineStartTop`: the corner a line starts at
/// (layout-model.md 5.3.1), drawn as Browse draws it. On other objects
/// the same bits are the undecoded table-view options, which refuse.
const LINE_START: u64 = 0x1000 | 0x2000;

/// A stale sort order does not enable sorting (layout-model.md 5.3.2).
/// Check the saved order before reading any rows, even for an empty portal.
/// The record source checks the key's occurrence against the relationship
/// graph, which isn't available when walking the layout.
pub(crate) fn portal_sort(
    object: &LayoutObject,
) -> Result<Option<om_data::specs::SortSpec>, ReportError> {
    let unsupported = || {
        ReportError::unsupported(format!(
            "Report portal {} has an unsupported sort order or filter",
            object.id
        ))
    };
    let portal = object.portal.as_ref().ok_or_else(unsupported)?;
    if portal.flags & 0x80 != 0 || object.calcs.portal_filter.is_some() {
        return Err(unsupported());
    }
    if portal.flags & 0x8 == 0 {
        return Ok(None);
    }
    let bytes = object
        .calcs
        .portal_sort
        .as_deref()
        .ok_or_else(unsupported)?;
    // Check the field count before the decoder reserves its entry array.
    if bytes.get(2..4) != Some(&[0, 1]) {
        return Err(unsupported());
    }
    let sort = om_data::specs::SortSpec::decode(bytes).ok_or_else(unsupported)?;
    let [key] = sort.fields.as_slice() else {
        return Err(unsupported());
    };
    if key.field.repetition != 1
        || key.summary.is_some()
        || key.value_list.is_some()
        || key.locale != 0
        || sort.encode() != bytes
    {
        return Err(unsupported());
    }
    Ok(Some(sort))
}

/// Check access for the entire relationship before taking the portal's
/// visible slice. A disconnected sort key keeps the rows in that order.
/// The shared sorter treats absent fields and unstored calculations as
/// empty keys. A report must not print a different set of rows that way.
pub(crate) fn sorted_portal_rows(
    file: &om_data::host::FileCalc<'_>,
    parent: u64,
    occurrence: u64,
    records: &[u64],
    sort: &om_data::specs::SortSpec,
) -> Result<Vec<u64>, ReportError> {
    let failed =
        || ReportError::unsupported("A report portal's sort field or records could not be read");
    let rows = file.schema.table_of(occurrence).ok_or_else(failed)?;
    let key = sort.fields.first().ok_or_else(failed)?;
    let target = key.field.occurrence.unwrap_or(occurrence);
    let table = file.schema.table_of(target).ok_or_else(failed)?;
    let field = table.fields.get(&key.field.field).ok_or_else(failed)?;
    let unrelated = target != occurrence;
    if unrelated && !crate::calc::disconnected_portal_sort(file.schema, parent, occurrence, sort) {
        return Err(ReportError::unsupported(
            "Unsupported sort on another occurrence in a report portal",
        ));
    }
    let hidden = match file.schema.table_context(table.id) {
        None => file
            .schema
            .authenticated_account
            .set_access
            .as_ref()
            .is_some_and(|access| access.hides_field_id(table.id, field.id)),
        Some(source) => source
            .account_info
            .set_access
            .as_ref()
            .is_some_and(|access| {
                access.hides_field_id(source.file_id(table.id), source.file_id(field.id))
            }),
    };
    if field.class != om_data::host::FieldClass::Data
        || field.global
        || field.value_type == om_data::calc::ValueType::Container
        || hidden
    {
        return Err(failed());
    }
    if records.len() as u64 > MAX_GROUPED_RECORDS {
        return Err(ReportError::unsupported(format!(
            "Sorted report portals support at most {MAX_GROUPED_RECORDS} related records"
        )));
    }
    file.source.prefetch_records(rows.id, records);
    let mut visible = Vec::with_capacity(records.len());
    for &id in records {
        let data = file
            .source
            .record(rows.id, id)
            .map_err(|_| failed())?
            .ok_or_else(failed)?;
        if data.no_access {
            continue;
        }
        if !unrelated && data.unavailable(field.id) {
            return Err(failed());
        }
        visible.push(id);
    }
    if unrelated {
        return Ok(visible);
    }
    om_data::host::sort_records(
        file.source,
        file.schema,
        occurrence,
        visible,
        sort,
        &file.cx(),
    )
    .map_err(|_| failed())
}

/// A web viewer (an external object with web viewer options); charts and
/// plug-in objects are external objects too, and stay refused.
fn is_web_viewer(object: &LayoutObject) -> bool {
    object.kind() == ObjectKind::External && object.web_viewer().is_some()
}

/// What prints over a web viewer: OpenMaker does not print web pages, so
/// the page says so instead of leaving a blank box (#278).
pub(crate) const WEB_VIEWER_CAPTION: &str = "Web viewer: OpenMaker does not print web pages.";

/// The caption plate over web viewer `bounds`, as Browse labels a viewer it
/// shows no page in (`document::paint_web_viewer_note`): 12 point caption
/// text centered on a light plate with a hairline border, 6 by 3 points of
/// padding, 4 points above the viewer's bottom edge. It is centered on the
/// part of the viewer within the printable width, so a viewer that crosses
/// the page edge still shows it.
fn web_viewer_caption(
    object: &LayoutObject,
    bounds: &Rect,
    paper: &PageSize,
) -> Result<ReportObject, ReportError> {
    const MARGIN: f64 = 4.0;
    let shade = |c: egui::Color32| Color {
        red: f32::from(c.r()) / 255.0,
        green: f32::from(c.g()) / 255.0,
        blue: f32::from(c.b()) / 255.0,
        alpha: 1.0,
    };
    let style = ResolvedStyle {
        background: Some(shade(crate::theme::MENU_FILL)),
        color: Some(shade(crate::theme::CAPTION)),
        font_size: Some(12.0),
        text_align: Some(2),
        padding: [Some(3.0), Some(6.0), Some(3.0), Some(6.0)],
        border_width: [Some(1.0); 4],
        border_color: [Some(shade(crate::theme::HAIRLINE)); 4],
        ..Default::default()
    };
    let (left, right) = (
        bounds.left.max(paper.margins.left),
        bounds
            .right
            .min(paper.margins.left + paper.printable_width()),
    );
    let too_small = |_| {
        ReportError::unsupported(format!(
            "Report web viewer {} is too small for its caption",
            object.id
        ))
    };
    let room = Rect {
        left: left + MARGIN,
        right: right - MARGIN,
        top: bounds.top + MARGIN,
        bottom: bounds.bottom - MARGIN,
        ..Default::default()
    };
    let (lines, height) = prepare_text(WEB_VIEWER_CAPTION, &room, &style).map_err(too_small)?;
    let pad = 2.0 * style.padding[1].unwrap_or(0.0);
    let width = lines
        .iter()
        .map(|line| line.glyphs.iter().map(|g| g.1).sum::<f64>())
        .fold(0.0, f64::max)
        + pad;
    let center = (left + right) / 2.0;
    let bottom = (bounds.bottom - MARGIN).max((bounds.top + bounds.bottom + height) / 2.0);
    let plate = Rect {
        left: center - width / 2.0,
        right: center + width / 2.0,
        top: bottom - height,
        bottom,
        ..Default::default()
    };
    let text = prepare_text(WEB_VIEWER_CAPTION, &plate, &style)
        .map_err(too_small)?
        .0;
    Ok(ReportObject {
        kind: ObjectKind::Rectangle,
        bounds: plate,
        turn: LabelTurn::Upright,
        row_clip: None,
        style,
        text,
        picture: None,
        placed: None,
        file_icon: None,
        checks: Vec::new(),
        radius: 2.0,
        icon: None,
        line: None,
        images: Vec::new(),
    })
}

/// The flags a report accepts on an object of this kind. Other bits
/// refuse the report, including a line's start bits on any other object.
fn printed_flags(kind: ObjectKind) -> u64 {
    let specific = match kind {
        ObjectKind::Line => LINE_START,
        ObjectKind::Text | ObjectKind::Field => 0x4 | 0x100,
        _ => 0,
    };
    0xf000_0000
        | 0x0002_4001
        | LAYOUT_LOCK
        | SELECTED
        | TAB_ORDER_OMIT
        | SLIDE_UP_FLAGS
        | sliding::LEFT
        | specific
}

/// Vertical flags that can leave placement to the text style.
fn alignment_flags(layout: &Layout, object: &LayoutObject) -> u64 {
    const CENTER: u64 = 0x0100_0000;
    const BOTTOM: u64 = 0x0200_0000;
    let vertical = object.flags & (CENTER | BOTTOM);
    if !matches!(vertical, CENTER | BOTTOM) {
        return 0;
    }
    // In a label or edit box Pro uses property 611, defaulting to top
    // even with a center or bottom flag (layout-model.md 5.2.1).
    let alignment = |conditions: &[usize]| {
        crate::document::text_style(layout, object, conditions, 1).vertical_align
    };
    let normal = alignment(&[]);
    match object.kind() {
        ObjectKind::Text => {}
        ObjectKind::Field
            if object
                .field_obj
                .as_ref()
                .is_some_and(|f| f.display_type == 0) => {}
        ObjectKind::Field if normal == Some((vertical >> 24) as i32) => {}
        _ => return 0,
    }
    // A malformed property is not a missing style. A conditional
    // change of alignment has not been measured either.
    if !matches!(normal, None | Some(0..=2))
        || (normal.is_none()
            && [1, 3]
                .iter()
                .any(|&c| layout.object_property(object, c, 1, 611).is_some()))
        || (0..object.calcs.conditions.len()).any(|i| alignment(&[i]) != normal)
    {
        return 0;
    }
    vertical
}

/// Tolerance, in points, for touching edges of sliding objects.
const SLIDE_EPSILON: f64 = 0.01;

/// Empty merge lines might change the height of a sliding label.
fn plain_caption(object: &LayoutObject) -> bool {
    // Merge variables can be embedded in a literal run.
    let plain = |text: &str| !text.contains("<<") && !text.contains("{{");
    object.kind() == ObjectKind::Text
        && object.text.as_deref().is_none_or(plain)
        && object
            .text_runs
            .iter()
            .all(|r| matches!(r, om_layout::TextRun::Literal(text) if plain(text)))
}

/// A shorter label to the left of a field. Limit the gaps and offsets to
/// the range probed in layout-model.md 5.8, not a native tolerance.
fn caption_row(a: &LayoutObject, ra: &Rect, b: &LayoutObject, rb: &Rect) -> bool {
    let (label, left, field, right) = match (a.kind(), b.kind()) {
        (ObjectKind::Text, ObjectKind::Field) => (a, ra, b, rb),
        (ObjectKind::Field, ObjectKind::Text) => (b, rb, a, ra),
        _ => return false,
    };
    (0.0..=5.0).contains(&(left.top - right.top))
        && left.bottom < right.bottom
        && left.left < right.left
        && (-10.0..=9.0).contains(&(left.right - right.left))
        && left.right < right.right
        && label
            .slide_up()
            .is_some_and(|s| s.resize_part && !s.directly_above)
        && label.slide_up() == field.slide_up()
        && plain_caption(label)
}

/// Parts that can shrink and whose objects can slide. Claris: "Headers,
/// footers, title headers, title footers, and top navigation and bottom
/// navigation parts never shrink or slide up."
fn slides_in(kind: PartKind) -> bool {
    matches!(
        kind,
        PartKind::Body
            | PartKind::LeadingGrandSummary
            | PartKind::TrailingGrandSummary
            | PartKind::LeadingSubSummary
            | PartKind::TrailingSubSummary
    )
}

/// `object`'s slide-up option where it takes effect, in `layout`'s part
/// `part`: none in a part that never slides ([`slides_in`]), where an
/// object set to slide up prints where it is placed, as one that does not.
fn slide_in_part(
    layout: &Layout,
    object: &LayoutObject,
    part: usize,
) -> Option<om_layout::SlideUp> {
    object
        .slide_up()
        .filter(|_| layout.parts.get(part).is_some_and(|p| slides_in(p.kind())))
}

/// The way `object` slides in `layout`'s part `part`, where it takes
/// effect: "up" ([`slide_in_part`]), "left" (sliding left, `0x20`, in a
/// part that slides, [`slides_in`]), or `None`.
fn sliding_way(layout: &Layout, object: &LayoutObject, part: usize) -> Option<&'static str> {
    if slide_in_part(layout, object, part).is_some() {
        Some("up")
    } else if object.flags & sliding::LEFT != 0
        && layout.parts.get(part).is_some_and(|p| slides_in(p.kind()))
    {
        Some("left")
    } else {
        None
    }
}

/// Whether a printed part's height depends on its record: an object there
/// slides up and also resizes its part. Such a report is measured record by
/// record before it is paginated; sliding alone moves objects within parts
/// of fixed height and needs no plan-time content.
pub(crate) fn resizes_parts(layout: &Layout) -> bool {
    layout.objects.objects.iter().any(|object| {
        !hidden_when_printing(layout, object)
            && object.slide_up().is_some_and(|slide| slide.resize_part)
            && layout.absolute_bounds(object.id).is_some_and(|rect| {
                layout
                    .parts
                    .iter()
                    .find(|p| rect.top >= p.top && rect.top < p.bottom())
                    .is_some_and(|p| slides_in(p.kind()))
            })
    })
}

/// Whether `object` or a container it is in is set to Hide when printing,
/// so that it never prints ([`report_object`]). Containers are followed at
/// most as many levels as the layout has objects, so a cycle ends.
fn hidden_when_printing(layout: &Layout, object: &LayoutObject) -> bool {
    let mut at = Some(object);
    for _ in 0..=layout.objects.objects.len() {
        let Some(object) = at else {
            return false;
        };
        if object.flags & sliding::NON_PRINTING != 0 {
            return true;
        }
        at = object.parent.and_then(|id| layout.objects.get(id));
    }
    false
}

/// In a sub-summary part, a summary field reads its group: the summary and
/// break field as `GetSummary` takes them. `None` for any other field, or
/// outside sub-summary parts. Summaries of another occurrence (a related
/// set) or a later repetition are refused there rather than approximated.
pub(crate) fn group_summary(
    def: &om_data::host::FieldDef,
    field: om_data::runtime::FieldRef,
    origin: u64,
    group: Option<BreakField>,
) -> Result<Option<(om_data::calc::eval::FieldId, om_data::calc::eval::FieldId)>, ReportError> {
    use om_data::calc::eval::FieldId;
    let Some(by) = group.filter(|_| def.summary.is_some()) else {
        return Ok(None);
    };
    if field.occurrence != origin || field.repetition != 1 {
        return Err(ReportError::unsupported(
            "Sub-summary parts support summary fields of the layout's own table occurrence only",
        ));
    }
    Ok(Some((
        FieldId {
            occurrence: field.occurrence,
            field: field.field,
        },
        FieldId {
            occurrence: by.occurrence,
            field: by.field,
        },
    )))
}

/// The fields `object` shows itself: a field object's field (repetition
/// `u32::MAX` when it shows several) and the fields its merge fields name,
/// unqualified names in `origin`. Names the schema lacks are left out.
pub(crate) fn shown_fields(
    object: &LayoutObject,
    schema: &om_data::host::CalcSchema,
    origin: u64,
) -> Vec<om_data::runtime::FieldRef> {
    use om_data::formula::Names;
    use om_data::runtime::FieldRef;
    use om_layout::TextRun;
    let mut shown = Vec::new();
    if let Some(field) = object
        .field_obj
        .as_ref()
        .filter(|_| object.kind() == ObjectKind::Field)
    {
        let spec = field.field_spec.as_ref();
        if let Some((occurrence, id)) = spec
            .and_then(|spec| Some((om_layout::occurrence_id(spec.table_key)?, spec.field_id()?)))
        {
            let repetition = if field.shows_multiple_repetitions() {
                // Its later repetitions show too.
                u32::MAX
            } else {
                spec.and_then(|spec| u32::try_from(spec.repetition.max(1)).ok())
                    .unwrap_or(u32::MAX)
            };
            shown.push(FieldRef {
                occurrence,
                field: id,
                repetition,
            });
        }
    }
    let names = schema.names();
    for run in &object.text_runs {
        let TextRun::MergeField(name) = run else {
            continue;
        };
        let (occurrence, name) = match name.split_once("::") {
            Some((to, name)) => match names.find_occurrence(to) {
                Some(occurrence) => (occurrence, name),
                None => continue,
            },
            None => (origin, name.as_str()),
        };
        let reference = match names.find_field(occurrence, name) {
            Some(field) => Some((field, 1)),
            None => name
                .strip_suffix(']')
                .and_then(|name| name.rsplit_once('['))
                .and_then(|(name, repetition)| {
                    Some((
                        names.find_field(occurrence, name)?,
                        repetition.parse::<u32>().ok().filter(|r| *r > 0)?,
                    ))
                }),
        };
        if let Some((field, repetition)) = reference {
            shown.push(FieldRef {
                occurrence,
                field,
                repetition,
            });
        }
    }
    shown
}

/// Why Browse List view cannot show sub-summary part `part` with its
/// group's values, or `None`. Every summary field the part shows, as a
/// field or a merge field ([`shown_fields`]), must be one [`group_summary`]
/// reads for the group. Such an object may not have layout calculations:
/// their `Self` would read the found set's value, not the group's. Objects
/// in portal rows keep their own related context and are not checked;
/// popovers do not show in a sub-summary band.
pub(crate) fn band_refusal(
    layout: &Layout,
    part: &Part,
    schema: &om_data::host::CalcSchema,
    origin: u64,
) -> Option<String> {
    let group = match part.break_field() {
        Ok(Some(field)) => field,
        Ok(None) => return Some("A sub-summary part has no break field".into()),
        Err(error) => return Some(error),
    };
    let mut pending: Vec<u64> = layout
        .objects
        .objects
        .iter()
        .filter(|object| {
            object.parent.is_none()
                && object
                    .bounds
                    .as_ref()
                    .is_some_and(|b| b.top >= part.top && b.top < part.bottom())
        })
        .map(|object| object.id)
        .collect();
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(object) = layout.objects.get(id) else {
            continue;
        };
        if matches!(object.kind(), ObjectKind::Portal | ObjectKind::Popover) {
            continue;
        }
        for field in shown_fields(object, schema, origin) {
            let Some(def) = schema
                .field(field.occurrence, field.field)
                .filter(|def| def.summary.is_some())
            else {
                continue;
            };
            if let Err(error) = group_summary(def, field, origin, Some(group)) {
                return Some(error.message);
            }
            let calcs = &object.calcs;
            if calcs.hide.is_some()
                || calcs.label.is_some()
                || calcs.tooltip.is_some()
                || calcs.placeholder.is_some()
                || calcs.active_segment.is_some()
                || !calcs.conditions.is_empty()
                || object.has_undecodable_calcs()
            {
                return Some(
                    "Summary fields with layout calculations in sub-summary parts are unsupported"
                        .into(),
                );
            }
        }
        pending.extend(object.children.iter().copied());
    }
    None
}

/// One printed part instance: its objects in stacking order, and its
/// printed height.
struct LaidOutPart {
    objects: Vec<LaidOutObject>,
    height: f64,
}

/// One printed object of a [`LaidOutPart`].
struct LaidOutObject {
    /// Index into the part's objects.
    index: usize,
    /// Page bounds.
    bounds: Rect,
    row_clip: Option<Rect>,
    text: Vec<TextLine>,
    /// The conditional formats that hold for it.
    conditions: Vec<usize>,
    /// A button's icon square ([`label_and_icon`]).
    icon: Option<Rect>,
    /// A portal row's background or a tab: drawn as a rectangle of this
    /// style, with `text`, instead of the object `index` names.
    fill: Option<(ResolvedStyle, f64)>,
    checks: Vec<checkbox::Mark>,
    /// A container field's data.
    container: Option<Arc<om_data::calc::eval::StoredContainer>>,
}

/// A part's objects in stacking order, with what their geometry and slide
/// options decide before any content: computed once per part, not per
/// record.
struct PartObjects<'s, 'a> {
    objects: Vec<&'s SourceObject<'a>>,
    /// Part-relative bounds.
    rects: Vec<Rect>,
    /// Top to bottom; ties keep stacking order, so a zero-height line at a
    /// field's top edge is above it.
    order: Vec<usize>,
    /// For each sliding object, the nearest objects above it that it slides
    /// against: all objects above, or only those directly above
    /// (horizontally overlapping), without any that another of them
    /// separates from it.
    nearest: Vec<Vec<usize>>,
    /// For each sliding object, every object above it that horizontally
    /// overlaps it: it never rises over one of them.
    colliders: Vec<Vec<usize>>,
    /// The lowest objects that resize the part, represented by the
    /// lower row for a pair of overlapping repetition rows.
    resizers: Vec<usize>,
    /// For each object in a portal's rows, the portal's index.
    in_portal: Vec<Option<usize>>,
    /// Each object's slide-up option where it takes effect: none in a part
    /// that never slides ([`slide_in_part`]).
    slides: Vec<Option<om_layout::SlideUp>>,
    /// Use the same overflow rule while measuring and drawing each field.
    overflow: Vec<Overflow>,
    /// Whether each object slides left ([`sliding_way`]).
    left: Vec<bool>,
    /// Left to right; ties keep stacking order.
    left_order: Vec<usize>,
    /// For each object sliding left, the nearest objects on its left on
    /// the same line (vertically overlapping it), without any that another
    /// of them separates from it: it moves by the least they moved and
    /// narrowed.
    left_nearest: Vec<Vec<usize>>,
    /// For each object sliding left, every object on its left on the same
    /// line: it never moves over one of them.
    left_colliders: Vec<Vec<usize>>,
}

fn part_objects<'s, 'a>(
    objects: &'s [SourceObject<'a>],
    index: usize,
    part: &Part,
) -> PartObjects<'s, 'a> {
    let objects: Vec<_> = objects.iter().filter(|(_, _, p)| *p == index).collect();
    let slides: Vec<_> = (objects.iter())
        .map(|(object, _, _)| object.slide_up().filter(|_| slides_in(part.kind())))
        .collect();
    let overflow = objects
        .iter()
        .enumerate()
        .map(|(i, (o, r, _))| {
            let captioned = slides[i].is_some()
                && o.kind() == ObjectKind::Field
                && objects
                    .iter()
                    .any(|(other, bounds, _)| caption_row(o, r, other, bounds));
            overflow_of(o, slides[i].is_some() && !captioned)
        })
        .collect();
    let rects: Vec<Rect> = objects
        .iter()
        .map(|(_, r, _)| Rect {
            top: r.top - part.top,
            bottom: r.bottom - part.top,
            left: r.left,
            right: r.right,
            ..Default::default()
        })
        .collect();
    let mut order: Vec<usize> = (0..rects.len()).collect();
    order.sort_by(|&a, &b| {
        let (ra, rb) = (&rects[a], &rects[b]);
        ra.top
            .total_cmp(&rb.top)
            .then(ra.bottom.total_cmp(&rb.bottom))
            .then(a.cmp(&b))
    });
    let mut rank = vec![0; rects.len()];
    for (position, &i) in order.iter().enumerate() {
        rank[i] = position;
    }
    // The same order determines which rows move a follower and which
    // resize the part. The small overlap does not make two rows peers.
    let above = |a: usize, b: usize| {
        rank[a] < rank[b]
            && (rects[a].bottom <= rects[b].top + SLIDE_EPSILON
                || stacked_rows(objects[a].0, &rects[a], objects[b].0, &rects[b]))
    };
    let overlaps = |a: usize, b: usize| {
        rects[a].left < rects[b].right - SLIDE_EPSILON
            && rects[b].left < rects[a].right - SLIDE_EPSILON
    };
    let mut nearest = vec![Vec::new(); rects.len()];
    let mut colliders = vec![Vec::new(); rects.len()];
    for o in 0..objects.len() {
        let Some(slide) = slides[o] else {
            continue;
        };
        let candidates: Vec<usize> = (0..rects.len())
            .filter(|&c| above(c, o) && (!slide.directly_above || overlaps(c, o)))
            .collect();
        nearest[o] = candidates
            .iter()
            .copied()
            .filter(|&c| !candidates.iter().any(|&b| b != c && above(c, b)))
            .collect();
        colliders[o] = (0..rects.len())
            .filter(|&c| above(c, o) && overlaps(c, o))
            .collect();
    }
    let resizing: Vec<usize> = (0..rects.len())
        .filter(|&i| slides[i].is_some_and(|s| s.resize_part))
        .collect();
    let resizers = resizing
        .iter()
        .copied()
        .filter(|&r| !resizing.iter().any(|&b| b != r && above(r, b)))
        .map(|r| {
            // With a fixed lower row, FileMaker kept the full body
            // height even with spare room below the pair (layout-model.md
            // 5.4). Its zero rise and shrink count only for part height.
            if repeated_field(objects[r].0).is_none() {
                return r;
            }
            (0..rects.len())
                .find(|&b| {
                    slides[b].is_none()
                        && stacked_rows(objects[r].0, &rects[r], objects[b].0, &rects[b])
                })
                .unwrap_or(r)
        })
        .collect();
    let in_portal = (objects.iter())
        .map(|(object, _, _)| {
            let parent = object.parent?;
            (objects.iter()).position(|(o, _, _)| o.id == parent && o.kind() == ObjectKind::Portal)
        })
        .collect();
    // Sliding left, as sliding up across: an object moves against the
    // objects on its left on the same line.
    let left: Vec<bool> = (objects.iter())
        .map(|(object, _, _)| object.flags & sliding::LEFT != 0 && slides_in(part.kind()))
        .collect();
    let mut left_order: Vec<usize> = (0..rects.len()).collect();
    left_order.sort_by(|&a, &b| {
        let (ra, rb) = (&rects[a], &rects[b]);
        ra.left
            .total_cmp(&rb.left)
            .then(ra.right.total_cmp(&rb.right))
            .then(a.cmp(&b))
    });
    let mut left_rank = vec![0; rects.len()];
    for (position, &i) in left_order.iter().enumerate() {
        left_rank[i] = position;
    }
    // `a` is wholly on `b`'s left, earlier in the order, on its line.
    let beside = |a: usize, b: usize| {
        left_rank[a] < left_rank[b]
            && rects[a].right <= rects[b].left + SLIDE_EPSILON
            && rects[a].top < rects[b].bottom - SLIDE_EPSILON
            && rects[b].top < rects[a].bottom - SLIDE_EPSILON
    };
    let mut left_nearest = vec![Vec::new(); rects.len()];
    let mut left_colliders = vec![Vec::new(); rects.len()];
    for o in (0..rects.len()).filter(|&o| left[o]) {
        let candidates: Vec<usize> = (0..rects.len()).filter(|&c| beside(c, o)).collect();
        left_nearest[o] = candidates
            .iter()
            .copied()
            // Separated by another such object further right; ties go by
            // the order, so two at the same place do not cancel out.
            .filter(|&c| {
                !candidates.iter().any(|&b| {
                    left_rank[c] < left_rank[b] && rects[c].right <= rects[b].left + SLIDE_EPSILON
                })
            })
            .collect();
        left_colliders[o] = candidates;
    }
    PartObjects {
        objects,
        rects,
        order,
        nearest,
        colliders,
        resizers,
        in_portal,
        slides,
        overflow,
        left,
        left_order,
        left_nearest,
        left_colliders,
    }
}

/// Why a report refuses `object`'s merge variables or layout symbols, if
/// it does. The rest print as Browse shows them: `{{PageNumber}}` the
/// page's number ([`numbered`]), and the others through the content's
/// [`Piece::Literal`].
///
/// - A symbol Browse keeps as written refuses, `{{PageCount}}` among them:
///   FileMaker shows a `Get` function's result for other names (Claris,
///   "Inserting the date, page number, or other variable"), and what it
///   prints for the page count is unmeasured.
/// - So does a `<<$...>>` Browse keeps as written: Set Variable accepts a
///   name with a space (script-runtime.md 13.6), which a merge variable
///   may then name.
/// - So does a merge variable, a layout calculation or a symbol other than
///   the page number in an object whose data format presents numbers,
///   dates or times: FileMaker formats merge fields with it
///   (data-format.md), but whether it formats these too is unmeasured, and
///   Browse formats only a symbol's or calculation's date or time result.
fn merged_refusal(object: &LayoutObject) -> Result<(), ReportError> {
    use om_data::host::layout::{merged, Merged};
    let formats = object.data_format.as_ref().is_some_and(|format| {
        let number = &format.number;
        (!number.as_entered() && (number.boolean() || !number.general()))
            || format.date.format() != 0
            || !format.time.as_entered()
    });
    for piece in symbol_texts(object).flat_map(|text| merged(text)) {
        match piece {
            Merged::Kept(_) => {
                return Err(ReportError::unsupported(
                    "Layout merge symbols other than {{PageNumber}}, {{RecordNumber}}, \
                     {{CurrentDate}}, {{CurrentTime}}, {{UserName}} and {{AccountName}} are unsupported",
                ))
            }
            Merged::KeptVariable(_) => {
                return Err(ReportError::unsupported(format!(
                    "Report object {} holds a <<$...>> OpenMaker does not read as a merge \
                     variable; how FileMaker reads it is unmeasured",
                    object.id
                )))
            }
            Merged::Symbol("PageNumber") => {}
            _ if formats => {
                return Err(ReportError::unsupported(format!(
                    "Report object {} formats numbers, dates or times and holds a merge \
                     variable, layout symbol or layout calculation; whether FileMaker \
                     formats them is unmeasured",
                    object.id
                )))
            }
            _ => {}
        }
    }
    Ok(())
}

/// `text` with each `{{PageNumber}}` (in any case, or by its selector's
/// number, as Browse reads layout symbols,
/// `om_data::host::layout::merge_text`) replaced by page `page`'s number
/// (from 0): what FileMaker Pro 26.0.3 wrote on page *n* of Save Records
/// as PDF (calc-functions.md, O4). The rest is kept as written, for the
/// content to fill in as Browse does: other symbols, merge variables (a
/// symbol inside one is the variable's text), and an unclosed `{{`.
fn numbered(text: &str, page: usize) -> String {
    om_data::host::layout::replace_symbols(text, |name| {
        (name == "PageNumber").then(|| (page + 1).to_string())
    })
}

/// The texts a text object's or button's layout symbols are read from, as
/// Browse and the report's content read them: a merge text's literal runs,
/// each on its own (a symbol never spans a merged field), or else its label.
fn symbol_texts(object: &LayoutObject) -> Box<dyn Iterator<Item = &String> + '_> {
    use om_layout::TextRun;
    if object.text_runs.is_empty() {
        Box::new(object.text.iter())
    } else {
        Box::new(object.text_runs.iter().filter_map(|run| match run {
            TextRun::Literal(literal) => Some(literal),
            _ => None,
        }))
    }
}

/// `label` with each whole `{{PageNumber}}` (any case, or `{{1015}}`) replaced by page
/// `page`'s number (from 0): a merge text's label beside the runs its
/// symbols are read from ([`symbol_texts`]), for content that reads the
/// label. Its merged fields are written in it, so only whole symbols are
/// numbered, never one paired across a field, and a field's placeholder
/// (`<<Name>>`) is kept as written, whatever its name holds.
fn numbered_label(label: &str, page: usize) -> String {
    use om_data::host::layout::{merged, Merged};
    let mut out = String::with_capacity(label.len());
    let mut at = 0;
    // The next of each token from `at`, kept until it is passed, so the
    // label is read once whatever it repeats.
    let (mut field, mut symbol, mut field_end) = (None, None, None);
    let next = |found: &mut Option<Option<usize>>, token: &str, at: usize| {
        if found.is_none_or(|next| next.is_some_and(|i| i < at)) {
            *found = Some(label[at..].find(token).map(|i| i + at));
        }
        found.flatten()
    };
    loop {
        let fields = next(&mut field, "<<", at);
        let Some(start) = [fields, next(&mut symbol, "{{", at)]
            .into_iter()
            .flatten()
            .min()
        else {
            break;
        };
        out.push_str(&label[at..start]);
        // A merged field's placeholder is its name, kept as written.
        if fields == Some(start) {
            at = next(&mut field_end, ">>", start + 2).map_or(start + 2, |end| end + 2);
            out.push_str(&label[start..at]);
            continue;
        }
        // A whole page symbol, by name or by number, as runs are numbered
        // ([`numbered`]). Its inside is a dozen characters at most, so
        // only the next few are read for its `}}`.
        let tail = &label[start..];
        let near = &tail.as_bytes()[2..tail.len().min(18)];
        let whole = (near.windows(2).position(|pair| pair == b"}}")).map(|i| &tail[..i + 4]);
        match whole.filter(|symbol| merged(symbol).eq([Merged::Symbol("PageNumber")])) {
            Some(symbol) => {
                out.push_str(&(page + 1).to_string());
                at = start + symbol.len();
            }
            None => {
                out.push_str("{{");
                at = start + 2;
            }
        }
    }
    out.push_str(&label[at..]);
    out
}

/// `object` as page `page` (from 0) prints it: a text object's or a
/// button's `{{PageNumber}}` numbered where its symbols are read
/// ([`symbol_texts`], [`numbered`]), and a merge text's label too
/// ([`numbered_label`]), so every source reads it as plain text and no
/// field's value is touched; borrowed when it has none.
fn on_page(object: &LayoutObject, page: usize) -> std::borrow::Cow<'_, LayoutObject> {
    use om_layout::TextRun;
    if !matches!(object.kind(), ObjectKind::Text | ObjectKind::Button)
        || !symbol_texts(object).any(|text| text.contains("{{"))
    {
        return std::borrow::Cow::Borrowed(object);
    }
    let mut object = object.clone();
    let number = |text: &mut String| *text = numbered(text, page);
    if object.text_runs.is_empty() {
        if let Some(text) = object.text.as_mut() {
            number(text);
        }
    } else if let Some(text) = object.text.as_mut() {
        // The label the runs spell (each merged field as `<<name>>`) is
        // numbered as they are, run by run; one they do not spell is
        // numbered by whole symbols outside placeholders.
        let spelled = |numbered_runs: bool| {
            (object.text_runs.iter())
                .map(|run| match run {
                    TextRun::Literal(literal) if numbered_runs => numbered(literal, page),
                    TextRun::Literal(literal) => literal.clone(),
                    TextRun::MergeField(name) => format!("<<{name}>>"),
                })
                .collect::<String>()
        };
        *text = if spelled(false) == *text {
            spelled(true)
        } else {
            numbered_label(text, page)
        };
    }
    for run in &mut object.text_runs {
        if let TextRun::Literal(literal) = run {
            number(literal);
        }
    }
    std::borrow::Cow::Owned(object)
}

/// The width `value` needs in a box styled `style` on one line, including
/// side padding and room for the ink after alignment; zero for an empty value.
/// It is measured in an opaque copy of the style, so text of any colour
/// counts. A value that would take more than one line in `width`, the
/// field's own width, refuses: how FileMaker narrows (or does not narrow)
/// a field of several lines is unmeasured.
fn one_line_width(
    id: u64,
    value: &str,
    style: &ResolvedStyle,
    width: f64,
) -> Result<f64, ReportError> {
    if value.is_empty() {
        return Ok(0.0);
    }
    let mut opaque = style.clone();
    opaque.color = Some(Color {
        alpha: 1.0,
        ..Default::default()
    });
    let wide = Rect {
        right: 1.0e9,
        bottom: 1.0e9,
        ..Default::default()
    };
    let (lines, _, _) = prepare_text_in(value, &wide, &opaque, Overflow::Clip)?;
    let wraps = || {
        ReportError::unsupported(format!(
            "Report field {id} slides left with more than one line of text; \
             how a field of several lines narrows is unmeasured"
        ))
    };
    let [line] = lines.as_slice() else {
        return Err(wraps());
    };
    let face = line.face.face();
    let unit = line.size / f64::from(face.units_per_em()) * line.stretch.scale();
    let radius = line.stretch.stroke() / 2.0;
    let (mut advance, mut ink_left, mut ink_right) = (0.0f64, 0.0f64, 0.0f64);
    for (glyph, step, _) in &line.glyphs {
        if let Some(ink) = face.glyph_bounding_box(ttf_parser::GlyphId(*glyph)) {
            ink_left = ink_left.min(advance + f64::from(ink.x_min) * unit - radius);
            ink_right = ink_right.max(advance + f64::from(ink.x_max) * unit + radius);
        }
        advance += step;
    }
    let side_padding = style.padding[1].unwrap_or(0.0) + style.padding[3].unwrap_or(0.0);
    let unaligned = advance.max(ink_right);
    if unaligned + side_padding > width {
        return Err(wraps());
    }

    let clipped = || {
        ReportError::unsupported(format!(
            "Report field {id} slides left with aligned text whose ink does not fit its box"
        ))
    };
    // Centering gives half the spare width to each side. Right alignment
    // gives it all to the left; widening cannot make room on the right.
    let needed = match style.text_align {
        Some(2) => advance + 2.0 * (-ink_left).max(ink_right - advance),
        Some(3) if ink_right > advance => return Err(clipped()),
        Some(3) => advance - ink_left,
        _ => unaligned,
    } + side_padding;
    if needed > width {
        return Err(clipped());
    }
    Ok((needed + SLIDE_EPSILON).min(width))
}

fn repeated_field(object: &LayoutObject) -> Option<&om_layout::FieldObject> {
    object
        .field_obj
        .as_ref()
        .filter(|field| object.kind() == ObjectKind::Field && field.shows_multiple_repetitions())
}

/// Bind `binding`, a copy of the object whose repeating field is `field`
/// ([`repeated_field`]), to the repetition its cell `index` shows: the
/// field's first displayed repetition plus `index`. [`report_object`]
/// checked the range before layout.
fn bind_cell(
    binding: &mut LayoutObject,
    field: &om_layout::FieldObject,
    index: u32,
) -> Result<(), ReportError> {
    let first = field.field_spec.as_ref().map_or(1, |s| s.repetition.max(1));
    let spec = binding
        .field_obj
        .as_mut()
        .and_then(|f| f.field_spec.as_mut())
        .ok_or_else(|| ReportError::unsupported("A report field has no binding"))?;
    spec.repetition = first + index as i32;
    Ok(())
}

/// A pair of horizontal repeating fields with a shared point of
/// height (layout-model.md 5.4). The lower row may also be fixed.
fn stacked_rows(upper: &LayoutObject, a: &Rect, lower: &LayoutObject, b: &Rect) -> bool {
    if (a.bottom - b.top - 1.0).abs() > SLIDE_EPSILON
        || a.left != b.left
        || a.right != b.right
        || a.top >= b.top
        || a.bottom >= b.bottom
    {
        return false;
    }
    let (Some(first), Some(second)) = (repeated_field(upper), repeated_field(lower)) else {
        return false;
    };
    let resizes = |slide: om_layout::SlideUp| slide.resize_part && !slide.directly_above;
    first.num_of_reps < 0
        && first.num_of_reps == second.num_of_reps
        && upper.slide_up().is_some_and(resizes)
        && lower.slide_up().is_none_or(resizes)
}

/// Even a single displayed cell formats at its bound repetition.
/// Ordinary fields keep their values in every cell (layout-model.md 5.4).
pub(crate) fn format_context(
    object: &LayoutObject,
    mut context: om_data::calc::eval::Context,
) -> om_data::calc::eval::Context {
    if let Some(spec) = object
        .field_spec()
        .filter(|_| object.kind() == ObjectKind::Field)
    {
        context.repetition = spec.repetition.max(1) as u32;
        context.extend_fields = true;
    }
    context
}

fn active_formats(
    content: &mut impl ReportContent,
    object: &LayoutObject,
    context: ContentContext,
    checked: bool,
) -> Result<Vec<usize>, ReportError> {
    if object.calcs.conditions.is_empty() {
        return Ok(Vec::new());
    }
    let active = if checked {
        content.checked_conditions(object, context)?
    } else {
        content.conditions(object, context)?
    };
    active.ok_or_else(|| {
        ReportError::unsupported(format!(
            "Report object {}'s conditional formatting was not evaluated",
            object.id
        ))
    })
}

/// Split the saved frame as in Browse. The outer edges stay fixed, and
/// blank repetitions keep their slots (layout-model.md 5.4).
fn cell_rect(rect: &Rect, across: bool, index: u32, count: u32) -> Rect {
    let mut cell = rect.clone();
    let edge = |i| f64::from(i) / f64::from(count);
    if across {
        cell.left = rect.left + rect.width() * edge(index);
        cell.right = rect.left + rect.width() * edge(index + 1);
    } else {
        cell.top = rect.top + rect.height() * edge(index);
        cell.bottom = rect.top + rect.height() * edge(index + 1);
    }
    cell
}

/// Lay out one part for one record and page, sliding objects up as
/// FileMaker describes (Claris, "Removing blank spaces in printouts"):
///
/// - A field set to slide up shrinks to the height its text needs; an empty
///   one collapses and prints nothing. Other objects slide but never shrink.
/// - An object set to slide up rises by the least that its nearest objects
///   above rose (moved plus shrank), so the gaps between them remain and a
///   column closes up as a whole. An object that does not slide rises by
///   nothing and holds what is below it; with nothing above, nothing moves.
///   No object rises over one above that horizontally overlaps it.
/// - The part's bottom rises by the least that its lowest resizing objects
///   rose. An object then below the part's new bottom refuses the report.
///
/// `origin` is the part's page position (left, top). Without `text`, only
/// shrinking fields read content: the height is all pagination needs.
fn layout_part(
    layout: &Layout,
    part: &PartObjects<'_, '_>,
    height: f64,
    origin: (f64, f64),
    context: ContentContext,
    text: bool,
    content: &mut impl ReportContent,
) -> Result<LaidOutPart, ReportError> {
    let count = part.objects.len();
    let mut repeated_cells = 0;
    let mut values = Vec::with_capacity(count);
    let mut shrink = vec![0.0; count];
    let mut narrow = vec![0.0; count];
    for (i, (object, _, _)) in part.objects.iter().enumerate() {
        // A portal child needs its related record even to decide whether
        // it is visible. Leave all of its reads to portal_rows.
        if part.in_portal[i].is_some() {
            continue;
        }
        let paged = on_page(object, context.page);
        let object = paged.as_ref();
        // Hidden objects keep their space but contribute no frame, text,
        // data or formatting. They never slide, so measuring a part needs
        // no visibility decisions.
        if text && object.calcs.hide.is_some() && content.hidden(object, context)? {
            continue;
        }
        let shrinks = part.slides[i].is_some() && object.kind() == ObjectKind::Field;
        if let Some(field) = repeated_field(object).filter(|_| text || shrinks) {
            let count = field.num_of_reps.unsigned_abs();
            repeated_cells += count;
            if repeated_cells > 4096 {
                return Err(ReportError::unsupported(
                    "Too many repeating cells in a report part",
                ));
            }
            let mut binding = object.clone();
            let rect = &part.rects[i];
            let base = text_box_style(layout, &binding, &[])?;
            // Slide the complete row by the space every cell can give up.
            if shrinks {
                shrink[i] = rect.height();
            }
            for index in 0..count {
                let cell = cell_rect(rect, field.num_of_reps < 0, index, count);
                bind_cell(&mut binding, field, index)?;
                let conditions = active_formats(content, &binding, context, true)?;
                let style = if conditions.is_empty() {
                    base.clone()
                } else {
                    text_box_style(layout, &binding, &conditions)?
                };
                let value = content.text_with_fields(&binding, context)?;
                if shrinks {
                    let needed = prepare_text_in(&value.value, &cell, &style, part.overflow[i])?.1;
                    shrink[i] = shrink[i].min((cell.height() - needed).max(0.0));
                }
                let shown = text.then_some((value, style, conditions));
                values.push((i, Some(cell), shown, None));
            }
            continue;
        }
        let value = if matches!(
            object.kind(),
            ObjectKind::Text | ObjectKind::Field | ObjectKind::Button
        ) && (text || shrinks)
            && !checkbox::is_set(object)
        {
            // When measuring a shrinking field, use the same font and
            // insets as when drawing it. Either can change the page break.
            let conditions = active_formats(content, object, context, shrinks)?;
            let style = text_box_style(layout, object, &conditions)?;
            // An "Image only" button prints its icon alone, centered
            // (layout-model.md 5.6.1): its stored label is not read.
            let shown = match object.shows_label() {
                true => content.text_with_fields(object, context)?,
                false => ReportText::default(),
            };
            Some((shown, style, conditions))
        } else {
            None
        };
        // A container's picture keeps its frame: it does not shrink.
        let container = match object.kind() == ObjectKind::Field
            && !checkbox::is_set(object)
            && (text || shrinks)
        {
            true => content.container(object, context)?,
            false => None,
        };
        if let (Some((shown, style, _)), true, None) = (&value, shrinks, &container) {
            let rect = &part.rects[i];
            let needed = prepare_text_in(&shown.value, rect, style, part.overflow[i])?.1;
            shrink[i] = (rect.height() - needed).max(0.0);
        }
        // A field set to slide left narrows to the width its text needs on
        // one line, its padding included; an empty one to nothing (Claris:
        // "the minimum needed for their data"). A container's frame keeps
        // its width.
        if let (Some((shown, style, _)), true, ObjectKind::Field, None) =
            (&value, part.left[i], object.kind(), &container)
        {
            let rect = &part.rects[i];
            narrow[i] =
                rect.width() - one_line_width(object.id, &shown.value, style, rect.width())?;
        }
        values.push((i, None, value, container));
    }
    // The label and field rise together. The space a following object
    // recovers is the change in the row's bottom edge, even though the
    // shorter label never shrinks. Keep the gap below that edge.
    let recovered = |above: &[usize], rise: &[f64]| {
        if let &[a, b] = above {
            let (oa, ra, _) = part.objects[a];
            let (ob, rb, _) = part.objects[b];
            if caption_row(oa, ra, ob, rb) {
                let bottom = ra.bottom.max(rb.bottom);
                return Some(
                    bottom - (ra.bottom - rise[a] - shrink[a]).max(rb.bottom - rise[b] - shrink[b]),
                );
            }
        }
        above.iter().map(|&a| rise[a] + shrink[a]).reduce(f64::min)
    };
    let mut rise = vec![0.0; count];
    for &o in &part.order {
        let Some(least) = recovered(&part.nearest[o], &rise) else {
            continue;
        };
        rise[o] = part.colliders[o]
            .iter()
            .map(|&c| {
                let upper = &part.rects[c];
                let gap = part.rects[o].top - upper.bottom;
                // Stacked rows retain the saved overlap. With an empty
                // upper row the lower one stops at its printed top.
                if gap < -SLIDE_EPSILON {
                    rise[c] + shrink[c].min(part.rects[o].top - upper.top)
                } else {
                    part.rects[o].top - (upper.bottom - rise[c] - shrink[c])
                }
            })
            .fold(least, f64::min)
            .max(0.0);
    }
    // Sliding left: an object moves by the least that its nearest objects on
    // its left on the same line moved and narrowed, never over one of them.
    let mut shift = vec![0.0; count];
    for &o in &part.left_order {
        if !part.left[o] {
            continue;
        }
        let Some(least) = part.left_nearest[o]
            .iter()
            .map(|&a| shift[a] + narrow[a])
            .reduce(f64::min)
        else {
            continue;
        };
        shift[o] = part.left_colliders[o]
            .iter()
            .map(|&c| part.rects[o].left - (part.rects[c].right - shift[c] - narrow[c]))
            .fold(least, f64::min)
            .max(0.0);
    }
    let printed = (height - recovered(&part.resizers, &rise).unwrap_or(0.0)).max(0.0);
    let mut laid = Vec::with_capacity(count);
    for (i, cell, value, container) in values {
        let rect = cell.as_ref().unwrap_or(&part.rects[i]);
        let (top, bottom) = (rect.top - rise[i], rect.bottom - rise[i] - shrink[i]);
        // An object may extend below the saved edge; the page decides how
        // it prints ([`prepare_page`]). How Pro prints one in a part that
        // sliding shortened is unmeasured
        // ([#108](https://github.com/OpenMaker-Dev/openmaker/issues/108)),
        // so a shorter part must still fit every object.
        if printed < height
            && bottom > printed + SLIDE_EPSILON
            && layout.parts[part.objects[i].2].kind() != PartKind::Header
        {
            if bottom > height + SLIDE_EPSILON {
                return Err(ReportError::unsupported(format!(
                    "Move report label {} inside the shortened part",
                    part.objects[i].0.id
                )));
            }
            return Err(ReportError::unsupported(format!(
                "Report object {} would print below its resized part; \
                 set it to slide up and resize the part as well",
                part.objects[i].0.id
            )));
        }
        let (left, right) = (rect.left - shift[i], rect.right - shift[i] - narrow[i]);
        // An empty shrinking or narrowing field collapses: no frame, fill
        // or borders.
        if (shrink[i] > 0.0 && bottom <= top) || (narrow[i] > 0.0 && right <= left + SLIDE_EPSILON)
        {
            continue;
        }
        let bounds = Rect {
            top: top + origin.1,
            bottom: bottom + origin.1,
            left: left + origin.0,
            right: right + origin.0,
            ..Default::default()
        };
        let mut checks = Vec::new();
        let (lines, conditions, icon) = match value {
            Some((shown, style, conditions)) if text => {
                let object = part.objects[i].0;
                let (lines, icon) = label_text_and_icon(
                    layout,
                    object,
                    &shown,
                    &bounds,
                    &style,
                    part.overflow[i],
                    &conditions,
                )?;
                (lines, conditions, icon)
            }
            None if text && checkbox::is_set(part.objects[i].0) => {
                let (lines, conditions) = checkbox::prepare(
                    layout,
                    part.objects[i].0,
                    context,
                    content,
                    &bounds,
                    &mut checks,
                )?;
                (lines, conditions, None)
            }
            _ => (Vec::new(), Vec::new(), None),
        };
        let placed = part.objects[i].0;
        laid.push(LaidOutObject {
            index: i,
            bounds,
            row_clip: None,
            text: lines,
            conditions,
            icon,
            fill: None,
            checks,
            container,
        });
        if placed.kind() == ObjectKind::Portal && text {
            let rect = laid.last().map(|o| o.bounds.clone()).unwrap_or_default();
            portal_rows(layout, part, i, &rect, context, content, &mut laid)?;
        }
    }
    // Browse draws a tab control's tabs after its front panel and what the
    // panel holds (which follow the control in stacking order).
    if text {
        for c in (0..count).filter(|&c| part.objects[c].0.kind() == ObjectKind::TabControl) {
            let Some(at) = laid.iter().position(|o| o.index == c && o.fill.is_none()) else {
                continue;
            };
            let rect = laid[at].bounds.clone();
            let control = part.objects[c].0;
            let mut end = c;
            while end + 1 < count && holds(layout, control, part.objects[end + 1].0) {
                end += 1;
            }
            let after = laid
                .iter()
                .rposition(|o| (c..=end).contains(&o.index))
                .map_or(at + 1, |p| p + 1);
            let front = front_panel(layout, control, content.front_panel(control));
            let mut tabs = Vec::new();
            tab_headers(layout, control, &rect, (c, front), &mut tabs)?;
            laid.splice(after..after, tabs);
        }
    }
    Ok(LaidOutPart {
        objects: laid,
        height: printed,
    })
}

/// Whether `container` holds `object`, at any depth.
fn holds(layout: &Layout, container: &LayoutObject, object: &LayoutObject) -> bool {
    let mut at = object.parent;
    // A chain longer than the store is a cycle.
    for _ in 0..=layout.objects.objects.len() {
        match at {
            Some(id) if id == container.id => return true,
            Some(id) => at = layout.objects.get(id).and_then(|o| o.parent),
            None => return false,
        }
    }
    false
}

/// Lay out portal `index`'s rows at `rect` (its page bounds), after it:
/// each row's background in the portal's row style (alternate rows in
/// theirs, as Browse paints them), and, where the row has a related
/// record, the portal's first-row objects moved into it, reading that
/// record. FileMaker prints the rows a portal shows without scrolling
/// (Claris, "Printing records"); empty rows print only their background.
fn portal_rows(
    layout: &Layout,
    part: &PartObjects<'_, '_>,
    index: usize,
    rect: &Rect,
    context: ContentContext,
    content: &mut impl ReportContent,
    laid: &mut Vec<LaidOutObject>,
) -> Result<(), ReportError> {
    let portal = part.objects[index].0;
    let refused = || {
        ReportError::unsupported(format!(
            "Report portal {}'s rows could not be laid out",
            portal.id
        ))
    };
    let geometry = portal_geometry(layout, portal, rect).ok_or_else(refused)?;
    let occurrence = (portal.portal.as_ref())
        .and_then(|p| om_layout::occurrence_id(p.table_alias_key))
        .ok_or_else(refused)?;
    let records = content.portal_records(portal, context)?.ok_or_else(|| {
        ReportError::unsupported(format!(
            "Report portal {}'s related records were not read",
            portal.id
        ))
    })?;
    // Browse: rows in component 12, alternate ones also in 13 when
    // property 610 is set; a portal row printed is never the active one.
    let normal = layout.object_style(portal, 12, 1);
    let alternate = layout.object_style(portal, 13, 1);
    let alternates = (layout.object_property(portal, 1, 1, 610))
        .and_then(|p| p.int)
        .is_some_and(|v| v != 0);
    let members: Vec<usize> = (0..part.objects.len())
        .filter(|&j| part.in_portal[j] == Some(index))
        .collect();
    // Each row's borders, drawn after every row and its objects, as Browse
    // draws them.
    let mut borders = Vec::new();
    for row in 0..geometry.rows {
        let at = geometry.first + row;
        let top = geometry.viewport.top + row as f64 * geometry.row_height;
        let mut style = normal.clone();
        if alternates && at % 2 == 1 {
            style.overlay(&alternate);
        }
        crate::document::omit_unstyled_borders(&mut style);
        let row_clip = Rect {
            top,
            bottom: (top + geometry.row_height).min(geometry.viewport.bottom),
            ..geometry.viewport.clone()
        };
        let mut fill = style.clone();
        fill.border_width = [None; 4];
        laid.push(LaidOutObject {
            index,
            row_clip: None,
            bounds: row_clip.clone(),
            text: Vec::new(),
            conditions: Vec::new(),
            icon: None,
            fill: Some((fill, 0.0)),
            checks: Vec::new(),
            container: None,
        });
        style.background = None;
        if style
            .border_width
            .iter()
            .any(|w| w.is_some_and(|w| w > 0.0))
        {
            borders.push((row_clip.clone(), style));
        }
        let Some(&record) = records.get(at) else {
            continue;
        };
        let context = ContentContext {
            portal: Some(PortalRowContext {
                occurrence,
                record,
                number: at + 1,
            }),
            ..context
        };
        // First-row objects move by the frame's borders and the row.
        let (dx, dy) = (
            rect.left - part.rects[index].left + geometry.offset.0,
            rect.top - part.rects[index].top + geometry.offset.1 + row as f64 * geometry.row_height,
        );
        for &j in &members {
            let paged = on_page(part.objects[j].0, context.page);
            let object = paged.as_ref();
            let r = &part.rects[j];
            let bounds = Rect {
                left: r.left + dx,
                right: r.right + dx,
                top: r.top + dy,
                bottom: r.bottom + dy,
                ..Default::default()
            };
            // A fractional last row can end before this child starts.
            // Leave a line on the edge for the clip to cut through its stroke.
            if bounds.top > row_clip.bottom
                || (bounds.top == row_clip.bottom
                    && bounds.height() > 0.0
                    && object.kind() != ObjectKind::Line)
            {
                continue;
            }
            // Keep the row and its background. Skip hidden objects before
            // reading their formats, text or container data.
            if object.calcs.hide.is_some() && content.hidden(object, context)? {
                continue;
            }
            let mut checks = Vec::new();
            let (text, conditions, icon) = match object.kind() {
                ObjectKind::Field if checkbox::is_set(object) => {
                    let (lines, conditions) =
                        checkbox::prepare(layout, object, context, content, &bounds, &mut checks)?;
                    (lines, conditions, None)
                }
                ObjectKind::Text | ObjectKind::Field | ObjectKind::Button => {
                    let conditions = match object.calcs.conditions.is_empty() {
                        true => Vec::new(),
                        false => content.conditions(object, context)?.ok_or_else(|| {
                            ReportError::unsupported(format!(
                                "Report object {}'s conditional formatting was not evaluated",
                                object.id
                            ))
                        })?,
                    };
                    let style = text_box_style(layout, object, &conditions)?;
                    let shown = match object.shows_label() {
                        true => content.text_with_fields(object, context)?,
                        false => ReportText::default(),
                    };
                    let (lines, icon) = label_text_and_icon(
                        layout,
                        object,
                        &shown,
                        &bounds,
                        &style,
                        part.overflow[j],
                        &conditions,
                    )?;
                    (lines, conditions, icon)
                }
                _ => (Vec::new(), Vec::new(), None),
            };
            // A container field in the row shows the row record's data.
            let container = match object.kind() == ObjectKind::Field && !checkbox::is_set(object) {
                true => content.container(object, context)?,
                false => None,
            };
            laid.push(LaidOutObject {
                index: j,
                bounds,
                row_clip: Some(row_clip.clone()),
                text,
                conditions,
                icon,
                fill: None,
                checks,
                container,
            });
        }
    }
    for (bounds, style) in borders {
        laid.push(LaidOutObject {
            index,
            row_clip: None,
            bounds,
            text: Vec::new(),
            conditions: Vec::new(),
            icon: None,
            fill: Some((style, 0.0)),
            checks: Vec::new(),
            container: None,
        });
    }
    Ok(())
}

/// A sub-summary part's break field, for its group summaries.
fn part_group(part: &Part) -> Result<Option<BreakField>, ReportError> {
    match part.kind() {
        PartKind::LeadingSubSummary | PartKind::TrailingSubSummary => {
            part.break_field().map_err(ReportError::unsupported)
        }
        _ => Ok(None),
    }
}

/// The shared page plan of Preview, PDF and Print. A report whose sliding
/// objects resize parts ([`resizes_parts`]) is measured: each such part is
/// laid out for its record on the page it lands on, reading only its
/// shrinking fields' content. Other reports plan from the record count.
pub(crate) fn plan_report(
    layout: &Layout,
    records: usize,
    paper: PageSize,
    breaks: &[BreakGroups],
    mut content: impl FnMut(&LayoutObject, ContentContext) -> Result<String, ReportError>,
) -> Result<ReportPlan, ReportError> {
    plan_report_with(layout, records, paper, breaks, &mut content)
}

/// [`plan_report`] with container data ([`ReportContent::container`]),
/// which a sliding container's measured height depends on.
pub(crate) fn plan_report_with(
    layout: &Layout,
    records: usize,
    paper: PageSize,
    breaks: &[BreakGroups],
    content: &mut impl ReportContent,
) -> Result<ReportPlan, ReportError> {
    if !resizes_parts(layout) {
        return paginate(layout, records, paper, breaks).map_err(ReportError::unsupported);
    }
    if records as u64 > MAX_GROUPED_RECORDS {
        return Err(ReportError::unsupported(format!(
            "Reports whose parts resize support at most {MAX_GROUPED_RECORDS} records"
        )));
    }
    let fronts = chosen_panels(layout, content);
    let objects = report_objects(layout, &paper, &fronts)?;
    let parts: Vec<_> = (layout.parts.iter().enumerate())
        .map(|(i, part)| part_objects(&objects, i, part))
        .collect();
    om_layout::pagination::paginate_with(layout, records, paper, breaks, |part, record, page| {
        let source = &layout.parts[part];
        if parts[part].resizers.is_empty() {
            return Ok(source.height);
        }
        let context = ContentContext {
            record,
            page,
            group: part_group(source)?,
            portal: None,
        };
        Ok(layout_part(
            layout,
            &parts[part],
            source.height,
            (0.0, 0.0),
            context,
            false,
            content,
        )?
        .height)
    })
}

/// Why no page of `layout`'s report can be prepared, whichever page and
/// records: [`prepare_page`] refuses the objects it prints before it looks
/// at a page.
pub(crate) fn objects_refusal(
    layout: &Layout,
    paper: &PageSize,
    content: &mut impl ReportContent,
) -> Option<ReportError> {
    report_objects(layout, paper, &chosen_panels(layout, content)).err()
}

/// Why no page of `plan` can be prepared, known before any record is read:
/// [`objects_refusal`], or an object that every page prints and whose field
/// bindings [`binding_refusal`] refuses whatever the record. `origin` is the
/// layout's occurrence, and `schema` the one its content reads fields in.
/// What some page may leave out is left to the pages that read it: an
/// object in a part some page does not place, or places only a piece of; in
/// a portal's rows; or where a hide condition can leave it out.
pub(crate) fn plan_refusal(
    layout: &Layout,
    plan: &ReportPlan,
    origin: u64,
    schema: &om_data::host::CalcSchema,
    content: &mut impl ReportContent,
) -> Option<ReportError> {
    let objects = match report_objects(layout, &plan.paper, &chosen_panels(layout, content)) {
        Ok(objects) => objects,
        Err(error) => return Some(error),
    };
    if plan.pages.is_empty() {
        return None;
    }
    // A body piece prints only the objects it reaches (`prepare_page`).
    let whole_on_every_page: Vec<bool> = (0..layout.parts.len())
        .map(|part| {
            plan.pages.iter().all(|page| {
                page.iter().any(|p| p.part == part)
                    && page
                        .iter()
                        .all(|p| p.part != part || p.body_offset.is_none())
            })
        })
        .collect();
    for (object, _, part) in &objects {
        if !whole_on_every_page[*part] || !read_where_placed(layout, object) {
            continue;
        }
        let refused = part_group(&layout.parts[*part])
            .and_then(|group| binding_refusal(object, origin, schema, group));
        if let Err(error) = refused {
            return Some(error);
        }
    }
    None
}

/// Whether [`layout_part`] reads printed `object`'s text wherever its part
/// is placed whole: a text, field or button object that shows its label,
/// not in a portal's rows, and without a hide condition of its own or a
/// container's. Containers are followed at most as many levels as the
/// layout has objects, so a cycle ends.
fn read_where_placed(layout: &Layout, object: &LayoutObject) -> bool {
    if !matches!(
        object.kind(),
        ObjectKind::Text | ObjectKind::Field | ObjectKind::Button
    ) || !object.shows_label()
    {
        return false;
    }
    let mut at = Some(object);
    for _ in 0..=layout.objects.objects.len() {
        let Some(object) = at else {
            return true;
        };
        if object.calcs.hide.is_some() || object.kind() == ObjectKind::Portal {
            return false;
        }
        at = object.parent.and_then(|id| layout.objects.get(id));
    }
    false
}

/// Why `object`'s text is refused on every record, whatever its values: the
/// checks [`object_text`] makes, in each repetition cell of a field showing
/// several, and for each field it shows the checks a report's content makes
/// before reading its value: [`field_def`], and in sub-summary part
/// `group` [`group_summary`].
fn binding_refusal(
    object: &LayoutObject,
    origin: u64,
    schema: &om_data::host::CalcSchema,
    group: Option<BreakField>,
) -> Result<(), ReportError> {
    let check = |binding: &LayoutObject| {
        object_text(binding, origin, schema, |piece| {
            if let Piece::Field(field) = piece {
                let def = field_def(schema, field, binding)?;
                // A container prints its data, read apart.
                if def.value_type != om_data::calc::ValueType::Container {
                    group_summary(def, field, origin, group)?;
                }
            }
            Ok(String::new())
        })
        .map(drop)
    };
    let Some(field) = repeated_field(object) else {
        return check(object);
    };
    let mut binding = object.clone();
    for index in 0..field.num_of_reps.unsigned_abs() {
        bind_cell(&mut binding, field, index)?;
        check(&binding)?;
    }
    Ok(())
}

/// Prepare only the selected physical page. The callback receives both the
/// found-set record position and the actual physical page. Both backends
/// consume this scene, including root stacking, sliding, text wrapping and
/// clipping. Static pictures come from the layout's library through
/// `pictures`, never from record content.
pub(crate) fn prepare_page(
    layout: &Layout,
    plan: &ReportPlan,
    page: usize,
    pictures: &Pictures,
    content: &mut impl ReportContent,
) -> Result<ReportPage, ReportError> {
    let fronts = chosen_panels(layout, content);
    let mut objects = report_objects(layout, &plan.paper, &fronts)?;
    let placements = plan
        .pages
        .get(page)
        .ok_or_else(|| ReportError::unsupported("The report page is unavailable"))?;
    // Select whole objects before reading their values. A portal child
    // belongs to its frame's page even when its own saved bounds extend
    // outside the frame. The walk always visits the parent first. A body
    // whose objects slide prints them all on its first piece, where the
    // plan measured that they fit (`pagination::paginate_with`).
    let mut sliding_pieces = BTreeSet::new();
    for placement in placements {
        let Some(offset) = placement.body_offset else {
            continue;
        };
        let index = placement.part;
        let top = layout.parts[index].top;
        let slides = (objects.iter())
            .any(|(object, _, p)| *p == index && sliding_way(layout, object, index).is_some());
        if slides {
            sliding_pieces.insert(index);
        }
        let mut portals = BTreeSet::new();
        objects.retain(|(object, bounds, p)| {
            if *p != index {
                return true;
            }
            if slides {
                return offset == 0.0;
            }
            if let Some(parent) = object.parent {
                return portals.contains(&parent);
            }
            let here = bounds.top - top >= offset && bounds.top - top < offset + placement.height;
            if here && object.kind() == ObjectKind::Portal {
                portals.insert(object.id);
            }
            here
        });
    }
    // The printable area, as the parts span it.
    let area = Rect {
        left: plan.paper.margins.left,
        top: plan.paper.margins.top,
        right: plan.paper.margins.left + plan.paper.printable_width(),
        bottom: plan.paper.height - plan.paper.margins.bottom,
        ..Default::default()
    };
    // FileMaker Pro first fills the printable area with the layout
    // background (style object type 20), then draws the parts over it
    // (layout-model.md 4.3, measured in its PDFs).
    let mut parts = Vec::new();
    parts.extend(fill_part(
        area.clone(),
        layout.background_style(1, 1),
        Vec::new(),
    ));
    // Each part's slide geometry once per page, not per placement.
    let mut part_cache: BTreeMap<usize, PartObjects<'_, '_>> = BTreeMap::new();
    // Where the fills of the parts that header captions reach go, and
    // the lowest caption bottom.
    let mut captions: Option<(usize, f64)> = None;
    for placement in placements {
        let part = &layout.parts[placement.part];
        let in_part = part_cache
            .entry(placement.part)
            .or_insert_with(|| part_objects(&objects, placement.part, part));
        let context = ContentContext {
            record: placement.record,
            page,
            group: part_group(part)?,
            portal: None,
        };
        let laid = layout_part(
            layout,
            in_part,
            part.height,
            (
                plan.paper.margins.left,
                placement.top - placement.body_offset.unwrap_or(0.0),
            ),
            context,
            true,
            content,
        )?;
        // The plan placed this part at the height it measured then; content
        // that now lays out otherwise would overlap or open gaps. A sliding
        // body's first piece only has to hold what slid onto it.
        let changed = match placement.body_offset {
            Some(offset) if offset == 0.0 && sliding_pieces.contains(&placement.part) => {
                laid.height > placement.height + 0.001
            }
            Some(_) => (laid.height - part.height).abs() > 0.001,
            None => (laid.height - placement.height).abs() > 0.001,
        };
        if changed {
            return Err(ReportError::unsupported(
                "The report content changed after its pages were planned",
            ));
        }
        if corner_radius(|id| layout.part_property(part, 1, 1, id), "A report part")? != 0.0 {
            return Err(ReportError::unsupported(
                "Rounded report parts are unsupported",
            ));
        }
        let mut prepared = ReportPart {
            bounds: Rect {
                left: plan.paper.margins.left,
                top: placement.top,
                right: plan.paper.margins.left + plan.paper.printable_width(),
                bottom: placement.top + placement.height,
                ..Default::default()
            },
            style: placement_style(layout, part, placement.record)?,
            objects: Vec::new(),
            images: Vec::new(),
        };
        // The part's image fill spans the whole part, of which a body piece
        // shows a piece.
        let mut whole = prepared.bounds.clone();
        if let Some(offset) = placement.body_offset {
            whole.top -= offset;
            whole.bottom = whole.top + part.height;
        }
        let sampling = pictures.sampling(plan.paper.scale);
        prepared.images =
            pictures.fill_images(layout, &prepared.style, &whole, sampling, || {
                "a report part".into()
            })?;
        if let Some(offset) = placement.body_offset {
            // A page break is not a border of the body. The plan puts each
            // later piece on the next page.
            if offset > 0.0 {
                prepared.style.border_width[0] = Some(0.0);
            }
            let continues = plan.pages.get(page + 1).is_some_and(|next| {
                next.iter().any(|p| {
                    (p.part, p.record) == (placement.part, placement.record)
                        && p.body_offset.is_some_and(|later| later > offset)
                })
            });
            if continues {
                prepared.style.border_width[2] = Some(0.0);
            }
        }
        // A header caption crossing into this part remains visible over the
        // part's background, but a field can cover it. Move the fill of each
        // part the captions reach behind the first of them.
        if let Some((index, lowest)) = &mut captions {
            if placement.top < *lowest - SLIDE_EPSILON {
                let images = std::mem::take(&mut prepared.images);
                if let Some(fill) =
                    fill_part(prepared.bounds.clone(), prepared.style.clone(), images)
                {
                    parts.insert(*index, fill);
                    *index += 1;
                    prepared.style.background = None;
                }
            }
        }
        let omitted = omitted_objects(&laid, in_part, &prepared.bounds, part, &area);
        for laid in laid.objects {
            let LaidOutObject {
                index,
                bounds,
                row_clip,
                mut text,
                conditions,
                icon,
                fill,
                checks,
                container: data,
            } = laid;
            // A row background or tab shares its portal's or tab control's
            // index.
            if omitted[index] {
                continue;
            }
            // A portal row's background, or a tab with its label.
            if let Some((style, radius)) = fill {
                prepared.objects.push(ReportObject {
                    kind: ObjectKind::Rectangle,
                    turn: LabelTurn::Upright,
                    bounds,
                    row_clip: None,
                    style,
                    text,
                    picture: None,
                    placed: None,
                    file_icon: None,
                    checks,
                    radius,
                    icon: None,
                    line: None,
                    images: Vec::new(),
                });
                continue;
            }
            let object = in_part.objects[index].0;
            // Browse paints a tab panel, the one shown, in its active state.
            let state = if object.kind() == ObjectKind::TabPanel {
                7
            } else {
                1
            };
            // A condition's corner radii would round a frame `corner_radius`
            // read square.
            if conditions.iter().any(|&i| {
                (object.calcs.conditions.get(i))
                    .and_then(|format| format.condition.style.as_ref())
                    .and_then(|style| style.local_styles.as_ref())
                    .is_some_and(|styles| {
                        (styles.components.iter())
                            .any(|c| c.properties.iter().any(|p| CORNER_RADII.contains(&p.id)))
                    })
            }) {
                return Err(ReportError::unsupported(format!(
                    "Report object {} has conditional corner radii; they are unsupported",
                    object.id
                )));
            }
            let style = crate::document::formatted_style(layout, object, &conditions, 1, state);
            let mut picture = if object.kind() == ObjectKind::Graphic {
                Some(pictures.get(layout, object, pictures.sampling(plan.paper.scale))?)
            } else {
                None
            };
            let clockwise = clockwise_picture(object);
            if clockwise && data.is_none() && !text.is_empty() {
                return Err(ReportError::unsupported(
                    "Rotated field text is unsupported",
                ));
            }
            let (mut placed, mut file_icon) = (None, None);
            let frame = match &data {
                Some(data) => Some(content_box(
                    &bounds,
                    &style,
                    layout,
                    object,
                    &conditions,
                    &data.data,
                )?),
                None => None,
            };
            // Borders and padding that leave no room print the field empty,
            // as Browse draws nothing there.
            let room = |frame: &Rect| frame.width() > 0.0 && frame.height() > 0.0;
            if let (Some(data), Some(frame)) = (&data, frame.filter(room)) {
                let format = object.graphic_format.unwrap_or_default();
                let size = (frame.width(), frame.height());
                let sampling = pictures.sampling(plan.paper.scale);
                match pictures.container(&data.data, format, size, sampling, clockwise) {
                    Some(Some((shown, [x, y, w, h]))) => {
                        picture = Some(shown);
                        let image = Rect {
                            left: frame.left + x,
                            top: frame.top + y,
                            right: frame.left + x + w,
                            bottom: frame.top + y + h,
                            ..Default::default()
                        };
                        placed = Some([frame, image]);
                    }
                    _ if clockwise => {
                        return Err(ReportError::unsupported(
                            "A rotated container needs a decodable picture",
                        ))
                    }
                    // Data that does not decode prints the field empty.
                    Some(None) => {}
                    None => {
                        (file_icon, text) = file(layout, object, &conditions, &frame, &data.data)?
                    }
                }
            }
            let radius = match object.kind() {
                ObjectKind::Line | ObjectKind::Oval => 0.0,
                kind => {
                    let radius = corner_radius(
                        |id| layout.object_property(object, 1, state, id),
                        &format!("Report object {}", object.id),
                    )?;
                    if kind == ObjectKind::Graphic && radius != 0.0 {
                        return Err(ReportError::unsupported(format!(
                            "Report picture {} has a rounded frame; rounded picture frames are \
                             unsupported",
                            object.id
                        )));
                    }
                    radius
                }
            };
            // As Browse tints it: the icon component's color, else the
            // frame's top border color (conditions apply to the frame only).
            let icon = match (icon, &object.button) {
                (Some(square), Some(button)) => {
                    let component = crate::document::formatted_style(layout, object, &[], 4, 1);
                    let tint = (component.icon_color)
                        .or(component.color)
                        .or(style.border_color[0]);
                    // Rasterized for the size it prints at.
                    let side = (square.width() * ICON_SCALE * pictures.sampling(plan.paper.scale))
                        .ceil()
                        .clamp(1.0, 1024.0) as u32;
                    let picture = pictures.icon(layout, object, button.library_key, tint, side)?;
                    Some((picture, square))
                }
                // Padding that leaves the icon no room prints none, but a
                // missing or undecodable icon still refuses the report.
                (None, Some(button)) if button.library_key != 0 => {
                    pictures.icon(layout, object, button.library_key, None, 1)?;
                    None
                }
                _ => None,
            };
            let line =
                (object.kind() == ObjectKind::Line).then(|| line_endpoints(&bounds, object.flags));
            let caption = is_web_viewer(object)
                .then(|| web_viewer_caption(object, &bounds, &plan.paper))
                .transpose()?;
            // Layout Setup's "Delineate fields on current record only"
            // (layout option bit 0): a field's borders and fill show on the
            // current record only, and not when printing, saving as PDF or
            // previewing (Claris, "Showing field borders and fill for the
            // current record"; FileMaker Pro 26, #263, #536). Its box keeps
            // the borders' inset, and a container keeps its picture.
            // A turned button's frame sides turn with it, as in Browse.
            let mut style = LabelTurn::frame(object, &style).into_owned();
            if object.kind() == ObjectKind::Text {
                crate::document::omit_unstyled_borders(&mut style);
            } else if object.kind() == ObjectKind::Portal {
                style.border_style = style.portal_line_styles();
            } else if object.kind() == ObjectKind::Field && delineates_current_record_only(layout) {
                style.border_width = [None; 4];
                style.background = None;
                style.background_images = None;
            }
            // Browse draws no image fill on a line or an oval.
            let images = match object.kind() {
                ObjectKind::Line | ObjectKind::Oval => Vec::new(),
                _ => pictures.fill_images(layout, &style, &bounds, sampling, || {
                    format!("report object {}", object.id)
                })?,
            };
            let item = ReportObject {
                kind: object.kind(),
                turn: LabelTurn::read(object).unwrap_or_default(),
                bounds,
                row_clip,
                style,
                text,
                picture,
                placed,
                file_icon,
                checks,
                radius,
                icon,
                line,
                images,
            };
            // Pro left the ink of header labels below the header, under the
            // first body row's fields (layout-model.md 4.3). Every other part
            // clips what extends below it, as Pro's body and trailing grand
            // summary did at the end of a page. A portal's child keeps its row
            // clip, and a container clips at the header with what it holds.
            // No ink reaches the bottom margin; the frame stays as it is.
            let reach = item.bounds.bottom.min(area.bottom);
            if matches!(part.kind(), PartKind::Header | PartKind::TitleHeader)
                && item.row_clip.is_none()
                && reach > prepared.bounds.bottom + SLIDE_EPSILON
                && object.parent.is_none()
                && !matches!(
                    object.kind(),
                    ObjectKind::Group | ObjectKind::Portal | ObjectKind::TabControl
                )
            {
                // Give the caption its own clip without extending the
                // header's fill, borders or any other object's clip. Resume
                // in stacking order.
                let bounds = prepared.bounds.clone();
                parts.push(prepared);
                let (_, lowest) = captions.get_or_insert((parts.len(), reach));
                *lowest = lowest.max(reach);
                parts.push(ReportPart {
                    bounds: Rect {
                        bottom: reach,
                        ..bounds.clone()
                    },
                    style: ResolvedStyle::default(),
                    objects: std::iter::once(item).chain(caption).collect(),
                    images: Vec::new(),
                });
                prepared = ReportPart {
                    bounds,
                    style: ResolvedStyle::default(),
                    objects: Vec::new(),
                    images: Vec::new(),
                };
            } else {
                prepared.objects.push(item);
                prepared.objects.extend(caption);
            }
        }
        parts.push(prepared);
    }
    // Below the last part, down to the footer or the bottom of the
    // printable area, FileMaker fills the page with the body's fill (not
    // its borders): gray under a Details layout's body, white under a
    // list's last row.
    let footer = |p: &&om_layout::pagination::Placement| {
        matches!(
            layout.parts[p.part].kind(),
            PartKind::Footer | PartKind::TitleFooter
        )
    };
    let end = (placements.iter().filter(|p| !footer(p)))
        .map(|p| p.top + p.height)
        .fold(area.top, f64::max);
    let limit = (placements.iter().filter(footer))
        .map(|p| p.top)
        .fold(area.bottom, f64::min);
    if let Some(body) = layout.parts.iter().find(|p| p.kind() == PartKind::Body) {
        if limit > end {
            let fill = fill_part(
                Rect {
                    top: end,
                    bottom: limit,
                    ..area.clone()
                },
                layout.part_style(body, 1, 1),
                Vec::new(),
            );
            // Like a part's fill, behind header captions that reach it.
            match captions {
                Some((index, lowest)) if end < lowest - SLIDE_EPSILON => {
                    parts.splice(index..index, fill);
                }
                _ => parts.extend(fill),
            }
        }
    }
    let scene = ReportPage { parts };
    // Encoding validates the identical shape/style refusal contract before
    // either backend displays a page. This does no I/O or font embedding.
    encode_page(
        &scene,
        plan.paper.height,
        &mut Default::default(),
        &mut Vec::new(),
        &mut BTreeSet::new(),
    )?;
    Ok(scene)
}

/// Which of `in_part`'s objects [`prepare_page`] leaves out of `laid`, a
/// part printed at `printed`, by index. An object's whole printed frame
/// decides, before any of its cells, rows or tabs is drawn.
///
/// Pro left out a label whose frame extended below its part and the
/// printable area, text and all, and printed one ending at that edge
/// (layout-model.md 4.3). Every body label and summary total it printed
/// ended up to 2 pt below its part, or below the part's edge rounded to
/// the nearest point, and OpenMaker printed those before it left any out:
/// keep them past the printable area too until Pro is measured there. A
/// container's contents go with it; the walk visits parents first.
fn omitted_objects(
    laid: &LaidOutPart,
    in_part: &PartObjects<'_, '_>,
    printed: &Rect,
    part: &Part,
    area: &Rect,
) -> Vec<bool> {
    // The lowest edge of each object's own cells: a repeating field's
    // last, not a portal's rows or a tab control's tabs.
    let mut lowest = vec![f64::NEG_INFINITY; in_part.objects.len()];
    for object in (laid.objects.iter()).filter(|o| o.fill.is_none() && o.row_clip.is_none()) {
        lowest[object.index] = lowest[object.index].max(object.bounds.bottom);
    }
    let kept = part.bottom().round().max(part.bottom()) + 2.0 - part.bottom();
    let mut omitted = BTreeSet::new();
    (in_part.objects.iter().zip(lowest))
        .map(|((object, _, _), bottom)| {
            let out = (bottom > printed.bottom + kept + SLIDE_EPSILON
                && bottom > area.bottom + SLIDE_EPSILON)
                || object.parent.is_some_and(|id| omitted.contains(&id));
            if out {
                omitted.insert(object.id);
            }
            out
        })
        .collect()
}

/// The style `part` prints in for the selected record at `record`. A body
/// whose alternate rows are on (property 616) takes its alternate fill on
/// every second record. FileMaker Pro 26.1.1 counts the records across the
/// whole print: a group or a page does not restart the count
/// (layout-model.md 4.3), and both pieces of a body split across pages
/// belong to one record. Only the fill was measured, so the alternate
/// style's borders and other properties are not taken. A rounded alternate
/// refuses, as a rounded part does, rather than print square.
fn placement_style(
    layout: &Layout,
    part: &Part,
    record: usize,
) -> Result<ResolvedStyle, ReportError> {
    let mut style = layout.part_style(part, 1, 1);
    if record % 2 == 1 {
        let alternate = |id| layout.alternate_part_property(part, 1, 1, id);
        if corner_radius(alternate, "A report body's alternate style")? != 0.0 {
            return Err(ReportError::unsupported(
                "Rounded report parts are unsupported",
            ));
        }
        if let Some(fill) = layout.alternate_part_fill(part, 1, 1) {
            style.background = Some(fill);
        }
    }
    Ok(style)
}

/// A part with no objects that only fills `bounds` with `style`'s fill
/// and `images`, without its borders; `None` when it has neither.
fn fill_part(
    bounds: Rect,
    style: ResolvedStyle,
    images: Vec<(Arc<Picture>, Rect)>,
) -> Option<ReportPart> {
    if style.background.is_none() && images.is_empty() {
        return None;
    }
    Some(ReportPart {
        bounds,
        style: ResolvedStyle {
            background: style.background,
            ..Default::default()
        },
        objects: Vec::new(),
        images,
    })
}

/// `picture` stretched over `r`: the image's unit square, top row first.
fn draw_picture(
    c: &mut Content,
    r: &Rect,
    h: f64,
    images: &mut Vec<Arc<Picture>>,
    picture: &Arc<Picture>,
) {
    let name = image_name(image_index(images, picture));
    if r.width() > 0.0 && r.height() > 0.0 {
        c.save_state()
            .transform([
                r.width() as f32,
                0.0,
                0.0,
                r.height() as f32,
                r.left as f32,
                (h - r.bottom) as f32,
            ])
            .x_object(Name(name.as_bytes()))
            .restore_state();
    }
}

/// FileMaker's PDF clip for a centered proportional fit (data-format.md,
/// Graphic format). The inner border has its own padding, independent of
/// the text. Keep the Browse rule for files and unmeasured styles.
fn fitted_picture_inset(
    layout: &Layout,
    object: &LayoutObject,
    style: &ResolvedStyle,
    conditions: &[usize],
    data: &om_data::calc::Container,
) -> Option<f64> {
    if object.graphic_format != Some(GraphicFormat(7))
        || style.padding.iter().flatten().any(|p| *p != 0.0)
        || style.border_style != [Some(5); 4]
        || om_data::containers::picture_stream(data).is_none()
    {
        return None;
    }
    let inner = crate::document::formatted_style(layout, object, conditions, 2, 1);
    let padding = inner.padding[0]?;
    let border = crate::document::container_border(style, 0);
    if !(0.0..=1000.0).contains(&padding)
        || inner.padding != [Some(padding); 4]
        || (1..4).any(|i| crate::document::container_border(style, i) != border)
    {
        return None;
    }
    Some(padding + if border > 0.0 { border.max(1.0) } else { 0.0 })
}

/// The report clip for a picture or file. Outside the measured fit,
/// use Browse's border widths and text padding.
fn content_box(
    bounds: &Rect,
    style: &ResolvedStyle,
    layout: &Layout,
    object: &LayoutObject,
    conditions: &[usize],
    data: &om_data::calc::Container,
) -> Result<Rect, ReportError> {
    let padding = text_style(layout, object, conditions)?.padding;
    let inset = fitted_picture_inset(layout, object, style, conditions, data);
    let side = |i: usize| {
        inset.unwrap_or_else(|| {
            crate::document::container_border(style, i)
                + padding[i].unwrap_or(0.0).clamp(0.0, 1000.0)
        })
    };
    if clockwise_picture(object) && (1..4).any(|i| side(i) != side(0)) {
        return Err(ReportError::unsupported(
            "Unequal insets on a rotated picture are unsupported",
        ));
    }
    Ok(Rect {
        left: bounds.left + side(3),
        top: bounds.top + side(0),
        right: (bounds.right - side(1)).max(bounds.left + side(3)),
        bottom: (bounds.bottom - side(2)).max(bounds.top + side(0)),
        ..Default::default()
    })
}

/// A container file as Browse shows it: a 32-point document icon (less in
/// a small frame) centered above its name, in the field's text style.
fn file(
    layout: &Layout,
    object: &LayoutObject,
    conditions: &[usize],
    frame: &Rect,
    data: &om_data::calc::Container,
) -> Result<(Option<Rect>, Vec<TextLine>), ReportError> {
    let mut style = text_style(layout, object, conditions)?;
    style.text_align = Some(2);
    style.vertical_align = Some(0);
    style.padding = [None; 4];
    let name = data.text.as_str();
    let line = if name.is_empty() {
        0.0
    } else {
        style.font_size.unwrap_or(12.0) * 1.3
    };
    let icon = 32f64.min(frame.height() - line - 4.0).min(frame.width());
    let top = frame.top + ((frame.height() - icon.max(0.0) - 2.0 - line) / 2.0).max(0.0);
    let center = (frame.left + frame.right) / 2.0;
    let shown = (icon >= 8.0).then(|| Rect {
        left: center - icon / 2.0,
        top,
        right: center + icon / 2.0,
        bottom: top + icon,
        ..Default::default()
    });
    let below = Rect {
        top: shown.as_ref().map_or(top, |icon| icon.bottom + 2.0),
        ..frame.clone()
    };
    // In the field's faces, as its text style gives it bold and italic.
    let text = match below.height() > 0.0 {
        true => {
            let mut lines = prepare_text(name, &below, &style)?.0;
            decorate(object, &mut lines);
            lines
        }
        false => Vec::new(),
    };
    Ok((shown, text))
}

/// The document glyph of a container file, on the 20-point grid Browse's
/// icon uses (`icons::Icon::File`): an outline with a folded corner.
const FILE_GLYPH: [&[(f64, f64)]; 2] = [
    &[
        (5.0, 2.5),
        (12.0, 2.5),
        (15.5, 6.0),
        (15.5, 17.5),
        (5.0, 17.5),
        (5.0, 2.5),
    ],
    &[(12.0, 2.5), (12.0, 6.0), (15.5, 6.0)],
];

/// A picture's resource index in the document: each distinct picture is
/// embedded once, however many objects and pages show it, also a container
/// picture decoded again after its cache let it go ([`ContainerCache`]).
fn image_index(images: &mut Vec<Arc<Picture>>, picture: &Arc<Picture>) -> usize {
    images
        .iter()
        .position(|p| {
            Arc::ptr_eq(p, picture) || (p.container.is_some() && p.container == picture.container)
        })
        .unwrap_or_else(|| {
            images.push(picture.clone());
            images.len() - 1
        })
}
fn image_name(index: usize) -> String {
    format!("Im{index}")
}

/// The page's content stream. The opacities its translucent colors use are
/// added to `alphas`, for the page's resources ([`alpha_name`]).
fn encode_page(
    scene: &ReportPage,
    h: f64,
    maps: &mut [BTreeMap<u16, char>; ReportFace::ALL.len()],
    images: &mut Vec<Arc<Picture>>,
    alphas: &mut BTreeSet<u8>,
) -> Result<Vec<u8>, ReportError> {
    let mut c = Content::new();
    for part in &scene.parts {
        c.save_state();
        pdf_rect(&mut c, &part.bounds, h);
        c.clip_nonzero().end_path();
        let painted = (&part.style, part.images.as_slice());
        box_style(&mut c, &part.bounds, h, painted, 0.0, images, alphas)?;
        for object in &part.objects {
            if let Some(clip) = &object.row_clip {
                c.save_state();
                pdf_rect(&mut c, clip, h);
                c.clip_nonzero().end_path();
            }
            let r = &object.bounds;
            let style = &object.style;
            match object.kind {
                ObjectKind::Line => {
                    let width = style.border_width[0].unwrap_or(1.0);
                    if !width.is_finite()
                        || width < 0.0
                        || !matches!(style.border_style[0], None | Some(5))
                    {
                        return Err(ReportError::unsupported("Unsupported report line style"));
                    }
                    let color = style.border_color[0].or(style.color).unwrap_or(Color {
                        alpha: 1.0,
                        ..Default::default()
                    });
                    let [(x0, y0), (x1, y1)] = object.line.unwrap_or_else(|| line_endpoints(r, 0));
                    if let Some(paint) = paint(color)? {
                        let opened = open(&mut c, &paint, alphas);
                        c.set_stroke_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2])
                            .set_line_width(width as f32)
                            .move_to(x0 as f32, (h - y0) as f32)
                            .line_to(x1 as f32, (h - y1) as f32)
                            .stroke();
                        close(&mut c, opened);
                    }
                }
                ObjectKind::Oval => {
                    if style.border_width.iter().any(Option::is_some)
                        || style.border_color.iter().any(Option::is_some)
                        || style.border_style.iter().any(Option::is_some)
                    {
                        return Err(ReportError::unsupported(
                            "Styled oval borders are unsupported",
                        ));
                    }
                    let (x, y, rx, ry) = (
                        ((r.left + r.right) / 2.0) as f32,
                        (h - (r.top + r.bottom) / 2.0) as f32,
                        (r.width() / 2.0) as f32,
                        (r.height() / 2.0) as f32,
                    );
                    let k = 0.552_284_8;
                    // The color (and a translucent one's state) before the path.
                    let filled = fill(&mut c, style.background, alphas)?;
                    if filled.is_none() {
                        c.set_stroke_rgb(0.0, 0.0, 0.0).set_line_width(1.0);
                    }
                    c.move_to(x + rx, y)
                        .cubic_to(x + rx, y + k * ry, x + k * rx, y + ry, x, y + ry)
                        .cubic_to(x - k * rx, y + ry, x - rx, y + k * ry, x - rx, y)
                        .cubic_to(x - rx, y - k * ry, x - k * rx, y - ry, x, y - ry)
                        .cubic_to(x + k * rx, y - ry, x + rx, y - k * ry, x + rx, y)
                        .close_path();
                    match filled {
                        Some(opened) => {
                            c.fill_nonzero();
                            close(&mut c, opened);
                        }
                        None => {
                            c.stroke();
                        }
                    }
                }
                ObjectKind::Graphic => {
                    let painted = (style, object.images.as_slice());
                    box_style(&mut c, r, h, painted, object.radius, images, alphas)?;
                    let picture = object.picture.as_ref().ok_or_else(|| {
                        ReportError::unsupported("A report picture was not prepared")
                    })?;
                    draw_picture(&mut c, r, h, images, picture);
                }
                _ => {
                    let painted = (style, object.images.as_slice());
                    box_style(&mut c, r, h, painted, object.radius, images, alphas)?;
                    if let (Some(picture), Some([clip, image])) = (&object.picture, &object.placed)
                    {
                        let name = image_name(image_index(images, picture));
                        c.save_state();
                        pdf_rect(&mut c, clip, h);
                        c.clip_nonzero().end_path();
                        if image.width() > 0.0 && image.height() > 0.0 {
                            c.transform([
                                image.width() as f32,
                                0.0,
                                0.0,
                                image.height() as f32,
                                image.left as f32,
                                (h - image.bottom) as f32,
                            ])
                            .x_object(Name(name.as_bytes()));
                        }
                        c.restore_state();
                    }
                    if !object.checks.is_empty() {
                        checkbox::encode(&mut c, h, alphas, r, &object.checks)?;
                    }
                    if let Some(icon) = &object.file_icon {
                        let color = style.color.unwrap_or(Color {
                            alpha: 1.0,
                            ..Default::default()
                        });
                        if let Some(paint) = paint(color)? {
                            let opened = open(&mut c, &paint, alphas);
                            let unit = icon.width() / 20.0;
                            let at = |(x, y): (f64, f64)| {
                                (
                                    (icon.left + x * unit) as f32,
                                    (h - icon.top - y * unit) as f32,
                                )
                            };
                            c.set_stroke_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2])
                                .set_line_width((unit * 1.3) as f32);
                            for path in FILE_GLYPH {
                                let (x, y) = at(path[0]);
                                c.move_to(x, y);
                                for &point in &path[1..] {
                                    let (x, y) = at(point);
                                    c.line_to(x, y);
                                }
                                c.stroke();
                            }
                            close(&mut c, opened);
                        }
                    }
                    // A turned button's icon turns in its square.
                    if let Some((icon, square)) = &object.icon {
                        let turned = object.turn != LabelTurn::Upright;
                        if turned {
                            let x = ((square.left + square.right) / 2.0) as f32;
                            let y = (h - (square.top + square.bottom) / 2.0) as f32;
                            c.save_state().transform(pdf_turn(object.turn, x, y));
                        }
                        draw_picture(&mut c, square, h, images, icon);
                        if turned {
                            c.restore_state();
                        }
                    }
                    // PDF y increases upwards. Turn the entire text layer
                    // about its frame, including clipping and decorations.
                    if object.turn != LabelTurn::Upright {
                        let x = ((r.left + r.right) / 2.0) as f32;
                        let y = (h - (r.top + r.bottom) / 2.0) as f32;
                        c.save_state().transform(pdf_turn(object.turn, x, y));
                    }
                    for line in &object.text {
                        // An empty line (a blank paragraph) draws nothing,
                        // and must not select a face the PDF embeds only for
                        // the glyphs it uses.
                        if line.glyphs.is_empty() {
                            continue;
                        }
                        let bytes: Vec<u8> = line
                            .glyphs
                            .iter()
                            .flat_map(|(glyph, _, ch)| {
                                maps[line.face.index()].entry(*glyph).or_insert(*ch);
                                glyph.to_be_bytes()
                            })
                            .collect();
                        // PDF text scale and rendering mode persist across BT/ET.
                        let saved = line.clip.is_some() || line.stretch != Stretch::Normal;
                        if saved {
                            c.save_state();
                        }
                        if let Some(clip) = &line.clip {
                            pdf_rect(&mut c, clip, h);
                            c.clip_nonzero().end_path();
                        }
                        // Each part of one color from where it starts; a
                        // transparent one draws nothing.
                        let mut first = 0;
                        for (glyphs, color, x) in line.parts() {
                            let bytes = &bytes[first * 2..(first + glyphs.len()) * 2];
                            first += glyphs.len();
                            let Some(opened) = fill(&mut c, Some(color), alphas)? else {
                                continue;
                            };
                            let stroke = line.stretch.stroke();
                            if stroke > 0.0 {
                                c.set_stroke_rgb(color.red, color.green, color.blue)
                                    .set_line_width(stroke as f32);
                            }
                            c.begin_text();
                            if line.stretch != Stretch::Normal {
                                c.set_horizontal_scaling((line.stretch.scale() * 100.0) as f32);
                            }
                            if stroke > 0.0 {
                                c.set_text_rendering_mode(
                                    pdf_writer::types::TextRenderingMode::FillStroke,
                                );
                            }
                            c.set_font(Name(line.face.names().0), line.size as f32)
                                .set_text_matrix([
                                    1.0,
                                    0.0,
                                    0.0,
                                    1.0,
                                    x as f32,
                                    (h - line.baseline) as f32,
                                ])
                                .show(Str(bytes))
                                .end_text();
                            close(&mut c, opened);
                        }
                        // Underlines and strikethroughs, inside the line's clip.
                        for (rect, color) in line.decorations() {
                            let Some(opened) = fill(&mut c, Some(color), alphas)? else {
                                continue;
                            };
                            pdf_rect(&mut c, &rect, h);
                            c.fill_nonzero();
                            close(&mut c, opened);
                        }
                        if saved {
                            c.restore_state();
                        }
                    }
                    if object.turn != LabelTurn::Upright {
                        c.restore_state();
                    }
                }
            }
            if object.row_clip.is_some() {
                c.restore_state();
            }
        }
        c.restore_state();
    }
    Ok(c.finish().to_vec())
}

/// `content` reads an object's formatted text for a selected record and page.
/// The source may calculate fields, related values and summaries; a missing or
/// pending value must return an error, never an empty placeholder.
pub fn render_pdf(
    layout: &Layout,
    records: usize,
    paper: PageSize,
    breaks: &[BreakGroups],
    mut content: impl FnMut(&LayoutObject, ContentContext) -> Result<String, ReportError>,
) -> Result<PdfReport, ReportError> {
    render_pdf_with(layout, records, paper, breaks, &mut content)
}

/// [`render_pdf`] with container data ([`ReportContent::container`]) and
/// conditional formatting ([`ReportContent::conditions`]).
pub fn render_pdf_with(
    layout: &Layout,
    records: usize,
    paper: PageSize,
    breaks: &[BreakGroups],
    content: &mut impl ReportContent,
) -> Result<PdfReport, ReportError> {
    render_pdf_viewed(
        layout,
        records,
        paper,
        breaks,
        content,
        PdfView::default(),
        PdfPage::default(),
    )
}

/// What a PDF page is at a Page Setup scale other than 100%. At 100% both
/// are the sheet, byte for byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PdfPage {
    /// Save Records as PDF's: the page in layout points, the sheet divided
    /// by the scale in the page's orientation, with the layout drawn at its
    /// own size, as FileMaker Pro 26 writes it (file-format.md 3.8, #954).
    #[default]
    Layout,
    /// Print's: the sheet, with the layout drawn on it at the scale, since
    /// the printer prints the PDF at its actual size. How FileMaker Pro
    /// prints at a scale is unmeasured.
    Sheet,
}

/// [`render_pdf_with`], opening on `view`, its pages `page`.
pub fn render_pdf_viewed(
    layout: &Layout,
    records: usize,
    paper: PageSize,
    breaks: &[BreakGroups],
    content: &mut impl ReportContent,
    view: PdfView,
    page: PdfPage,
) -> Result<PdfReport, ReportError> {
    let plan = plan_report_with(layout, records, paper, breaks, content)?;
    // Every page decodes and embeds a library picture once, by document.
    render_planned(layout, plan, content, view, page, &Pictures::default())
}

/// [`render_pdf_viewed`] of `plan`, its pictures decoded in `pictures`.
pub(crate) fn render_planned(
    layout: &Layout,
    plan: ReportPlan,
    content: &mut impl ReportContent,
    view: PdfView,
    page: PdfPage,
    pictures: &Pictures,
) -> Result<PdfReport, ReportError> {
    let mut pdf = Pdf::new();
    // OpenMaker's mark, which appending to a PDF looks for (`pdf_worker::MARKER`).
    pdf.set_binary_marker(om_data::calc::functions::pdf_worker::MARKER);
    let root = Ref::new(1);
    let pages = Ref::new(2);
    let mut catalog = pdf.catalog(root);
    catalog.pages(pages);
    match view {
        PdfView::PageOnly => {}
        PdfView::Bookmarks => {
            catalog.page_mode(PageMode::UseOutlines);
        }
        PdfView::Pages => {
            catalog.page_mode(PageMode::UseThumbs);
        }
    }
    catalog.finish();
    let mut maps: [BTreeMap<u16, char>; ReportFace::ALL.len()] = Default::default();
    let mut images: Vec<Arc<Picture>> = Vec::new();
    // The container pictures' indices in `images` by key, and the pictures
    // embedded before the end.
    let mut containers = BTreeMap::new();
    let mut embedded = BTreeSet::new();
    let image_ref = |index: usize| Ref::new(20 + (plan.pages.len() + index) as i32 * 2);
    let h = plan.paper.height;
    // Pages are drawn in layout points. Save Records as PDF's media box is
    // the page in layout points; Print's is the sheet, onto which Page
    // Setup's scale maps the page.
    let (media_width, media_height, scale) = match page {
        PdfPage::Layout => (plan.paper.width, plan.paper.height, 1.0),
        PdfPage::Sheet => {
            let (width, height) = plan.paper.sheet();
            (width, height, plan.paper.scale as f32)
        }
    };
    // Each page's pictures and opacities; the page dictionaries follow the
    // streams, once every picture (and so the first free object) is known.
    let mut resources = Vec::with_capacity(plan.pages.len());
    for index in 0..plan.pages.len() {
        let stream = Ref::new(21 + index as i32 * 2);
        let scene = prepare_page(layout, &plan, index, pictures, content)?;
        let mut alphas = BTreeSet::new();
        let mut bytes = Vec::new();
        if scale != 1.0 {
            let mut prefix = Content::new();
            prefix.transform([scale, 0.0, 0.0, scale, 0.0, 0.0]);
            bytes.extend_from_slice(&prefix.finish());
            // A content stream separates its operators by whitespace, and
            // `finish` ends without it.
            bytes.push(b'\n');
        }
        let known = images.len();
        bytes.extend(encode_page(&scene, h, &mut maps, &mut images, &mut alphas)?);
        pdf.stream(stream, &bytes);
        let used: BTreeSet<usize> = (scene.pictures())
            .map(|picture| image_index(&mut images, picture))
            .collect();
        resources.push((used, alphas));
        for (index, picture) in images.iter().enumerate().skip(known) {
            if let Some(key) = picture.container {
                containers.insert(key, index);
            }
        }
        // A picture the pictures' cache let go past its budget
        // ([`ContainerCache`]) that only `images` still holds is embedded
        // now and its samples freed; a later page that shows it again uses
        // that image ([`image_index`]). The others wait for the end, as
        // every picture of a document within the budget does.
        drop(scene);
        let gone = pictures.1.borrow_mut().take_gone();
        for key in gone {
            let Some(&index) = containers.get(&key) else {
                continue;
            };
            if embedded.contains(&index) {
                continue;
            }
            if let Some(picture) = Arc::get_mut(&mut images[index]) {
                embed_picture(&mut pdf, image_ref(index), picture)?;
                picture.rgba = Vec::new();
                embedded.insert(index);
            }
        }
        #[cfg(test)]
        pictures.1.borrow_mut().writer_only.push(
            (images.iter())
                .filter(|picture| Arc::strong_count(picture) == 1)
                .map(|picture| picture.rgba.len())
                .sum(),
        );
    }
    // One graphics state object per opacity the document uses, after the
    // pictures' objects (each picture takes two).
    let opacities: BTreeSet<u8> = resources
        .iter()
        .flat_map(|(_, a)| a.iter().copied())
        .collect();
    let first_free = 20 + (plan.pages.len() + images.len()) as i32 * 2;
    let alpha_ref = |alpha: u8| {
        Ref::new(first_free + opacities.iter().position(|&a| a == alpha).unwrap_or(0) as i32)
    };
    // Inter keeps objects 3-8 and 9-14; a Liberation Sans face the document
    // uses takes six objects after the opacity states.
    let after_alphas = first_free + opacities.len() as i32;
    let font_ref = |face: ReportFace| match face {
        ReportFace::Inter => 3,
        ReportFace::InterBold => 9,
        ReportFace::Sans => after_alphas,
        ReportFace::SansBold => after_alphas + 6,
        ReportFace::SansItalic => after_alphas + 12,
        ReportFace::SansBoldItalic => after_alphas + 18,
    };
    let fonts_used: Vec<ReportFace> = ReportFace::ALL
        .into_iter()
        .filter(|face| !face.is_sans() || !maps[face.index()].is_empty())
        .collect();
    for (index, (used, alphas)) in resources.into_iter().enumerate() {
        let page_id = Ref::new(20 + index as i32 * 2);
        let stream = Ref::new(21 + index as i32 * 2);
        let mut page = pdf.page(page_id);
        page.parent(pages)
            .media_box(pdf_writer::Rect::new(
                0.0,
                0.0,
                media_width as f32,
                media_height as f32,
            ))
            .contents(stream);
        let mut resources = page.resources();
        let mut fonts = resources.fonts();
        for &face in &fonts_used {
            fonts.pair(Name(face.names().0), Ref::new(font_ref(face)));
        }
        fonts.finish();
        if !used.is_empty() {
            let mut x_objects = resources.x_objects();
            for index in used {
                x_objects.pair(Name(image_name(index).as_bytes()), image_ref(index));
            }
        }
        if !alphas.is_empty() {
            let mut states = resources.ext_g_states();
            for alpha in alphas {
                states.pair(Name(alpha_name(alpha).as_bytes()), alpha_ref(alpha));
            }
        }
    }
    for &alpha in &opacities {
        let opacity = f32::from(alpha) / 255.0;
        pdf.ext_graphics(alpha_ref(alpha))
            .non_stroking_alpha(opacity)
            .stroking_alpha(opacity);
    }
    pdf.pages(pages)
        .kids((0..plan.pages.len()).map(|i| Ref::new(20 + i as i32 * 2)))
        .count(plan.pages.len() as i32);
    for &face in &fonts_used {
        embed(&mut pdf, face, font_ref(face), &maps[face.index()]);
    }
    for (index, picture) in images.iter().enumerate() {
        if !embedded.contains(&index) {
            embed_picture(&mut pdf, image_ref(index), picture)?;
        }
    }
    Ok(PdfReport {
        plan,
        bytes: pdf.finish(),
    })
}

fn deflate(samples: &[u8]) -> Result<Vec<u8>, ReportError> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(samples)
        .and_then(|()| encoder.finish())
        .map_err(|e| {
            ReportError::unsupported(format!("A report picture could not be encoded: {e}"))
        })
}

/// An 8-bit DeviceRGB image. Transparency becomes a DeviceGray soft mask over
/// the straight color samples, so nothing is premultiplied twice or painted
/// over a white box. The mask, when present, is the next object number.
fn embed_picture(pdf: &mut Pdf, id: Ref, picture: &Picture) -> Result<(), ReportError> {
    let (pixels, _) = picture.rgba.as_chunks::<4>();
    let color = deflate(
        &pixels
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect::<Vec<_>>(),
    )?;
    let mask = if picture.opaque {
        None
    } else {
        Some(deflate(&pixels.iter().map(|p| p[3]).collect::<Vec<_>>())?)
    };
    let (width, height) = (picture.width as i32, picture.height as i32);
    let mut image = pdf.image_xobject(id, &color);
    image.filter(Filter::FlateDecode);
    image.width(width).height(height).bits_per_component(8);
    image.color_space().device_rgb();
    if mask.is_some() {
        image.s_mask(Ref::new(id.get() + 1));
    }
    image.finish();
    if let Some(mask) = mask {
        let mut alpha = pdf.image_xobject(Ref::new(id.get() + 1), &mask);
        alpha.filter(Filter::FlateDecode);
        alpha.width(width).height(height).bits_per_component(8);
        alpha.color_space().device_gray();
    }
    Ok(())
}

/// Stage beside the destination and atomically replace only a complete PDF.
/// Cancellation/validation happen before this function. Failed writes leave the
/// previous destination intact and tempfile removes the staging file.
pub fn save_pdf(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_file(path, bytes)
}

/// What [`save_pdf_if`] expects at its path when it puts the new file
/// there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expected<'a> {
    /// No file: one that appeared meanwhile is kept, and the save fails.
    Absent,
    /// The file as it was read, these bytes: one that holds anything else
    /// is kept, and the save fails.
    Read(&'a [u8]),
}

/// Whether the file at `path` holds exactly `bytes`, read in pieces and
/// stopped at the first difference.
fn file_holds(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut piece = vec![0; 1 << 16];
    let mut at = 0;
    loop {
        let read = file.read(&mut piece)?;
        if read == 0 {
            return Ok(at == bytes.len());
        }
        if bytes.get(at..at + read) != Some(&piece[..read]) {
            return Ok(false);
        }
        at += read;
    }
}

/// [`save_pdf`], only over what `expected` names (any file without it).
/// The check is made just before the staged file is put in place; no
/// rename compares and replaces at once, so another program that writes
/// the file in that instant can still lose its change.
pub(crate) fn save_pdf_if(
    path: &Path,
    bytes: &[u8],
    expected: Option<&Expected<'_>>,
) -> std::io::Result<()> {
    replace_file_if(path, bytes, expected)
}

/// Write `bytes` to `path` as [`save_pdf`] does: staged beside it, then
/// renamed over it only once complete (Export Field Contents too). The
/// file gets a new file's permissions (the user's umask applies, not a
/// temporary file's owner-only ones); a file it replaces keeps its own,
/// and until the staged file has them it stays owner-only, so a private
/// file's new contents are never readable by others on the way.
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_file_if(path, bytes, None)
}

/// [`replace_file`], put in place only as [`save_pdf_if`] says.
fn replace_file_if(
    path: &Path,
    bytes: &[u8],
    expected: Option<&Expected<'_>>,
) -> std::io::Result<()> {
    let existing = std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|m| m.permissions());
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // A replacement keeps tempfile's owner-only default until it is
        // given the old file's permissions.
        if existing.is_none() {
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
    }
    let mut temp = builder.tempfile_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    if let Some(permissions) = existing {
        temp.as_file().set_permissions(permissions)?;
    }
    match expected {
        None => temp.persist(path).map(drop).map_err(|e| e.error),
        // Linked or renamed in only where nothing is.
        Some(Expected::Absent) => temp.persist_noclobber(path).map(drop).map_err(|e| e.error),
        Some(Expected::Read(bytes)) => {
            if !file_holds(path, bytes)? {
                return Err(std::io::Error::other(
                    "the file changed while it was being appended to; it was left as it is",
                ));
            }
            temp.persist(path).map(drop).map_err(|e| e.error)
        }
    }
}

/// The one field turn observed in a printed picture (layout-model.md
/// 6.5). The binding and picture stream are checked when reading the row.
fn clockwise_picture(object: &LayoutObject) -> bool {
    object.kind() == ObjectKind::Field
        && object.rotation == 0
        && object.graphic_format == Some(GraphicFormat(7))
        && object
            .style
            .as_ref()
            .and_then(om_layout::ObjectStyle::local_rotation)
            == Some(2700)
}

/// The definition of a field a report shows, or why the report refuses it
/// before any value is read.
pub(crate) fn field_def<'s>(
    schema: &'s om_data::host::CalcSchema,
    field: om_data::runtime::FieldRef,
    object: &LayoutObject,
) -> Result<&'s om_data::host::FieldDef, ReportError> {
    let def = schema
        .field(field.occurrence, field.field)
        .ok_or_else(|| ReportError {
            code: 102,
            message: "A report field is missing".into(),
        })?;
    if clockwise_picture(object) && def.value_type != om_data::calc::ValueType::Container {
        return Err(ReportError::unsupported(
            "Only a container picture can print in a rotated field",
        ));
    }
    // A container field object prints its data
    // ([`ReportContent::container`]); a merge field has no text for it.
    if def.value_type == om_data::calc::ValueType::Container && object.kind() != ObjectKind::Field {
        return Err(ReportError::unsupported(
            "Container merge fields in reports are unsupported",
        ));
    }
    Ok(def)
}

/// A piece of a report object's text that its content fills in.
pub(crate) enum Piece<'t> {
    /// A field object's field, or a merge field: its value, presented.
    Field(om_data::runtime::FieldRef),
    /// A text or button object's label, or a merge text's literal run: the
    /// text with its merge variables and layout symbols filled in as
    /// Browse fills them in (`om_data::host::layout::merge_text`), on the
    /// record and in the portal row the content is for. What reports
    /// refuse of them is refused before ([`merged_refusal`]), and
    /// `{{PageNumber}}` is numbered already ([`on_page`]).
    Literal(&'t str),
}

/// Whether `text` holds what [`Piece::Literal`] fills in, so its content
/// needs evaluating: a merge variable, a symbol Browse shows, or a layout
/// calculation.
pub(crate) fn merges(text: &str) -> bool {
    use om_data::host::layout::{merged, Merged};
    merged(text).any(|piece| {
        matches!(
            piece,
            Merged::Variable(_) | Merged::Symbol(_) | Merged::Calculation(_)
        )
    })
}

/// Why a report that a script prints (Save Records as PDF, Print) refuses
/// `text`, a [`Piece::Literal`], if it contains a merge variable.
pub(crate) fn script_printed(text: &str) -> Result<(), ReportError> {
    use om_data::host::layout::{merged, Merged};
    match merged(text).any(|piece| matches!(piece, Merged::Variable(_))) {
        true => Err(ReportError::unsupported(
            "Merge variables in reports a script prints are unsupported",
        )),
        false => Ok(()),
    }
}

/// Resolve the shared report field/merge binding contract. The caller supplies
/// read-only per-record calculation and display formatting.
pub(crate) fn object_text(
    object: &LayoutObject,
    origin: u64,
    schema: &om_data::host::CalcSchema,
    mut piece_text: impl FnMut(Piece<'_>) -> Result<String, ReportError>,
) -> Result<ReportText, ReportError> {
    use om_data::formula::Names;
    use om_data::runtime::FieldRef;
    use om_layout::TextRun;
    if object.kind() == ObjectKind::Field {
        let field = object
            .field_obj
            .as_ref()
            .ok_or_else(|| ReportError::unsupported("A report field has no binding"))?;
        if matches!(field.display_type, 4 | 5) {
            return Err(ReportError::unsupported(
                "Radio sets and container controls in reports are unsupported",
            ));
        }
        let spec = field
            .field_spec
            .as_ref()
            .ok_or_else(|| ReportError::unsupported("A report field has no binding"))?;
        let occurrence = om_layout::occurrence_id(spec.table_key)
            .ok_or_else(|| ReportError::unsupported("A report field occurrence is invalid"))?;
        let id = spec
            .field_id()
            .ok_or_else(|| ReportError::unsupported("A report field key is invalid"))?;
        let target = FieldRef {
            occurrence,
            field: id,
            repetition: spec.repetition.max(1) as u32,
        };
        if field.shows_multiple_repetitions() {
            let def = field_def(schema, target, object)?;
            if target.repetition > def.repetitions
                || def.value_type == om_data::calc::ValueType::Container
                || def.summary.is_some()
            {
                return Err(ReportError::unsupported(
                    "Unsupported repetition or field type in a repeating report field",
                ));
            }
        }
        if checkbox::is_set(object) {
            checkbox::validate(schema, object)?;
        }
        return piece_text(Piece::Field(target)).map(Into::into);
    }
    if object.text_runs.is_empty() {
        return piece_text(Piece::Literal(object.text.as_deref().unwrap_or_default()))
            .map(Into::into);
    }
    let mut text = ReportText::default();
    for run in &object.text_runs {
        match run {
            TextRun::Literal(literal) => text.value.push_str(&piece_text(Piece::Literal(literal))?),
            TextRun::MergeField(name) => {
                let (occurrence, name) = match name.split_once("::") {
                    Some((to, name)) => (
                        schema.names().find_occurrence(to).ok_or_else(|| {
                            ReportError::unsupported("A report merge occurrence is missing")
                        })?,
                        name,
                    ),
                    None => (origin, name.as_str()),
                };
                let field = schema
                    .names()
                    .find_field(occurrence, name)
                    .ok_or_else(|| ReportError::unsupported("A report merge field is missing"))?;
                let start = text.value.len();
                text.value.push_str(&piece_text(Piece::Field(FieldRef {
                    occurrence,
                    field,
                    repetition: 1,
                }))?);
                text.fields.push(start..text.value.len());
            }
        }
    }
    Ok(text)
}

#[cfg(test)]
pub(crate) mod tests {
    //! Anonymous synthetic pictures, generated here, and the pixels both
    //! backends must show for them.
    use super::*;

    /// A field's replacement can add paragraphs. Neither its stored
    /// length nor a search for the next line break locates the next run.
    #[test]
    fn report_weights_follow_merge_fields_across_paragraphs() {
        use om_data::calc::{Locale, ValueType};
        use om_data::host::{CalcSchema, FieldDef};
        use om_layout::{CharacterStyle, StyledRun, StyledText};

        let mut schema = CalcSchema::new("Test", Locale::en_us());
        schema.add_table(5, "Rows");
        schema.add_occurrence(5, "Rows", 5);
        schema.add_field(5, FieldDef::data(1, "Name", ValueType::Text));
        let token = "<<\x01\x01\x0a0001050101>>";
        let split = token.len() + 1;
        let source = format!("{token}\r{token} end");
        let mut object = LayoutObject {
            object_type: 2,
            text: Some(source.clone()),
            rich_text: Some(StyledText {
                character_runs: vec![
                    StyledRun {
                        range: 0..split,
                        style: CharacterStyle {
                            font_id: Some(1),
                            font_family: Some("Arial".into()),
                            faces: Some(256),
                            face_mask: Some(256),
                            raw: vec![0, 17, 0, 1, 1, 0, 0, 12, 0, 0, 0, 255, 0],
                            ..Default::default()
                        },
                    },
                    StyledRun {
                        range: split..source.len(),
                        style: CharacterStyle {
                            font_id: Some(2),
                            font_family: Some("Arial".into()),
                            raw: vec![0, 1, 0, 2, 0, 0, 0, 12, 0, 0, 0, 255, 0],
                            ..Default::default()
                        },
                    },
                ],
                text: source,
                ..Default::default()
            }),
            ..Default::default()
        };
        object.resolve_merge_fields(&["Name".into(), "Name".into()]);
        let mut values = ["Zoë\r\nJr.", ""].into_iter();
        let text = object_text(&object, 5, &schema, |piece| {
            Ok(match piece {
                Piece::Literal(s) => s.to_owned(),
                Piece::Field(_) => values.next().unwrap().to_owned(),
            })
        })
        .unwrap();
        let layout = Layout::default();
        let bounds = at(0.0, 0.0, 200.0, 90.0).unwrap();
        let render = |object: &LayoutObject, text: &ReportText| {
            let style = text_box_style(&layout, object, &[])?;
            prepare_object_text(
                &layout,
                object,
                text,
                &bounds,
                &style,
                Overflow::Refuse,
                &[],
            )
        };
        let lines = render(&object, &text).unwrap().0;
        let drawn: Vec<_> = lines
            .iter()
            .map(|l| (l.glyphs.iter().map(|g| g.2).collect::<String>(), l.face))
            .collect();
        assert_eq!(
            drawn,
            [
                ("Zoë".into(), ReportFace::SansBold),
                ("Jr.".into(), ReportFace::SansBold),
                (" end".into(), ReportFace::Sans),
            ]
        );
        // A flattened source has lost the replacement boundaries.
        assert_eq!(
            render(&object, &text.value.clone().into())
                .unwrap_err()
                .code,
            3
        );
        // A change of font ID alone is ambiguous even at a paragraph break.
        let mut aliases = object.clone();
        let other = &mut aliases.rich_text.as_mut().unwrap().character_runs[1].style;
        other.faces = Some(256);
        other.face_mask = Some(256);
        other.raw[1] |= 0x10;
        other.raw[4] |= 1;
        assert_eq!(render(&aliases, &text).unwrap_err().code, 3);
        // A real change of weight within one displayed line still refuses.
        let rich = object.rich_text.as_mut().unwrap();
        rich.character_runs[0].range.end = rich.text.len() - 1;
        rich.character_runs[1].range.start = rich.text.len() - 1;
        assert_eq!(render(&object, &text).unwrap_err().code, 3);
    }

    /// A conditional save (an append's) puts its file in place only over
    /// the file it read, or where there is none, and otherwise keeps what
    /// is there and leaves no staged file behind.
    #[test]
    fn a_conditional_save_keeps_a_file_that_changed_or_appeared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.pdf");
        save_pdf_if(&path, b"one", Some(&Expected::Absent)).unwrap();
        assert!(save_pdf_if(&path, b"two", Some(&Expected::Absent)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        // Replaced by other bytes of the same size: still a change.
        std::fs::write(&path, b"won").unwrap();
        assert!(save_pdf_if(&path, b"three", Some(&Expected::Read(b"one"))).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"won");
        save_pdf_if(&path, b"four", Some(&Expected::Read(b"won"))).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"four");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    use om_layout::pagination::Placement;
    use om_layout::{GraphicObject, ObjectStyle, Property, StyleSet};

    const GREEN: Color = Color {
        red: 0.1,
        green: 0.6,
        blue: 0.2,
        alpha: 1.0,
    };
    const ORANGE: Color = Color {
        red: 1.0,
        green: 0.5,
        blue: 0.0,
        alpha: 1.0,
    };
    pub(crate) const PNG_KEY: u64 = 7;
    pub(crate) const JPEG_KEY: u64 = 8;

    fn encode(image: image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    /// 40 x 10: transparent magenta, red over blue, half-transparent white,
    /// black. Any lost or doubled alpha, or a flip, changes a sampled color.
    pub(crate) fn png() -> Vec<u8> {
        let image = image::RgbaImage::from_fn(40, 10, |x, y| {
            image::Rgba(match x / 10 {
                0 => [255, 0, 255, 0],
                1 if y < 5 => [255, 0, 0, 255],
                1 => [0, 0, 255, 255],
                2 => [255, 255, 255, 128],
                _ => [0, 0, 0, 255],
            })
        });
        encode(image.into(), image::ImageFormat::Png)
    }

    /// 64 x 16 quadrants: red over blue on the left, yellow over black on the
    /// right.
    pub(crate) fn jpeg() -> Vec<u8> {
        let image = image::RgbImage::from_fn(64, 16, |x, y| {
            image::Rgb(match (x < 32, y < 8) {
                (true, true) => [220, 30, 30],
                (true, false) => [30, 30, 220],
                (false, true) => [230, 210, 40],
                (false, false) => [20, 20, 20],
            })
        });
        encode(image.into(), image::ImageFormat::Jpeg)
    }

    /// Neutral static-format vectors: opaque red above blue, and an SVG
    /// with its own colors, alpha and bundled-font text (never an icon tint).
    pub(crate) fn extra_pictures() -> Vec<(u64, LibraryImageFormat, Vec<u8>)> {
        use image::ImageFormat as F;
        let mut result = Vec::new();
        for (index, format, encoded) in [
            (0, LibraryImageFormat::Gif, F::Gif),
            (1, LibraryImageFormat::Bmp, F::Bmp),
            (2, LibraryImageFormat::Tiff, F::Tiff),
            (3, LibraryImageFormat::WebP, F::WebP),
        ] {
            let pixels = image::RgbaImage::from_fn(28, 10, |_, y| {
                image::Rgba(if y < 5 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                })
            });
            result.push((100 + index, format, encode(pixels.into(), encoded)));
        }
        result.push((104, LibraryImageFormat::Svg, br#"<svg xmlns="http://www.w3.org/2000/svg" width="28" height="10"><rect width="28" height="5" fill="red"/><rect y="5" width="28" height="5" fill="blue"/><rect width="2" height="10" fill="white" opacity="0.5"/><text x="2" y="8" font-family="Inter" font-size="6" fill="white">A</text></svg>"#.to_vec()));
        result
    }

    fn filled(color: Color) -> Option<ObjectStyle> {
        Some(ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![om_layout::style::ComponentStyle {
                    component: 1,
                    state: 1,
                    properties: vec![Property {
                        id: 7,
                        color: Some(color),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    /// A frame rounded to 10 points with a 2-point orange border, whose
    /// style alone fills it with library image `key` (a `background-image`
    /// layer, style properties 1, 32-35, 28-31, 20-23 and 24-27).
    pub(crate) fn image_filled(key: u8) -> Option<ObjectStyle> {
        let mut properties = vec![Property {
            id: 1,
            other: vec![om_layout::RawField {
                number: 18,
                value: om_layout::RawValue::Bytes(vec![0x18, key]),
            }],
            ..Default::default()
        }];
        let points = |value| {
            Some(om_layout::Length {
                value,
                unit: 6,
                ..Default::default()
            })
        };
        for side in 0..4 {
            properties.extend([
                Property {
                    id: 32 + side,
                    length: points(10.0),
                    ..Default::default()
                },
                Property {
                    id: 28 + side,
                    length: points(2.0),
                    ..Default::default()
                },
                Property {
                    id: 20 + side,
                    color: Some(ORANGE),
                    ..Default::default()
                },
                Property {
                    id: 24 + side,
                    int: Some(5),
                    ..Default::default()
                },
            ]);
        }
        Some(ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![om_layout::style::ComponentStyle {
                    component: 1,
                    state: 1,
                    properties,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    fn at(left: f64, top: f64, width: f64, height: f64) -> Option<Rect> {
        Some(Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
            ..Default::default()
        })
    }
    fn picture(id: u64, key: u64, bounds: Option<Rect>) -> LayoutObject {
        LayoutObject {
            id,
            object_type: 3,
            bounds,
            graphic: Some(GraphicObject {
                library_key: key,
                // Not interpreted: the bytes' own signature decides.
                pict_format: u32::from_be_bytes(*b"PNGf"),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Add pictures to a layout with the PDF fixture's header (0-80), body
    /// (80-220) and footer (220-260). The header stacks a green frame, the
    /// PNG, a label and an orange patch; storage order is the reverse of that
    /// root order. Each body repeats the JPEG, and beside it a rounded frame
    /// whose style alone fills it with the JPEG; the footer repeats the PNG.
    pub(crate) fn add_pictures(layout: &mut Layout) {
        let label = LayoutObject {
            id: 42,
            object_type: 2,
            text: Some("Logo".into()),
            bounds: at(402.0, 18.0, 36.0, 16.0),
            ..Default::default()
        };
        let mut added = vec![
            LayoutObject {
                id: 40,
                object_type: 5,
                bounds: at(300.0, 8.0, 220.0, 64.0),
                style: filled(GREEN),
                ..Default::default()
            },
            picture(41, PNG_KEY, at(320.0, 16.0, 160.0, 48.0)),
            label,
            LayoutObject {
                id: 43,
                object_type: 5,
                bounds: at(450.0, 44.0, 20.0, 16.0),
                style: filled(ORANGE),
                ..Default::default()
            },
            picture(44, JPEG_KEY, at(360.0, 172.0, 120.0, 36.0)),
            LayoutObject {
                id: 46,
                object_type: 5,
                bounds: at(488.0, 172.0, 44.0, 36.0),
                style: image_filled(JPEG_KEY as u8),
                ..Default::default()
            },
            picture(45, PNG_KEY, at(320.0, 228.0, 72.0, 18.0)),
        ];
        for (index, (key, format, data)) in extra_pictures().into_iter().enumerate() {
            added.push(picture(
                500 + index as u64,
                key,
                at(320.0 + index as f64 * 36.0, 66.0, 28.0, 10.0),
            ));
            layout
                .library_images
                .insert(key, LibraryImage { format, data });
        }
        layout.objects.root.extend(added.iter().map(|o| o.id));
        for object in added {
            layout.objects.objects.insert(0, object);
        }
        for (key, format, data) in [
            (PNG_KEY, LibraryImageFormat::Png, png()),
            (JPEG_KEY, LibraryImageFormat::Jpeg, jpeg()),
        ] {
            layout
                .library_images
                .insert(key, LibraryImage { format, data });
        }
    }

    /// Part-relative layout points and the color each backend must show.
    fn samples(kind: PartKind) -> &'static [(&'static str, f64, f64, [u8; 3], u8)] {
        match kind {
            PartKind::Header => &[
                ("frame", 310.0, 40.0, [25, 153, 51], 14),
                ("transparent PNG band", 340.0, 30.0, [25, 153, 51], 14),
                ("PNG top row (red)", 380.0, 24.0, [255, 0, 0], 14),
                ("PNG bottom row (blue)", 380.0, 56.0, [0, 0, 255], 14),
                ("half-transparent white", 420.0, 50.0, [141, 204, 153], 16),
                ("opaque black", 460.0, 24.0, [0, 0, 0], 14),
                ("patch stacked above PNG", 460.0, 52.0, [255, 127, 0], 14),
                ("GIF red", 340.0, 68.0, [255, 0, 0], 14),
                ("GIF blue", 340.0, 74.0, [0, 0, 255], 14),
                ("BMP red", 376.0, 68.0, [255, 0, 0], 14),
                ("BMP blue", 376.0, 74.0, [0, 0, 255], 14),
                ("TIFF red", 412.0, 68.0, [255, 0, 0], 14),
                ("TIFF blue", 412.0, 74.0, [0, 0, 255], 14),
                ("WebP red", 448.0, 68.0, [255, 0, 0], 14),
                ("WebP blue", 448.0, 74.0, [0, 0, 255], 14),
                ("SVG red", 484.0, 68.0, [255, 0, 0], 14),
                ("SVG blue", 484.0, 74.0, [0, 0, 255], 14),
            ],
            PartKind::Body => &[
                ("JPEG top left", 390.9, 102.1, [220, 30, 30], 40),
                ("JPEG bottom left", 390.9, 120.1, [30, 30, 220], 40),
                ("JPEG top right", 450.9, 102.1, [230, 210, 40], 40),
                ("JPEG bottom right", 450.9, 120.1, [20, 20, 20], 40),
                ("image fill top left", 498.0, 100.0, [220, 30, 30], 40),
                ("image fill bottom right", 524.0, 120.0, [20, 20, 20], 40),
                (
                    "border over the image fill",
                    489.0,
                    114.0,
                    [255, 127, 0],
                    14,
                ),
                ("image fill clipped at a corner", 489.5, 93.5, [255; 3], 14),
            ],
            PartKind::Footer => &[
                ("footer transparent PNG", 329.0, 12.5, [255, 255, 255], 14),
                ("footer PNG red", 347.9, 12.5, [255, 0, 0], 14),
                ("footer PNG blue", 347.9, 21.5, [0, 0, 255], 14),
                ("footer PNG black", 383.9, 12.5, [0, 0, 0], 14),
            ],
            _ => &[],
        }
    }

    /// Check one physical page through `pixel`, which reads the color at a
    /// page point. Returns the number of parts sampled.
    pub(crate) fn assert_pictures(
        layout: &Layout,
        plan: &ReportPlan,
        page: usize,
        what: &str,
        pixel: impl Fn(f64, f64) -> [u8; 3],
    ) -> usize {
        let mut sampled = 0;
        for &Placement { part, top, .. } in &plan.pages[page] {
            let kind = layout.parts[part].kind();
            for &(name, x, y, expected, tolerance) in samples(kind) {
                let (x, y) = (plan.paper.margins.left + x, top + y);
                let actual = pixel(x, y);
                assert!(
                    actual
                        .iter()
                        .zip(expected)
                        .all(|(a, e)| a.abs_diff(e) <= tolerance),
                    "{what} page {}: {name} at ({x}, {y}) is {actual:?}, expected {expected:?}",
                    page + 1
                );
            }
            sampled += usize::from(!samples(kind).is_empty());
        }
        sampled
    }

    /// The same image with an EXIF orientation 6 (rotate 90 degrees clockwise)
    /// APP1 segment, which Browse's loader applies.
    fn rotated_jpeg() -> Vec<u8> {
        let jpeg = jpeg();
        let mut exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01".to_vec();
        exif.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0, 0]);
        let mut rotated = jpeg[..2].to_vec();
        rotated.extend_from_slice(&[0xff, 0xe1]);
        rotated.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        rotated.extend_from_slice(&exif);
        rotated.extend_from_slice(&jpeg[2..]);
        rotated
    }

    /// Preview's pictures draw an SVG apart: reads are pending (code -1)
    /// while the drawing thread runs, the finished drawing calls for a
    /// repaint, and the next read takes its picture, the one PDF and
    /// Print's pictures draw in line; then it is kept like any other.
    #[test]
    fn preview_draws_svg_pictures_apart_and_reads_them_pending_meanwhile() {
        let mut layout = Layout::default();
        layout.library_images.insert(
            77,
            LibraryImage {
                format: LibraryImageFormat::Svg,
                data: br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red"/></svg>"#.to_vec(),
            },
        );
        let object = picture(1, 77, at(0.0, 0.0, 8.0, 8.0));
        let in_line = Pictures::default().get(&layout, &object, 1.0).unwrap();
        let apart = Pictures::drawn_apart();
        let (sender, repaint) = std::sync::mpsc::channel();
        apart.on_drawn(|| {
            Arc::new(move || {
                let _ = sender.send(());
            })
        });
        assert_eq!(apart.get(&layout, &object, 1.0).unwrap_err().code, -1);
        repaint
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("drawn");
        let drawn = apart.get(&layout, &object, 1.0).unwrap();
        assert_eq!(
            (drawn.width, drawn.height, &drawn.rgba),
            (in_line.width, in_line.height, &in_line.rgba)
        );
        assert!(Arc::ptr_eq(
            &apart.get(&layout, &object, 1.0).unwrap(),
            &drawn
        ));
        assert!(repaint.try_recv().is_err());
    }

    /// A drawing that panics is its picture's error rather than pending
    /// for ever. A drawing under way when the pictures are cleared is not
    /// kept, and the same picture asked for after the clear is drawn anew
    /// rather than waiting for it; the session is told when each ends.
    #[test]
    fn drawings_apart_end_in_an_error_or_are_drawn_anew_after_a_clear() {
        let drawing = Drawing::default();
        let (sender, repaint) = std::sync::mpsc::channel();
        drawing.on_drawn(|| {
            Arc::new(move || {
                let _ = sender.send(());
            })
        });
        let image = LibraryImage {
            format: LibraryImageFormat::Svg,
            data: b"<svg/>".to_vec(),
        };
        let wait = std::time::Duration::from_secs(30);
        let panicking = ApartKey::Picture((1, None));
        let pending = drawing.take_or_start(panicking, &image, |_| panic!("drawing"));
        assert_eq!(pending.unwrap_err().code, -1);
        repaint.recv_timeout(wait).expect("drawn");
        let failed = drawing.take_or_start(panicking, &image, |_| unreachable!());
        assert_eq!(failed.unwrap_err().code, 3);
        let cleared = ApartKey::Picture((2, None));
        let (started, under_way) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let pending = drawing.take_or_start(cleared, &image, move |_| {
            let _ = started.send(());
            let _ = gate.recv();
            Err(ReportError::unsupported("before the clear"))
        });
        assert_eq!(pending.unwrap_err().code, -1);
        under_way.recv_timeout(wait).expect("under way");
        drawing.clear();
        let anew = drawing.take_or_start(cleared, &image, |_| {
            Err(ReportError::unsupported("after the clear"))
        });
        assert_eq!(anew.unwrap_err().code, -1);
        release.send(()).unwrap();
        // The cleared drawing ends untaken, then the new one is kept.
        repaint.recv_timeout(wait).expect("cleared drawing ended");
        repaint.recv_timeout(wait).expect("new drawing ended");
        let drawn = drawing.take_or_start(cleared, &image, |_| unreachable!());
        assert_eq!(drawn.unwrap_err().message, "after the clear");
    }

    /// A container photo is kept at 300 pixels an inch of the size it
    /// prints at: a 72-point frame takes 300 pixels at 100%, the source's
    /// 1,200 at 400% and 150 at 50% (Page Setup's scale, #112).
    #[test]
    fn container_photos_keep_their_detail_at_the_size_they_print() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(1200, 1200, image::Rgba([0, 0, 255, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        for (scale, side) in [(1.0, 300), (4.0, 1200), (0.5, 150)] {
            let (picture, _) =
                decode_container_picture(&png, GraphicFormat(7), (72.0, 72.0), scale, false)
                    .unwrap();
            assert_eq!((picture.width, picture.height), (side, side), "{scale}");
        }
    }

    #[test]
    fn pictures_decode_like_browse_and_never_reuse_another_layouts_bytes() {
        // Browse's loader premultiplies the same oriented straight samples.
        let mut vectors = vec![
            (LibraryImageFormat::Png, png(), [40, 10]),
            (LibraryImageFormat::Jpeg, jpeg(), [64, 16]),
            (LibraryImageFormat::Jpeg, rotated_jpeg(), [16, 64]),
        ];
        vectors.extend(
            extra_pictures()
                .into_iter()
                .filter(|(_, format, _)| *format != LibraryImageFormat::Svg)
                .map(|(_, format, data)| (format, data, [28, 10])),
        );
        for (format, data, size) in vectors {
            let decoded = decode_picture(
                1,
                &LibraryImage {
                    format,
                    data: data.clone(),
                },
            )
            .unwrap();
            let browse = egui_extras::image::load_image_bytes(&data).unwrap();
            assert_eq!([decoded.width as usize, decoded.height as usize], size);
            assert_eq!(
                egui::ColorImage::from_rgba_unmultiplied(size, &decoded.rgba),
                browse
            );
            assert_eq!(decoded.opaque, format != LibraryImageFormat::Png);
        }

        // A numeric key decodes once per identical image, and a key reused
        // with other bytes (another file, layout or snapshot) is decoded anew.
        let mut first = Layout::default();
        add_pictures(&mut first);
        let mut second = first.clone();
        second.library_images.insert(
            PNG_KEY,
            LibraryImage {
                format: LibraryImageFormat::Jpeg,
                data: jpeg(),
            },
        );
        let object = first.objects.get(41).unwrap().clone();
        let pictures = Pictures::default();
        let decoded = pictures.get(&first, &object, 1.0).unwrap();
        assert!(Arc::ptr_eq(
            &decoded,
            &pictures.get(&first, &object, 1.0).unwrap()
        ));
        let reused = pictures.get(&second, &object, 1.0).unwrap();
        assert_eq!((reused.width, reused.height), (64, 16));
        assert_eq!(
            pictures.get(&first, &object, 1.0).unwrap().rgba,
            decoded.rgba
        );

        // SVG cache identity includes the raster size as well as source bytes.
        let small = first.objects.get(504).unwrap().clone();
        let mut large = small.clone();
        large.bounds.as_mut().unwrap().right += 28.0;
        let small_image = pictures.get(&first, &small, 1.0).unwrap();
        let large_image = pictures.get(&first, &large, 1.0).unwrap();
        assert_eq!((small_image.width, small_image.height), (112, 40));
        assert_eq!((large_image.width, large_image.height), (224, 40));
        assert!(
            small_image
                .rgba
                .chunks_exact(4)
                .any(|p| p[3] == 255 && p[0] > 120 && p[1] > 120 && p[2] > 120),
            "SVG includes its untinted half-white stripe"
        );
        // Text in a family that is not bundled falls back to a bundled one,
        // and ordinary layers and filters draw.
        let svg = |body: &str, size: u32| {
            let data = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{size}" height="{size}">{body}</svg>"#
            );
            decode_picture(
                9,
                &LibraryImage {
                    format: LibraryImageFormat::Svg,
                    data: data.into_bytes(),
                },
            )
        };
        for family in ["Helvetica", "serif", "monospace"] {
            let text = svg(
                &format!(r#"<rect width="40" height="40" fill="red"/><text x="1" y="30" font-family="{family}" font-size="30" fill="white">W</text>"#),
                40,
            )
            .unwrap();
            assert!(
                text.rgba
                    .chunks_exact(4)
                    .any(|p| p[0] > 200 && p[1] > 200 && p[2] > 200),
                "{family} text drawn"
            );
        }
        let layers = r#"<defs><filter id="f"><feGaussianBlur stdDeviation="2"/><feOffset dx="2"/><feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge></filter></defs>"#.to_owned()
            + &r#"<rect width="200" height="200" fill="blue" opacity="0.5"/>"#.repeat(5)
            + r#"<g filter="url(#f)"><rect x="20" y="20" width="100" height="100"/></g>"#;
        assert!(svg(&layers, 200).is_ok());

        // What reports do not draw refuses before the tree is built: images,
        // references outside the picture and entities. What only exhausts
        // memory or time is the worker's to contain (tests/svg_worker.rs).
        for (body, reason) in [
            (
                r#"<image href="/not-a-report-resource.png" width="10" height="10"/>"#,
                "images",
            ),
            (
                r##"<use xlink:href="other.svg#a"/>"##,
                "outside the picture",
            ),
            (
                r##"<filter id="f"><feImage href="data:image/png;base64,AA"/></filter>"##,
                "outside the picture",
            ),
        ] {
            let error = svg(body, 256).unwrap_err();
            assert!(
                error.message.contains(reason),
                "{reason}: {}",
                error.message
            );
        }
        let entities = br#"<!DOCTYPE svg [<!ENTITY a "aaaaaaaa">]><svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><desc>&a;&a;</desc></svg>"#;
        let error = decode_picture(
            9,
            &LibraryImage {
                format: LibraryImageFormat::Svg,
                data: entities.to_vec(),
            },
        )
        .unwrap_err();
        assert!(error.message.contains("entity"), "{}", error.message);
        // A tiny GIF header cannot request an enormous decoded allocation.
        assert!(decode_picture(
            9,
            &LibraryImage {
                format: LibraryImageFormat::Gif,
                data: b"GIF89a\xff\xff\xff\xff\x00\x00\x00".to_vec()
            }
        )
        .is_err());

        // Missing, damaged and unsupported images refuse with a reason.
        for (image, reason) in [
            (None, "is missing"),
            (
                Some((LibraryImageFormat::Png, png()[..40].to_vec())),
                "could not be decoded",
            ),
            (
                Some((LibraryImageFormat::Gif, b"GIF89a".to_vec())),
                "could not be decoded",
            ),
        ] {
            let mut layout = first.clone();
            layout.library_images.remove(&PNG_KEY);
            if let Some((format, data)) = image {
                layout
                    .library_images
                    .insert(PNG_KEY, LibraryImage { format, data });
            }
            let error = Pictures::default().get(&layout, &object, 1.0).unwrap_err();
            assert!(error.message.contains(reason), "{}", error.message);
        }
    }
}
