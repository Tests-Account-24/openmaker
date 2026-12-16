//! Fixed-size checkbox sets. Keep Browse's item order, column breaks,
//! marker styles and matching, measuring labels in the PDF's bundled face.
//! Markers sit where FileMaker Pro prints them (`options::Markers::Printed`),
//! not where Browse draws them.
use super::*;
use crate::document::options;
use om_data::host::{CalcSchema, ValueListEntry};

pub(crate) fn is_set(object: &LayoutObject) -> bool {
    object.kind() == ObjectKind::Field
        && object
            .field_obj
            .as_ref()
            .is_some_and(|f| f.display_type == 3)
}

pub(super) fn validate(schema: &CalcSchema, object: &LayoutObject) -> Result<(), ReportError> {
    let unsupported = || {
        ReportError::unsupported(
            "Only ordinary text and number checkbox sets with a custom value list can print",
        )
    };
    let field = object.field_obj.as_ref().ok_or_else(unsupported)?;
    let spec = field.field_spec.as_ref().ok_or_else(unsupported)?;
    let occurrence = om_layout::occurrence_id(spec.table_key).ok_or_else(unsupported)?;
    let id = spec.field_id().ok_or_else(unsupported)?;
    let def = schema.field(occurrence, id).ok_or_else(unsupported)?;
    let table = schema.table_of(occurrence).ok_or_else(unsupported)?.id;
    if !matches!(
        def.value_type,
        om_data::calc::ValueType::Text | om_data::calc::ValueType::Number
    ) || field.single_unlabeled_checkbox()
        || field.flags & (om_data::choice::OTHER_ITEM | om_data::choice::EDIT_ITEM) != 0
        || def.repetitions != 1
        || field.num_of_reps.unsigned_abs() > 1
        || !(0..=1).contains(&spec.repetition)
        || schema.table_context(table).is_some()
    {
        return Err(unsupported());
    }
    if schema
        .authenticated_account
        .set_access
        .as_ref()
        .is_some_and(|a| a.hides_field_id(table, id) || !a.views_every_record_id(table))
    {
        return Err(ReportError::unsupported(
            "A report checkbox field has restricted access",
        ));
    }
    Ok(())
}

pub(crate) fn values<'a>(
    schema: &'a CalcSchema,
    object: &LayoutObject,
) -> Result<Vec<&'a str>, ReportError> {
    // A source measuring empty fields can read labels without ever
    // reading the field through object_text. Check both privileges here.
    validate(schema, object)?;
    let list = om_data::choice::value_list(schema, object).map_err(|e| ReportError {
        code: e.code().unwrap_or(3),
        message: e.message(),
    })?;
    if schema.value_list_context(list.id).is_some() {
        return Err(ReportError::unsupported(
            "Checkbox sets cannot print another file's list",
        ));
    }
    let om_data::meta::ValueSource::Custom(custom) = &list.source else {
        return Err(ReportError::unsupported(
            "Only custom value lists can print as checkbox sets",
        ));
    };
    // All labels must be measured before choosing column breaks. Bound
    // the shaping work before allocating any glyphs, including hidden ones.
    const MAX_ITEMS: usize = 256;
    const MAX_LABEL_BYTES: usize = 16 * 1024;
    let mut items = Vec::new();
    let mut bytes = 0;
    for item in ValueListEntry::custom_values(custom) {
        bytes += item.len();
        if items.len() == MAX_ITEMS || bytes > MAX_LABEL_BYTES || item == "-" {
            return Err(ReportError::unsupported(
                "Large checkbox lists and lists with dividers cannot print",
            ));
        }
        items.push(item);
    }
    if items.is_empty() {
        return Err(ReportError::unsupported(
            "A report checkbox list has no choices",
        ));
    }
    Ok(items)
}

#[derive(Clone, Debug)]
pub(crate) struct Mark {
    pub bounds: Rect,
    fill: Option<Color>,
    width: f64,
    border: Color,
    /// Only a checked item's mark is inked.
    ink: Option<Color>,
    /// The item's marker and label place, clipped to the field, and its
    /// value: Preview exposes the item there, named by the value even when
    /// its label is not drawn.
    pub item: Rect,
    pub value: String,
    /// The label's box when it is drawn. Preview exposes an item only
    /// where its marker or this label shows.
    pub label: Option<Rect>,
}

pub(super) fn prepare(
    layout: &Layout,
    object: &LayoutObject,
    context: ContentContext,
    content: &mut impl ReportContent,
    bounds: &Rect,
    checks: &mut Vec<Mark>,
) -> Result<(Vec<TextLine>, Vec<usize>), ReportError> {
    let conditions = if object.calcs.conditions.is_empty() {
        Vec::new()
    } else {
        content
            .conditions(object, context)?
            .ok_or_else(|| ReportError::unsupported("A checkbox condition was not evaluated"))?
    };
    let value = content.text(object, context)?;
    let items = content.checkbox_values(object)?;
    let mut style = text_style(layout, object, &conditions)?;
    let styles = options::resolve(layout, object, style.clone(), false, |component, state| {
        crate::document::formatted_style(layout, object, &conditions, component, state)
    });
    style.padding = [None; 4];
    style.text_align = Some(1);
    style.vertical_align = Some(0);
    // Measure without wrapping. Browse omits a label which cannot fit
    // alongside its marker, common for a narrow one-item control.
    // Fully transparent labels still determine column widths.
    let color = style.color.take().unwrap_or(Color {
        alpha: 1.0,
        ..Default::default()
    });
    let visible = paint(color)?.is_some();
    let size = style.font_size.unwrap_or(12.0);
    let unbounded = Rect {
        right: f64::MAX,
        bottom: f64::MAX,
        ..Default::default()
    };
    let mut labels = Vec::new();
    let mut sizes = Vec::new();
    for item in &items {
        let (mut lines, height) = prepare_text(item, &unbounded, &style)?;
        let pitch = line_pitch(&style, size, height)?;
        for line in &mut lines {
            line.baseline += (pitch - height) / 2.0;
        }
        let width = lines
            .iter()
            .flat_map(|l| &l.glyphs)
            .map(|g| g.1)
            .sum::<f64>();
        sizes.push(egui::vec2(width as f32, pitch as f32));
        labels.push(lines);
    }
    let rect = egui::Rect::from_min_max(
        egui::pos2(bounds.left as f32, bounds.top as f32),
        egui::pos2(bounds.right as f32, bounds.bottom as f32),
    );
    let points = |r: egui::Rect| Rect {
        left: r.left().into(),
        top: r.top().into(),
        right: r.right().into(),
        bottom: r.bottom().into(),
        ..Default::default()
    };
    let mut text = Vec::new();
    let places = styles.place(rect, &sizes, Some(size as f32), options::Markers::Printed);
    // A field smaller than the least usable marker shrinks it. Refuse one
    // whose checked cross would not show inside the checked border, as the
    // checked and empty items would print alike, or whose empty outline
    // would not fit it.
    let [empty, crossed] = [false, true].map(|checked| options::marker(&styles, checked).1);
    for (((item, lines), place), label) in items.into_iter().zip(labels).zip(places).zip(sizes) {
        if !place.bounds.is_positive() {
            continue;
        }
        let side = place.mark.width();
        if !options::shows_state(side, crossed as f32) {
            return Err(ReportError::unsupported(
                "A checkbox is too small to show whether it is checked",
            ));
        }
        if empty > f64::from(side) {
            return Err(ReportError::unsupported(
                "A checkbox border exceeds its marker",
            ));
        }
        let checked = options::checked(&value, item);
        let (style, width, border, ink) = options::marker(&styles, checked);
        for color in [style.background, Some(border), checked.then_some(ink)]
            .into_iter()
            .flatten()
        {
            paint(color)?;
        }
        checks.push(Mark {
            bounds: points(place.mark),
            fill: style.background,
            width,
            border,
            ink: checked.then_some(ink),
            item: points(place.bounds),
            value: item.to_owned(),
            label: (visible && place.label_fits)
                .then(|| points(egui::Rect::from_min_size(place.label, label))),
        });
        if visible && place.label_fits {
            for mut line in lines {
                line.color = color;
                line.x += f64::from(place.label.x);
                line.baseline += f64::from(place.label.y);
                line.text_box = bounds.clone();
                line.clip = Some(bounds.clone());
                text.push(line);
            }
        }
    }
    decorate(object, &mut text);
    Ok((text, conditions))
}

impl Mark {
    pub(crate) fn checked(&self) -> bool {
        self.ink.is_some()
    }

    pub(crate) fn draw(&self, painter: &egui::Painter, rect: egui::Rect, scale: f32) {
        use crate::document::color;
        options::draw_checkbox(
            painter,
            rect,
            self.fill,
            egui::Stroke::new(self.width as f32 * scale, color(self.border)),
            self.ink.map(color),
            scale,
        );
    }
}

pub(super) fn encode(
    c: &mut Content,
    h: f64,
    alphas: &mut BTreeSet<u8>,
    frame: &Rect,
    checks: &[Mark],
) -> Result<(), ReportError> {
    c.save_state();
    pdf_rect(c, frame, h);
    c.clip_nonzero().end_path();
    for check in checks {
        let r = &check.bounds;
        if let Some(opened) = fill(c, check.fill, alphas)? {
            pdf_rect(c, r, h);
            c.fill_nonzero();
            close(c, opened);
        }
        if let Some(paint) = paint(check.border)? {
            let opened = open(c, &paint, alphas);
            let w = check.width;
            c.set_stroke_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2])
                .set_line_width(w as f32)
                .rect(
                    (r.left + w / 2.0) as f32,
                    (h - r.bottom + w / 2.0) as f32,
                    (r.width() - w) as f32,
                    (r.height() - w) as f32,
                )
                .stroke();
            close(c, opened);
        }
        if let Some(paint) = check.ink.map(paint).transpose()?.flatten() {
            let opened = open(c, &paint, alphas);
            let inset = f64::from(options::CROSS_INSET);
            let (left, right, top, bottom) = (
                (r.left + inset) as f32,
                (r.right - inset) as f32,
                (h - r.top - inset) as f32,
                (h - r.bottom + inset) as f32,
            );
            c.set_stroke_rgb(paint.rgb[0], paint.rgb[1], paint.rgb[2])
                .set_line_width(0.8)
                .move_to(left, top)
                .line_to(right, bottom)
                .move_to(left, bottom)
                .line_to(right, top)
                .stroke();
            close(c, opened);
        }
    }
    c.restore_state();
    Ok(())
}
