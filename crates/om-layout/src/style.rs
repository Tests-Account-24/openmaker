//! File-contained theme styles and their property cascade.
//!
//! Property ids, component ids and inheritance follow `docs/re/layout-model.md`.
//! Unsupported property payloads remain in `other`; they are never discarded.
use crate::wire::{push_varints, Error, Fields, Merged, RawField, RawValue, Result, Value};

/// FileMaker stores object rotation in the local style (layout-model.md 3).
pub(crate) const ROTATION: i32 = 613;
const BOX_SHADOW: i32 = 122;
// There is no need to allocate an unbounded resolved shadow list from a file.
const MAX_BOX_SHADOWS: usize = 16;
/// `background-image` (layout-model.md 6.5): a list of image layers.
const BACKGROUND_IMAGE: i32 = 1;
/// Layers past these lie under the first ones; a file need not make more.
/// Neither drawing nor loading reads them, so a long list costs nothing.
const MAX_BACKGROUND_IMAGES: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Color {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub alpha: f32,
}
impl Color {
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        for f in Fields::new(buf, "ColorValue") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Fixed32(v)) => out.red = f32::from_bits(v),
                (2, Value::Fixed32(v)) => out.green = f32::from_bits(v),
                (3, Value::Fixed32(v)) => out.blue = f32::from_bits(v),
                (4, Value::Fixed32(v)) => out.alpha = f32::from_bits(v),
                _ => {}
            }
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Length {
    pub value: f64,
    pub unit: i32,
    pub auto_value: i32,
    pub other: Vec<RawField>,
}
impl Length {
    /// The length in points, when it is an absolute one (layout-model.md
    /// 6.6: none, pt and px are taken as points; cm, in, mm and pica are
    /// converted). `None` for a relative unit (`%`, `em`, `line`), an
    /// automatic value other than the plain 0 or 1 classic layouts write, or
    /// a value that is not finite.
    pub fn points(&self) -> Option<f64> {
        // Classic layouts explicitly write 1 alongside a concrete point
        // size (for example 8 or 9 pt). Zero is also used by modern themes.
        // Other automatic keywords do not supply an absolute length.
        if !matches!(self.auto_value, 0 | 1) {
            return None;
        }
        let points = match self.unit {
            0 | 6 | 8 => self.value,
            2 => self.value * 72.0 / 2.54,
            3 => self.value * 72.0,
            4 => self.value * 72.0 / 25.4,
            5 => self.value * 12.0,
            _ => return None,
        };
        points.is_finite().then_some(points)
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        for f in Fields::new(buf, "LengthValue") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Fixed64(v)) => out.value = f64::from_bits(v),
                (2, Value::Varint(v)) => out.unit = v as i32,
                (3, Value::Varint(v)) => out.auto_value = v as i32,
                _ => out.other.push(f.into()),
            }
        }
        Ok(out)
    }
}

/// One entry of a stored `BoxShadow` list (Style.proto, layout-model.md 6.6).
/// The containing property still holds the original bytes in `other`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoxShadow {
    pub kind: i32,
    pub inset: bool,
    pub color: Option<Color>,
    pub offset: [Option<Length>; 2],
    pub blur: Option<Length>,
    pub spread: Option<Length>,
}

impl BoxShadow {
    fn decode(buf: &[u8]) -> Result<Self> {
        let mut shadow = Self::default();
        let mut color = Merged::default();
        let mut lengths: [Merged<'_>; 4] = std::array::from_fn(|_| Merged::default());
        for field in Fields::new(buf, "BoxShadow") {
            let field = field?;
            match (field.number, field.value) {
                (1, Value::Varint(v)) => shadow.kind = v as i32,
                (2, Value::Varint(v)) => shadow.inset = v != 0,
                (3, Value::Bytes(v)) => color.push(v),
                (4..=7, Value::Bytes(v)) => lengths[(field.number - 4) as usize].push(v),
                _ => {}
            }
        }
        shadow.color = color.decode(Color::decode)?;
        let [x, y, blur, spread] = lengths.map(|length| length.decode(Length::decode));
        shadow.offset = [x?, y?];
        shadow.blur = blur?;
        shadow.spread = spread?;
        Ok(shadow)
    }
}

/// `Image` (Style.proto, layout-model.md 6.6): what a property's
/// `imageVal` (field 12, as `border-image-source` stores one) or each entry
/// of its `backgroundImageVal` list (field 18, `background-image`) holds.
/// The property keeps the stored bytes in `other`; this reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Image {
    /// Field 1, `None` when not stored. 0 is none; the values of a
    /// gradient and of an image are unmeasured.
    pub kind: Option<i32>,
    /// The file library item `[31, 5, key]` the image shows
    /// (library-images.md), 0 for none: the last `libraryKey` (field 3)
    /// stored, as protobuf reads a repeated scalar.
    pub library_key: u64,
    /// Whether any stored `libraryKey` is nonzero. A later 0 hides the
    /// image, but an edit that copies or drops it still counts it as a use
    /// ([`StyleSet::names_library`]).
    pub names_library: bool,
}
impl Image {
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        for f in Fields::new(buf, "Image") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Varint(v)) => out.kind = Some(v as i32),
                (3, Value::Varint(v)) => {
                    out.library_key = v;
                    out.names_library |= v != 0;
                }
                // A key that does not read may still name a library item.
                (3, _) => {
                    return Err(Error {
                        message: "Image",
                        offset: 0,
                        reason: "libraryKey is not a varint",
                    })
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// The library item the image draws: its key, unless its type is
    /// stored as none (0). A message with a key and no type draws it.
    pub fn shown_key(&self) -> Option<u64> {
        (self.kind != Some(0) && self.library_key != 0).then_some(self.library_key)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Property {
    pub id: i32,
    pub inherited: bool,
    pub int: Option<i32>,
    pub string: Option<String>,
    pub color: Option<Color>,
    pub length: Option<Length>,
    pub other: Vec<RawField>,
}
fn string(b: &[u8], message: &'static str) -> Result<String> {
    String::from_utf8(b.to_vec()).map_err(|_| Error {
        message,
        offset: 0,
        reason: "invalid UTF-8 string",
    })
}
impl Property {
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        let mut color = Merged::default();
        let mut length = Merged::default();
        for f in Fields::new(buf, "Property") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Varint(v)) => out.id = v as i32,
                (2, Value::Varint(v)) => out.inherited = v != 0,
                (3, Value::Varint(v)) => out.int = Some(v as i32),
                (4, Value::Bytes(b)) => out.string = Some(string(b, "Property")?),
                (5, Value::Bytes(b)) => {
                    color.push(b);
                    if Fields::new(b, "ColorValue").any(|f| {
                        !matches!(
                            f,
                            Ok(crate::wire::Field {
                                number: 1..=4,
                                value: Value::Fixed32(_)
                            })
                        )
                    }) {
                        out.other.push(f.into())
                    }
                }
                (6, Value::Bytes(b)) => length.push(b),
                _ => out.other.push(f.into()),
            }
        }
        out.color = color.decode(Color::decode)?;
        out.length = length.decode(Length::decode)?;
        Ok(out)
    }

    /// `coordVal` (field 13), kept undecoded in [`Self::other`] so that
    /// the property re-encodes byte for byte. `None` without one, or when
    /// it does not decode.
    pub fn coord(&self) -> Option<Coord> {
        let mut merged = Merged::default();
        for field in &self.other {
            if let (13, RawValue::Bytes(bytes)) = (field.number, &field.value) {
                merged.push(bytes);
            }
        }
        merged.decode(Coord::decode).ok().flatten()
    }

    /// A corner radius in points (properties 32-35, layout-model.md 6.5):
    /// a length, or a `coordVal` whose horizontal and vertical radii are
    /// the same absolute length, as the starter solutions' themes store
    /// them (`0pt 0pt` for square corners). `None` for a relative unit, an
    /// automatic value, an elliptical corner (two different radii), or a
    /// property holding neither value.
    pub fn radius_points(&self) -> Option<f64> {
        if let Some(length) = &self.length {
            return length.points();
        }
        let coord = self.coord()?;
        let x = coord.x.as_ref()?.points()?;
        let y = coord.y.as_ref()?.points()?;
        (x == y).then_some(x)
    }

    /// The images the property holds, kept undecoded in [`Self::other`]:
    /// its `imageVal` (field 12) and each entry of its `backgroundImageVal`
    /// list (18), in stored order. One that does not decode, or is not a
    /// message, is an error.
    pub fn images(&self) -> impl Iterator<Item = Result<Image>> + '_ {
        self.other
            .iter()
            .filter_map(|field| match (field.number, &field.value) {
                (12 | 18, RawValue::Bytes(bytes)) => Some(Image::decode(bytes)),
                (12 | 18, _) => Some(Err(Error {
                    message: "Property",
                    offset: 0,
                    reason: "image is not a message",
                })),
                _ => None,
            })
    }

    /// The library items its first 16 images draw ([`Image::shown_key`]),
    /// the first on top: the `background-image` layers Browse paints and the
    /// images the layout loads (`library::decode_images`), so a layer past
    /// the cap costs nothing. Gradients, none and images that do not read
    /// draw none.
    pub(crate) fn library_images(&self) -> impl Iterator<Item = u64> + '_ {
        self.images()
            .take(MAX_BACKGROUND_IMAGES)
            .filter_map(|image| image.ok()?.shown_key())
    }

    /// Style.proto field 19. Keep the source bytes for unchanged writes.
    fn box_shadows(&self) -> Vec<BoxShadow> {
        let mut shadows = Vec::new();
        for field in &self.other {
            if let (19, RawValue::Bytes(bytes)) = (field.number, &field.value) {
                if shadows.len() == MAX_BOX_SHADOWS {
                    return Vec::new();
                }
                let Ok(shadow) = BoxShadow::decode(bytes) else {
                    return Vec::new();
                };
                shadows.push(shadow);
            }
        }
        shadows
    }
}

/// `Coord` (`Style.proto`): a horizontal and a vertical length. A corner
/// radius stores its two radii this way (`Property.coordVal`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Coord {
    pub x: Option<Length>,
    pub y: Option<Length>,
}
impl Coord {
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let (mut x, mut y) = (Merged::default(), Merged::default());
        for f in Fields::new(buf, "Coord") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Bytes(b)) => x.push(b),
                (2, Value::Bytes(b)) => y.push(b),
                _ => {}
            }
        }
        Ok(Self {
            x: x.decode(Length::decode)?,
            y: y.decode(Length::decode)?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComponentStyle {
    pub component: i32,
    pub state: i32,
    pub properties: Vec<Property>,
    pub other: Vec<RawField>,
}
impl ComponentStyle {
    fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        for f in Fields::new(buf, "ComponentStatePropSet") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Varint(v)) => out.component = v as i32,
                (2, Value::Varint(v)) => out.state = v as i32,
                (3, Value::Bytes(b)) => {
                    for p in Fields::new(b, "PropertySet") {
                        let p = p?;
                        if let (1, Value::Bytes(b)) = (p.number, p.value) {
                            out.properties.push(Property::decode(b)?)
                        } else {
                            out.other.push(p.into())
                        }
                    }
                }
                _ => out.other.push(f.into()),
            }
        }
        Ok(out)
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleSet {
    pub components: Vec<ComponentStyle>,
    pub other: Vec<RawField>,
}
impl StyleSet {
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        for f in Fields::new(buf, "StyleSet") {
            let f = f?;
            if let (1, Value::Bytes(b)) = (f.number, f.value) {
                out.components.push(ComponentStyle::decode(b)?)
            } else {
                out.other.push(f.into())
            }
        }
        Ok(out)
    }

    /// Every image a property of these styles holds ([`Property::images`]),
    /// in any component and state.
    pub fn images(&self) -> impl Iterator<Item = Result<Image>> + '_ {
        self.components
            .iter()
            .flat_map(|component| &component.properties)
            .flat_map(Property::images)
    }

    /// Whether a property of these styles may show an item of the file's
    /// library: an image that names one ([`Image::names_library`]), drawn
    /// or not, or one that does not read. Unlike drawing, this checks every
    /// image, as the layout edit refusals rely on it.
    pub fn names_library(&self) -> bool {
        self.images()
            .any(|image| image.map_or(true, |image| image.names_library))
    }

    /// The library items each property's images draw
    /// ([`Property::library_images`]).
    pub(crate) fn library_images(&self) -> impl Iterator<Item = u64> + '_ {
        self.components
            .iter()
            .flat_map(|component| &component.properties)
            .flat_map(Property::library_images)
    }

    fn property(&self, component: i32, state: i32, id: i32) -> Option<&Property> {
        self.components
            .iter()
            .rev()
            .filter(|s| s.component == component && s.state == state)
            .find_map(|s| s.properties.iter().rev().find(|p| p.id == id))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ObjectStyle {
    pub local_styles: Option<StyleSet>,
    pub custom_style_names: Vec<String>,
    pub object_type_id: i32,
    pub custom_style_display_names: Vec<String>,
    pub other: Vec<RawField>,
}
impl ObjectStyle {
    /// Rotation stored in the normal state of the object itself, in
    /// inferred tenths of a degree (layout-model.md 6.5). An absent
    /// property leaves the object upright. A malformed one has no angle.
    pub fn local_rotation(&self) -> Option<i32> {
        match self
            .local_styles
            .as_ref()
            .and_then(|s| s.property(1, 1, ROTATION))
        {
            None => Some(0),
            Some(p) => p.int,
        }
    }

    /// Whether the object stores a local styling property. FileMaker also
    /// stores rotation here for objects that use the theme's style.
    pub fn has_local_overrides(&self) -> bool {
        self.local_styles.as_ref().is_some_and(|styles| {
            styles
                .components
                .iter()
                .flat_map(|component| &component.properties)
                .any(|property| property.id != ROTATION)
        })
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        let mut local = Merged::default();
        for f in Fields::new(buf, "ObjectStyle") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Bytes(b)) => local.push(b),
                (2, Value::Bytes(b)) => out.custom_style_names.push(string(b, "ObjectStyle")?),
                (3, Value::Varint(v)) => out.object_type_id = v as i32,
                (4, Value::Bytes(b)) => out
                    .custom_style_display_names
                    .push(string(b, "ObjectStyle")?),
                _ => out.other.push(f.into()),
            }
        }
        out.local_styles = local.decode(StyleSet::decode)?;
        Ok(out)
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TypeStyle {
    pub object_types: Vec<u64>,
    pub styles: Option<StyleSet>,
    pub name: String,
    pub other: Vec<RawField>,
}
impl TypeStyle {
    fn decode(buf: &[u8], named: bool) -> Result<Self> {
        let mut out = Self::default();
        let mut styles = Merged::default();
        for f in Fields::new(
            buf,
            if named {
                "CustomStyleSet"
            } else {
                "ObjectTypeStyleSet"
            },
        ) {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Bytes(b)) if named => out.name = string(b, "CustomStyleSet")?,
                (2, Value::Bytes(b)) => styles.push(b),
                (n, v)
                    if n == if named { 3 } else { 1 }
                        && push_varints(&mut out.object_types, v, "ObjectTypeStyleSet")? => {}
                _ => out.other.push(f.into()),
            }
        }
        out.styles = styles.decode(StyleSet::decode)?;
        Ok(out)
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThemeStyles {
    pub type_styles: Vec<TypeStyle>,
    pub custom_styles: Vec<TypeStyle>,
    pub deleted_custom_styles: Vec<TypeStyle>,
    pub other: Vec<RawField>,
}
impl ThemeStyles {
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut out = Self::default();
        for f in Fields::new(buf, "ThemeStyles") {
            let f = f?;
            match (f.number, f.value) {
                (1, Value::Bytes(b)) => out.type_styles.push(TypeStyle::decode(b, false)?),
                (2, Value::Bytes(b)) => out.custom_styles.push(TypeStyle::decode(b, true)?),
                (3, Value::Bytes(b)) => out.deleted_custom_styles.push(TypeStyle::decode(b, true)?),
                _ => out.other.push(f.into()),
            }
        }
        Ok(out)
    }
}

/// Frequently painted properties after the file's theme/layout/object cascade.
/// Sides are top, right, bottom, left. Missing properties let the renderer use
/// its own defaults; absent FileMaker defaults are not invented by the parser.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedStyle {
    pub background: Option<Color>,
    /// Property 1 (`background-image`): the file library items its first
    /// 16 image layers show ([`Image::shown_key`]), the first on top. Empty
    /// when they set none, gradients only or layers that do not read.
    pub background_images: Option<Vec<u64>>,
    pub color: Option<Color>,
    pub icon_color: Option<Color>,
    pub font_family: Option<String>,
    pub font_size: Option<f64>,
    /// Property 72: paragraph leading; unit 9 multiplies the rounded natural font line pitch.
    /// Retain units rather than treating relative line heights as points.
    pub line_height: Option<Length>,
    pub font_weight: Option<i32>,
    /// Property 66, the stored font-stretch keyword.
    pub font_stretch: Option<i32>,
    pub font_style: Option<i32>,
    /// 1 left, 2 center, 3 right (4 justify is inferred).
    pub text_align: Option<i32>,
    /// Property 75: 1 none, 3 uppercase; 2 capitalize and 4 lowercase
    /// follow the keyword ordering but have no supplied CSS/protobuf pair.
    pub text_transform: Option<i32>,
    /// Property 611: 0 top, 1 center, 2 bottom.
    pub vertical_align: Option<i32>,
    pub padding: [Option<f64>; 4],
    pub border_width: [Option<f64>; 4],
    pub border_color: [Option<Color>; 4],
    pub border_style: [Option<i32>; 4],
    pub border_radius: Option<f64>,
    /// None leaves the property unset. An explicitly empty list overrides
    /// the previous style's shadows.
    pub box_shadows: Option<Vec<BoxShadow>>,
}

impl ResolvedStyle {
    // FieldBounds counts style 2 even though Browse leaves no room for
    // it. Style 0 takes space in both, but draws no line (layout-model.md 5.4).
    fn portal_field_inset(&self, side: usize) -> f64 {
        match self.border_style[side] {
            None | Some(1) => 0.0,
            _ => self.border_width[side]
                .filter(|w| w.is_finite() && *w > 0.0)
                .unwrap_or(0.0)
                .min(1000.0),
        }
    }

    /// Left and top offsets reported by `FieldBounds` for a portal field.
    pub fn portal_field_bounds_inset(&self) -> (f64, f64) {
        (self.portal_field_inset(3), self.portal_field_inset(0))
    }

    /// Space inside the portal frame before the rows, in CSS side order.
    pub fn portal_row_insets(&self) -> [f64; 4] {
        std::array::from_fn(|side| match self.border_style[side] {
            Some(2) => 0.0,
            _ => self.portal_field_inset(side),
        })
    }

    /// Frame styles for painting only. Treat invisible edges as none (1)
    /// after positioning the rows, so style 0 still reserves its space.
    pub fn portal_line_styles(&self) -> [Option<i32>; 4] {
        self.border_style.map(|line| match line {
            None | Some(0 | 2) => Some(1),
            _ => line,
        })
    }

    /// Take every property `other` sets, keeping this style's others (how
    /// a conditional format applies over the cascaded style).
    pub fn overlay(&mut self, other: &ResolvedStyle) {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if other.$field.is_some() {
                    self.$field = other.$field.clone();
                })*
            };
        }
        take!(
            background,
            background_images,
            color,
            icon_color,
            font_family,
            font_size,
            line_height,
            font_weight,
            font_stretch,
            font_style,
            text_align,
            text_transform,
            vertical_align,
            border_radius,
            box_shadows
        );
        for i in 0..4 {
            if other.padding[i].is_some() {
                self.padding[i] = other.padding[i];
            }
            if other.border_width[i].is_some() {
                self.border_width[i] = other.border_width[i];
            }
            if other.border_color[i].is_some() {
                self.border_color[i] = other.border_color[i];
            }
            if other.border_style[i].is_some() {
                self.border_style[i] = other.border_style[i];
            }
        }
    }
}

fn ancestor(t: i32) -> Option<i32> {
    match t {
        10 | 11 | 20 | 21 | 30 | 87 | 90 | 93 | 0 | 1 => None,
        31..=34 | 37..=41 | 100 | 200 => Some(30),
        35 => Some(34),
        101..=116 => Some(100),
        201..=216 => Some(200),
        50..=53 => Some(54),
        61..=67 | 94 => Some(60),
        68 => Some(61),
        71 | 72 => Some(70),
        _ => Some(1),
    }
}
fn states(state: i32) -> impl Iterator<Item = i32> {
    // Resolving a style asks for this short chain once per property.
    let (states, len) = match state {
        9 => ([9, 4, 2, 1], 4),
        10 => ([10, 7, 2, 1], 4),
        11 => ([11, 7, 3, 1], 4),
        12 => ([12, 8, 2, 1], 4),
        13 => ([13, 8, 3, 1], 4),
        16 => ([16, 7, 4, 1], 4),
        17 => ([17, 3, 4, 1], 4),
        19 => ([19, 2, 1, 0], 3),
        1 => ([1, 0, 0, 0], 1),
        s => ([s, 1, 0, 0], 2),
    };
    states.into_iter().take(len)
}

/// Resolve one property in FileMaker's state-first, then type-first order.
pub fn resolve_property<'a>(
    object: Option<&'a ObjectStyle>,
    fallback_type: i32,
    local: Option<&'a ThemeStyles>,
    theme: &'a ThemeStyles,
    component: i32,
    state: i32,
    id: i32,
) -> Option<&'a Property> {
    let object_type = object
        .map(|s| s.object_type_id)
        .filter(|t| *t != 0)
        .unwrap_or(fallback_type);
    let pick = |s: Option<&'a StyleSet>, state| s.and_then(|s| s.property(component, state, id));
    for state in states(state) {
        let mut next = Some(object_type);
        while let Some(t) = next {
            next = ancestor(t);
            if let Some(p) = pick(object.and_then(|s| s.local_styles.as_ref()), state) {
                return if p.inherited {
                    if component == 1 {
                        None
                    } else {
                        resolve_property(object, fallback_type, local, theme, 1, state, id)
                    }
                } else {
                    Some(p)
                };
            }
            if let Some(o) = object {
                for name in o.custom_style_names.iter().rev() {
                    let deleted = local
                        .is_some_and(|l| l.deleted_custom_styles.iter().any(|s| s.name == *name));
                    if deleted {
                        continue;
                    }
                    // Specific type matches precede untyped named styles.
                    for specific in [true, false] {
                        for source in [local, Some(theme)].into_iter().flatten() {
                            for s in source.custom_styles.iter().rev().filter(|s| {
                                s.name == *name
                                    && if specific {
                                        s.object_types.contains(&(t as u64))
                                    } else {
                                        true
                                    }
                            }) {
                                if let Some(p) = pick(s.styles.as_ref(), state) {
                                    return if p.inherited {
                                        if component == 1 {
                                            None
                                        } else {
                                            resolve_property(
                                                object,
                                                fallback_type,
                                                local,
                                                theme,
                                                1,
                                                state,
                                                id,
                                            )
                                        }
                                    } else {
                                        Some(p)
                                    };
                                }
                            }
                        }
                    }
                }
            }
            for source in [local, Some(theme)].into_iter().flatten() {
                for s in source
                    .type_styles
                    .iter()
                    .rev()
                    .filter(|s| s.object_types.contains(&(t as u64)))
                {
                    if let Some(p) = pick(s.styles.as_ref(), state) {
                        return if p.inherited {
                            if component == 1 {
                                None
                            } else {
                                resolve_property(object, fallback_type, local, theme, 1, state, id)
                            }
                        } else {
                            Some(p)
                        };
                    }
                }
            }
        }
    }
    None
}

pub fn resolve_style(
    object: Option<&ObjectStyle>,
    fallback_type: i32,
    local: Option<&ThemeStyles>,
    theme: &ThemeStyles,
    component: i32,
    state: i32,
) -> ResolvedStyle {
    let p = |id| resolve_property(object, fallback_type, local, theme, component, state, id);
    let length = |id| {
        p(id)
            .and_then(|p| p.length.as_ref())
            .and_then(Length::points)
    };
    ResolvedStyle {
        background: p(7).and_then(|p| p.color),
        background_images: p(BACKGROUND_IMAGE).map(|p| p.library_images().collect()),
        color: p(70).and_then(|p| p.color),
        icon_color: p(514).and_then(|p| p.color),
        font_family: p(64).and_then(|p| p.string.clone()),
        font_size: length(69),
        line_height: p(72).and_then(|p| p.length.clone()),
        font_weight: p(65).and_then(|p| p.int),
        font_stretch: p(66).and_then(|p| p.int),
        font_style: p(67).and_then(|p| p.int),
        text_align: p(74).and_then(|p| p.int),
        text_transform: p(75).and_then(|p| p.int),
        vertical_align: p(611).and_then(|p| p.int),
        padding: std::array::from_fn(|i| length(101 + i as i32)),
        border_width: std::array::from_fn(|i| length(28 + i as i32)),
        border_color: std::array::from_fn(|i| p(20 + i as i32).and_then(|p| p.color)),
        border_style: std::array::from_fn(|i| p(24 + i as i32).and_then(|p| p.int)),
        border_radius: p(35).and_then(Property::radius_points),
        box_shadows: p(BOX_SHADOW).map(Property::box_shadows),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_rotation_alone_is_not_a_local_style_override() {
        let mut style = ObjectStyle::decode(&crate::encode::default_style(61)).unwrap();
        assert!(!style.has_local_overrides());

        style.local_styles.as_mut().unwrap().components[0]
            .properties
            .push(Property {
                id: 64,
                string: Some("Georgia".into()),
                ..Default::default()
            });
        assert!(style.has_local_overrides());
    }

    #[test]
    fn corner_radii_stored_as_coordinates_resolve_when_circular() {
        // `coordVal` (field 13) as Meetings' Meeting Details stores a
        // button's top-left radius: x and y of 22 pt; the starter
        // solutions' square corners store 0 pt twice.
        let length = |value: f64, unit: u8| {
            let mut out = vec![9];
            out.extend(value.to_bits().to_le_bytes());
            out.extend([16, unit, 24, 0]);
            out
        };
        let property = |x: Vec<u8>, y: Vec<u8>| {
            let mut coord = vec![10, x.len() as u8];
            coord.extend(x);
            coord.extend([18, y.len() as u8]);
            coord.extend(y);
            let mut out = vec![8, 35, 0x6a, coord.len() as u8];
            out.extend(&coord);
            (Property::decode(&out).unwrap(), coord)
        };
        let (round, coord) = property(length(22.0, 6), length(22.0, 6));
        assert_eq!(
            coord,
            [
                10, 13, 9, 0, 0, 0, 0, 0, 0, 54, 64, 16, 6, 24, 0, 18, 13, 9, 0, 0, 0, 0, 0, 0, 54,
                64, 16, 6, 24, 0
            ]
        );
        assert_eq!(round.radius_points(), Some(22.0));
        // The value stays in `other`, as stored.
        assert_eq!(
            round.other,
            [RawField {
                number: 13,
                value: RawValue::Bytes(coord)
            }]
        );
        assert_eq!(
            property(length(0.0, 6), length(0.0, 6)).0.radius_points(),
            Some(0.0)
        );
        // An elliptical corner and a relative radius have no one radius.
        assert_eq!(
            property(length(22.0, 6), length(10.0, 6)).0.radius_points(),
            None
        );
        assert_eq!(
            property(length(50.0, 1), length(50.0, 1)).0.radius_points(),
            None
        );
    }

    #[test]
    fn relative_leading_survives_resolution_and_conditional_overlays() {
        let height = Length {
            value: 0.8,
            unit: 9,
            auto_value: 1,
            ..Default::default()
        };
        let object = ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![ComponentStyle {
                    component: 1,
                    state: 1,
                    properties: vec![Property {
                        id: 72,
                        length: Some(height.clone()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut style = resolve_style(Some(&object), 61, None, &ThemeStyles::default(), 1, 1);
        assert_eq!(style.line_height, Some(height));
        let replacement = Length {
            value: 10.0,
            unit: 6,
            ..Default::default()
        };
        style.overlay(&ResolvedStyle {
            line_height: Some(replacement.clone()),
            ..Default::default()
        });
        assert_eq!(style.line_height, Some(replacement));
    }

    fn prop(id: i32, value: i32) -> Property {
        Property {
            id,
            int: Some(value),
            ..Default::default()
        }
    }
    fn styles(component: i32, state: i32, properties: Vec<Property>) -> StyleSet {
        StyleSet {
            components: vec![ComponentStyle {
                component,
                state,
                properties,
                ..Default::default()
            }],
            ..Default::default()
        }
    }
    fn type_style(kind: u64, state: i32, value: i32) -> TypeStyle {
        TypeStyle {
            object_types: vec![kind],
            styles: Some(styles(1, state, vec![prop(65, value)])),
            ..Default::default()
        }
    }

    #[test]
    fn resolves_box_shadow_from_its_stored_property() {
        let mut payload = vec![0x08, 1, 0x10, 0, 0x1a, 20];
        for (tag, value) in [(0x0d, 1.0_f32), (0x15, 0.0), (0x1d, 0.0), (0x25, 1.0)] {
            payload.push(tag);
            payload.extend(value.to_le_bytes());
        }
        for (tag, value) in [(0x22, 6.0_f64), (0x2a, 3.0), (0x32, 4.0), (0x3a, 2.0)] {
            payload.extend([tag, 13, 0x09]);
            payload.extend(value.to_le_bytes());
            payload.extend([0x10, 6, 0x18, 0]);
        }
        let mut encoded = vec![0x08, 122, 0x9a, 0x01, payload.len() as u8];
        encoded.extend(&payload);
        let property = Property::decode(&encoded).unwrap();
        assert_eq!(
            property.other,
            [RawField {
                number: 19,
                value: RawValue::Bytes(payload)
            }]
        );
        let object = ObjectStyle {
            object_type_id: 61,
            local_styles: Some(styles(1, 1, vec![property])),
            ..Default::default()
        };
        let resolved = resolve_style(Some(&object), 61, None, &ThemeStyles::default(), 1, 1);
        let boxes = resolved.box_shadows.unwrap();
        let [shadow] = boxes.as_slice() else {
            panic!("expected one shadow");
        };
        assert_eq!(shadow.kind, 1);
        assert!(!shadow.inset);
        assert_eq!(shadow.color.unwrap().alpha, 1.0);
        assert_eq!(
            shadow
                .offset
                .each_ref()
                .map(|length| length.as_ref().and_then(Length::points)),
            [Some(6.0), Some(3.0)]
        );
        assert_eq!(shadow.blur.as_ref().and_then(Length::points), Some(4.0));
        assert_eq!(shadow.spread.as_ref().and_then(Length::points), Some(2.0));
    }

    #[test]
    fn state_fallback_order_and_exhaustion() {
        let cases: &[(i32, &[i32])] = &[
            (9, &[9, 4, 2, 1]),
            (10, &[10, 7, 2, 1]),
            (11, &[11, 7, 3, 1]),
            (12, &[12, 8, 2, 1]),
            (13, &[13, 8, 3, 1]),
            (16, &[16, 7, 4, 1]),
            (17, &[17, 3, 4, 1]),
            (19, &[19, 2, 1]),
            (1, &[1]),
            (6, &[6, 1]),
            (0, &[0, 1]),
            (-1, &[-1, 1]),
        ];
        for &(state, chain) in cases {
            let mut theme = ThemeStyles {
                type_styles: chain.iter().map(|&s| type_style(61, s, s)).collect(),
                ..Default::default()
            };
            // An unrelated state must never be visited after exhausting the chain.
            let unrelated = if state == 0 { 5 } else { 0 };
            theme.type_styles.push(type_style(61, unrelated, 999));
            for &expected in chain {
                assert_eq!(
                    resolve_style(None, 61, None, &theme, 1, state).font_weight,
                    Some(expected),
                    "state {state}, fallback {expected}"
                );
                theme.type_styles.remove(0);
            }
            assert_eq!(
                resolve_style(None, 61, None, &theme, 1, state).font_weight,
                None,
                "state {state} exhausted"
            );
        }
    }

    #[test]
    fn custom_class_applies_to_subtype_and_precedes_type_default() {
        let theme = ThemeStyles {
            type_styles: vec![type_style(51, 1, 1)],
            custom_styles: vec![TypeStyle {
                name: "inverted".into(),
                ..type_style(54, 1, 2)
            }],
            ..Default::default()
        };
        let object = ObjectStyle {
            object_type_id: 51,
            custom_style_names: vec!["inverted".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_style(Some(&object), 51, None, &theme, 1, 1).font_weight,
            Some(2)
        );
    }

    #[test]
    fn state_precedes_type_and_normal_local_override() {
        let theme = ThemeStyles {
            type_styles: vec![type_style(1, 2, 2), type_style(61, 1, 3)],
            ..Default::default()
        };
        let object = ObjectStyle {
            object_type_id: 61,
            local_styles: Some(styles(1, 1, vec![prop(65, 7)])),
            ..Default::default()
        };
        assert_eq!(
            resolve_style(Some(&object), 61, None, &theme, 1, 2).font_weight,
            Some(2)
        );
        assert_eq!(
            resolve_style(Some(&object), 61, None, &theme, 1, 6).font_weight,
            Some(7)
        );
    }

    #[test]
    fn deleted_custom_class_and_last_applied_name() {
        let theme = ThemeStyles {
            custom_styles: vec![
                TypeStyle {
                    name: "first".into(),
                    ..type_style(61, 1, 2)
                },
                TypeStyle {
                    name: "last".into(),
                    ..type_style(61, 1, 3)
                },
            ],
            ..Default::default()
        };
        let object = ObjectStyle {
            object_type_id: 61,
            custom_style_names: vec!["first".into(), "last".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_style(Some(&object), 61, None, &theme, 1, 1).font_weight,
            Some(3)
        );
        let local = ThemeStyles {
            deleted_custom_styles: vec![TypeStyle {
                name: "last".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            resolve_style(Some(&object), 61, Some(&local), &theme, 1, 1).font_weight,
            Some(2)
        );
    }

    #[test]
    fn text_component_inheritance_uses_self_and_physical_lengths_are_points() {
        let object = ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![
                    ComponentStyle {
                        component: 1,
                        state: 1,
                        properties: vec![Property {
                            id: 69,
                            length: Some(Length {
                                value: 0.5,
                                unit: 3,
                                ..Default::default()
                            }),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    ComponentStyle {
                        component: 3,
                        state: 1,
                        properties: vec![Property {
                            id: 69,
                            inherited: true,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_style(Some(&object), 61, None, &ThemeStyles::default(), 3, 1).font_size,
            Some(36.0)
        );
    }

    #[test]
    fn explicit_classic_point_sizes_keep_auto_value_one() {
        let font_size = |value, auto_value| {
            let object = ObjectStyle {
                local_styles: Some(styles(
                    1,
                    1,
                    vec![Property {
                        id: 69,
                        length: Some(Length {
                            value,
                            unit: 6,
                            auto_value,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                )),
                ..Default::default()
            };
            resolve_style(Some(&object), 70, None, &ThemeStyles::default(), 1, 1).font_size
        };
        assert_eq!(font_size(9.0, 1), Some(9.0));
        assert_eq!(font_size(8.0, 1), Some(8.0));
        assert_eq!(font_size(12.0, 0), Some(12.0));
        assert_eq!(font_size(9.0, 2), None);
        assert_eq!(font_size(f64::NAN, 1), None);
    }

    #[test]
    fn malformed_color_errors_and_unknown_color_fields_survive() {
        // Property 7: ColorValue {red: 1, unknown field 9: 3}.
        let property = Property::decode(&[8, 7, 42, 7, 13, 0, 0, 128, 63, 72, 3]).unwrap();
        assert_eq!(property.color.unwrap().red, 1.0);
        assert_eq!(property.other[0].number, 5);
        assert!(Property::decode(&[42, 2, 13, 0]).is_err());
        assert!(Property::decode(&[34, 1, 255]).is_err());
    }
}
