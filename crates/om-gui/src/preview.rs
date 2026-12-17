//! Read-only physical report pages. Data is requested through Session's normal
//! epoch/revision-tagged ranges; no record is selected, committed or written.
use crate::{
    app::Action,
    calc::Evaluator,
    document::zoom,
    report,
    session::{RenderState, Session},
    theme,
};
use egui::{pos2, vec2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Ui};
use om_layout::{Color, ObjectKind, ResolvedStyle};

/// Why Preview refuses a layout whose records the set gives no access.
const MASKED: &str = "your access privileges give this layout's records no access";

pub(crate) fn show(
    ui: &mut Ui,
    session: &Session,
    calc: Option<&Evaluator<'_>>,
    panels: &std::collections::BTreeMap<(u64, u64), u64>,
    zoom: zoom::Zoom,
    scroll_state: &mut crate::document::scroll::Scroll,
    actions: &mut Vec<Action>,
) {
    ui.painter()
        .rect_filled(ui.max_rect(), CornerRadius::ZERO, theme::PRINT_WORKSPACE);
    // Sub-summary groups are read once per found set, not per paint; data
    // still being fetched leaves the plan loading.
    // A layout whose records the set gives no access is not previewed,
    // its groups and pagination not worked out either: they follow its
    // records' values [I: unmeasured in FileMaker Pro, #707].
    let masked = calc.is_some_and(Evaluator::layout_masked) || session.layout_masked();
    if let (Some(total), RenderState::Loaded(document)) =
        (session.report_groups_wanted(), &session.render)
    {
        match calc {
            _ if masked => session.accept_report_groups(total, Err(MASKED.into())),
            None => session.accept_report_groups(
                total,
                Err("This provider has no report calculation context".into()),
            ),
            Some(calc) => {
                if let Some(groups) = calc.report_groups(&document.layout, total) {
                    session.accept_report_groups(total, groups.map_err(|e| e.message));
                }
            }
        }
    }
    // A report whose parts resize is measured once per found set and data
    // generation, over its records' values; pending values keep it loading.
    if let (Some((total, found, paper)), RenderState::Loaded(document)) =
        (session.report_measure_wanted(), &session.render)
    {
        match calc {
            _ if masked => session.accept_report_plan(total, Err(MASKED.into())),
            None => session.accept_report_plan(
                total,
                Err("This provider has no report calculation context".into()),
            ),
            Some(calc) => {
                let shown = (panels.iter())
                    .filter(|((layout, _), _)| *layout == document.layout.id)
                    .map(|((_, control), panel)| (*control, *panel))
                    .collect();
                if let Some(plan) = calc.report_plan(&document.layout, paper, &found, &shown) {
                    session.accept_report_plan(total, plan.map_err(|e| e.message));
                }
            }
        }
    }
    let plan = match session.report_plan() {
        Ok(Some(plan)) => plan,
        Ok(None) => {
            notice(ui, "Loading report…");
            return;
        }
        Err(message) => {
            notice(ui, format!("Preview unavailable: {message}"));
            return;
        }
    };
    let page = session
        .planned_preview_position()
        .map_or(0, |p| p.0 as usize);
    let RenderState::Loaded(document) = &session.render else {
        return;
    };
    // A picture drawn apart asks for the repaint that draws its page.
    session.report_pictures().on_drawn(|| {
        let ctx = ui.ctx().clone();
        std::sync::Arc::new(move || ctx.request_repaint())
    });
    // PDF and Print embed any decoded picture; a display texture is bounded.
    let max_side = ui.ctx().input(|i| i.max_texture_side);
    let mut content = Content {
        session,
        calc,
        panels: (panels.iter())
            .filter(|((layout, _), _)| *layout == document.layout.id)
            .map(|((_, control), panel)| (*control, *panel))
            .collect(),
    };
    let layout = &document.layout;
    // What was found drawing this plan with other panels in front says
    // nothing of these.
    if session.preview_panels(&plan, &content.panels) {
        ui.ctx().request_repaint();
    }
    let scene = match page_scene(&mut content, layout, &plan, page, max_side, actions) {
        Ok(scene) => {
            if session.note_preview_page(&plan, page, true) {
                ui.ctx().request_repaint();
            }
            scene
        }
        // Pending: a picture being drawn apart, whose drawing asks for the
        // repaint (`on_drawn`), or data on its way.
        Err(Unshown::Loading(message)) => {
            notice(ui, message);
            return;
        }
        Err(Unshown::Refused(reason)) => {
            // Whether any other page draws (#1368). None does when the
            // layout's printed objects are refused, or when every page
            // prints a field binding refused on every record
            // ([#2073](https://github.com/OpenMaker-Dev/openmaker/issues/2073)).
            // Otherwise only the pages shown are known: trying the others
            // would prepare them, and read their values, on this frame. Once
            // every page failed, the report is unavailable and the navigator
            // offers no pages.
            let mut changed = session.note_preview_page(&plan, page, false);
            let refused = match calc {
                Some(calc) => calc.report_refusal(layout, &plan, &mut content),
                None => report::objects_refusal(layout, &plan.paper, &mut content),
            };
            if refused.is_some() {
                changed |= session.note_preview_refused(&plan);
            }
            // The toolbar was drawn before this page was tried.
            if changed {
                ui.ctx().request_repaint();
            }
            notice(
                ui,
                if session.preview_unavailable() {
                    format!("Preview unavailable: {reason}")
                } else {
                    format!("Preview unavailable for page {}: {reason}", page + 1)
                },
            );
            return;
        }
    };
    // A new physical page starts at its top. Wheel/scrollbar motion stays on
    // that page, and zoom scales the paper without scaling application chrome.
    scroll_state.begin_paint(session);
    scroll_state.calculations(calc.map(Evaluator::content_revision));
    let salt = ("physical_preview", session.preview_identity());
    let frame = scroll_state.begin(ui, salt, None);
    let mut scroll = egui::ScrollArea::both()
        .id_salt(salt)
        .auto_shrink([false, false]);
    if let Some(offset) = frame.offset() {
        scroll = scroll.scroll_offset(offset);
    }
    let (draw, magnify) = drawn(plan.paper.scale);
    let gutter = 16.0 / magnify;
    let output = scroll.stick_to_bottom(frame.at_end()).show(ui, |ui| {
        zoom::show(
            ui,
            vec2(
                plan.paper.width as f32 * draw + 2.0 * gutter,
                plan.paper.height as f32 * draw + 2.0 * gutter,
            ),
            zoom.factor() * magnify,
            |ui| paint(ui, &scene, &plan.paper),
        );
        frame.hold(ui);
    });
    scroll_state.finish(frame, &output);
}

/// Why Preview shows no page.
enum Unshown {
    /// Records, values or pictures are on their way.
    Loading(String),
    /// The page cannot be drawn, and why.
    Refused(String),
}

/// Page `page` of `plan`, ready to paint. Missing records are asked for
/// through `actions`.
fn page_scene(
    content: &mut Content<'_, '_, '_>,
    layout: &om_layout::Layout,
    plan: &om_layout::pagination::ReportPlan,
    page: usize,
    max_side: usize,
    actions: &mut Vec<Action>,
) -> Result<report::ReportPage, Unshown> {
    let session = content.session;
    let mut missing = false;
    for placement in &plan.pages[page] {
        let index = placement.record as u64;
        if let Some(error) = session.preview_record_error(index) {
            return Err(Unshown::Refused(format!(
                "Report records could not be loaded: {error}"
            )));
        }
        match session.record_at(index) {
            None => {
                actions.push(Action::LoadRecordRange(index));
                missing = true;
            }
            // Groups were read for this found set's records, in order.
            Some((_, record))
                if session
                    .report_group_record(index)
                    .is_some_and(|id| i64::try_from(id).ok() != Some(record.id)) =>
            {
                return Err(Unshown::Refused(
                    "The found set changed while grouping the report".into(),
                ));
            }
            Some(_) => {}
        }
    }
    if missing {
        return Err(Unshown::Loading("Loading report records…".into()));
    }
    let scene = report::prepare_page(layout, plan, page, session.report_pictures(), content)
        .map_err(|error| match error.code {
            -1 => Unshown::Loading(error.message),
            _ => Unshown::Refused(error.message),
        })?;
    if scene
        .pictures()
        .any(|picture| picture.width.max(picture.height) as usize > max_side)
    {
        return Err(Unshown::Refused(format!(
            "A report picture is larger than this display's {max_side}-pixel texture limit"
        )));
    }
    Ok(scene)
}

/// A loading or unavailable state in place of the page, inset as Browse's
/// are. `TEXT` keeps 5.5:1 on `PRINT_WORKSPACE`, where `CAPTION` and
/// `WEAK_TEXT` stay under 3:1.
fn notice(ui: &mut Ui, text: impl Into<String>) {
    crate::content::padded(ui, |ui| {
        ui.label(egui::RichText::new(text.into()).color(theme::TEXT));
    });
}

/// The dashed printable-area guide Preview draws on the page. It sits on
/// the white paper, not on a theme surface, so no line token fits.
const MARGIN_GUIDE: Color32 = Color32::GRAY;

fn color(c: Color) -> Color32 {
    Color32::from_rgba_unmultiplied(
        (c.red * 255.0) as u8,
        (c.green * 255.0) as u8,
        (c.blue * 255.0) as u8,
        (c.alpha * 255.0) as u8,
    )
}
/// How Preview shows a page at Page Setup's `scale`: the scene's layout
/// points drawn times the first, and that drawing magnified by the second
/// with the zoom. Up to 100% the scene is drawn on the sheet, so text is
/// rasterized at the size it prints; above it, at its own size and
/// magnified, as zooming in does, since egui drops glyphs rasterized
/// past 1,024 pixels.
fn drawn(scale: f64) -> (f32, f32) {
    let scale = scale as f32;
    if scale > 1.0 {
        (1.0, scale)
    } else {
        (scale, 1.0)
    }
}

/// `r`, in the page's layout points, drawn `draw` times its size inside
/// the gutter (`gutter` drawn points).
fn sheet_rect(r: &om_layout::Rect, draw: f32, gutter: f32) -> Rect {
    Rect::from_min_max(
        pos2(r.left as f32 * draw + gutter, r.top as f32 * draw + gutter),
        pos2(
            r.right as f32 * draw + gutter,
            r.bottom as f32 * draw + gutter,
        ),
    )
}
fn black() -> Color {
    Color {
        alpha: 1.0,
        ..Default::default()
    }
}
/// An object's or part's fill, its image fill (`layers`: each texture and
/// the frame it is stretched over, the first on top) and its borders, as
/// the PDF draws them. A rounded frame (`radius`, fitted to the frame as
/// the PDF fits it) fills its rounded shape, clips its layers to it and
/// draws its one border inside the bounds: the scene was checked by the
/// PDF writer first, so every side of a rounded frame has the same border.
/// egui rounds corner radii to whole points, as Browse's frames do. Widths
/// and `radius` are in layout points, drawn at `scale`.
fn box_style(
    painter: &egui::Painter,
    r: Rect,
    style: &ResolvedStyle,
    radius: f64,
    scale: f32,
    layers: &[(egui::TextureId, Rect)],
) {
    let radius = (radius * f64::from(scale))
        .min(f64::from(r.width()) / 2.0)
        .min(f64::from(r.height()) / 2.0)
        .max(0.0);
    let corners = CornerRadius::same(radius.round().clamp(0.0, 255.0) as u8);
    let paint_layers = || {
        for &(texture, frame) in layers.iter().rev() {
            painter.add(
                egui::epaint::RectShape::filled(frame, corners, Color32::WHITE)
                    .with_texture(texture, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
            );
        }
    };
    if radius > 0.0 {
        let width = style.border_width[0].unwrap_or(0.0) as f32 * scale;
        let stroke = if width > 0.0 && !matches!(style.border_style[0], Some(0 | 1)) {
            Stroke::new(width, color(style.border_color[0].unwrap_or_else(black)))
        } else {
            Stroke::NONE
        };
        let fill = style.background.map_or(Color32::TRANSPARENT, color);
        if layers.is_empty() {
            painter.rect(r, corners, fill, stroke, StrokeKind::Inside);
        } else {
            painter.rect_filled(r, corners, fill);
            paint_layers();
            painter.rect_stroke(r, corners, stroke, StrokeKind::Inside);
        }
        return;
    }
    if let Some(c) = style.background {
        painter.rect_filled(r, CornerRadius::ZERO, color(c));
    }
    paint_layers();
    for side in 0..4 {
        let width = style.border_width[side].unwrap_or(0.0) as f32 * scale;
        if width <= 0.0 || matches!(style.border_style[side], Some(0 | 1)) {
            continue;
        }
        let r = r.shrink(width / 2.0);
        let points = match side {
            0 => [r.left_top(), r.right_top()],
            1 => [r.right_top(), r.right_bottom()],
            2 => [r.right_bottom(), r.left_bottom()],
            _ => [r.left_bottom(), r.left_top()],
        };
        painter.line_segment(
            points,
            Stroke::new(width, color(style.border_color[side].unwrap_or_else(black))),
        );
    }
}

/// Preview's report content: the window's evaluator over the loaded
/// records, which never waits for the provider.
struct Content<'s, 'c, 'e> {
    session: &'s Session,
    calc: Option<&'c Evaluator<'e>>,
    /// The panel each tab control shows in the window, by control.
    panels: std::collections::BTreeMap<u64, u64>,
}

impl Content<'_, '_, '_> {
    /// The record's id, and the evaluator.
    fn record(
        &self,
        context: report::ContentContext,
    ) -> Result<(u64, &Evaluator<'_>), report::ReportError> {
        let (_, record) = self
            .session
            .record_at(context.record as u64)
            .ok_or_else(|| report::ReportError::unsupported("A report record is unavailable"))?;
        if record.id <= 0 {
            return Err(report::ReportError::unsupported(
                "The report record identity is unavailable",
            ));
        }
        let calc = self.calc.ok_or_else(|| {
            report::ReportError::unsupported("This provider has no report calculation context")
        })?;
        // A layout whose records the set gives no access is not previewed
        // [I: unmeasured in FileMaker Pro, #707].
        if calc.layout_masked() || self.session.layout_masked() {
            return Err(report::ReportError::unsupported(MASKED));
        }
        Ok((record.id as u64, calc))
    }
}

impl report::ReportContent for Content<'_, '_, '_> {
    fn text(
        &mut self,
        object: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<String, report::ReportError> {
        self.text_with_fields(object, context)
            .map(|text| text.value)
    }

    fn text_with_fields(
        &mut self,
        object: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<report::ReportText, report::ReportError> {
        // A static label (a text object's or a button's) needs no record,
        // unless it holds merge variables or symbols.
        if matches!(object.kind(), ObjectKind::Text | ObjectKind::Button)
            && object.text_runs.is_empty()
            && !report::merges(object.text.as_deref().unwrap_or_default())
        {
            self.session
                .record_at(context.record as u64)
                .ok_or_else(|| {
                    report::ReportError::unsupported("A report record is unavailable")
                })?;
            return Ok(object.text.clone().unwrap_or_default().into());
        }
        let (record, calc) = self.record(context)?;
        calc.report_text_in(
            object,
            record,
            context.page as u64,
            context.group,
            context.portal,
        )
    }

    fn container(
        &mut self,
        object: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<std::sync::Arc<om_data::calc::eval::StoredContainer>>, report::ReportError>
    {
        if object.kind() != ObjectKind::Field {
            return Ok(None);
        }
        let (record, calc) = self.record(context)?;
        calc.report_container(object, record, context.portal)
    }

    fn hidden(
        &mut self,
        object: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<bool, report::ReportError> {
        let (record, calc) = self.record(context)?;
        calc.report_hidden(object, record, context)
    }

    fn conditions(
        &mut self,
        object: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<Vec<usize>>, report::ReportError> {
        let (record, calc) = self.record(context)?;
        calc.report_conditions(object, record, context, false)
            .map(Some)
    }

    fn checked_conditions(
        &mut self,
        object: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<Vec<usize>>, report::ReportError> {
        let (record, calc) = self.record(context)?;
        calc.report_conditions(object, record, context, true)
            .map(Some)
    }

    fn checkbox_values(
        &self,
        object: &om_layout::LayoutObject,
    ) -> Result<Vec<&str>, report::ReportError> {
        self.calc
            .ok_or_else(|| {
                report::ReportError::unsupported("A report calculation context is missing")
            })?
            .report_checkbox_values(object)
    }

    fn front_panel(&mut self, control: &om_layout::LayoutObject) -> Option<u64> {
        self.panels.get(&control.id).copied()
    }

    fn portal_records(
        &mut self,
        portal: &om_layout::LayoutObject,
        context: report::ContentContext,
    ) -> Result<Option<Vec<u64>>, report::ReportError> {
        let (record, calc) = self.record(context)?;
        calc.report_portal_records(portal, record).map(Some)
    }
}

/// The scene's decoded samples, uploaded once. Like Browse's image loader,
/// egui premultiplies the straight alpha here, exactly once.
fn picture_texture<'a>(
    ctx: &egui::Context,
    picture: &'a report::Picture,
) -> &'a egui::TextureHandle {
    picture.texture.get_or_init(|| {
        ctx.load_texture(
            "report picture",
            egui::ColorImage::from_rgba_unmultiplied(
                [picture.width as usize, picture.height as usize],
                &picture.rgba,
            ),
            egui::TextureOptions::default(),
        )
    })
}

/// Condense one glyph's quad without changing the cached font atlas, its
/// texture coordinates or the baseline. Preview approximates a bold outline
/// with offset copies only for opaque ink, to preserve translucent colors.
fn condense_glyph(galley: &mut std::sync::Arc<egui::Galley>, stretch: report::Stretch, scale: f32) {
    use std::sync::Arc;
    let galley = Arc::make_mut(galley);
    let width = stretch.scale() as f32;
    let radius = stretch.stroke() as f32 * scale / 2.0;
    galley.rect.max.x *= width;
    galley.mesh_bounds = Rect::NOTHING;
    for row in &mut galley.rows {
        let visuals = &mut Arc::make_mut(&mut row.row).visuals;
        let mesh = &mut visuals.mesh;
        for vertex in &mut mesh.vertices {
            vertex.pos.x *= width;
        }
        if radius > 0.0 && !mesh.is_empty() && mesh.vertices.iter().all(|v| v.color.a() == 255) {
            let glyph = mesh.clone();
            for delta in [
                vec2(-radius, 0.0),
                vec2(radius, 0.0),
                vec2(0.0, -radius),
                vec2(0.0, radius),
            ] {
                let mut copy = glyph.clone();
                copy.translate(delta);
                mesh.append(copy);
                galley.num_vertices += glyph.vertices.len();
                galley.num_indices += glyph.indices.len();
            }
            visuals.glyph_vertex_range.end = mesh.vertices.len();
        }
        visuals.mesh_bounds = mesh.calc_bounds();
        galley.mesh_bounds = galley
            .mesh_bounds
            .union(visuals.mesh_bounds.translate(row.pos.to_vec2()));
    }
}

/// What of `line` shows in `area`. A line cut away entirely keeps an empty
/// rect on the edge of `area` it lies beyond, not an inverted one, so its
/// label marks no part of the page that does not show it.
fn shown(line: Rect, area: Rect) -> Rect {
    let cut = line.intersect(area);
    let axis = |min: f32, max: f32, middle: f32, low: f32, high: f32| {
        if min <= max {
            (min, max)
        } else {
            let edge = middle.max(low).min(high);
            (edge, edge)
        }
    };
    let center = line.center();
    let (left, right) = axis(cut.min.x, cut.max.x, center.x, area.min.x, area.max.x);
    let (top, bottom) = axis(cut.min.y, cut.max.y, center.y, area.min.y, area.max.y);
    Rect::from_min_max(pos2(left, top), pos2(right, bottom))
}

pub(crate) fn paint(
    ui: &mut Ui,
    scene: &report::ReportPage,
    paper: &om_layout::pagination::PageSize,
) {
    // The scene is in the page's layout points, drawn at Page Setup's
    // scale ([`drawn`]); the gutter and the guide look the same at every
    // scale.
    let (scale, magnify) = drawn(paper.scale);
    let gutter = 16.0 / magnify;
    let rect = |r: &om_layout::Rect| sheet_rect(r, scale, gutter);
    // An image fill's textures, on the frames they stretch over.
    let ctx = ui.ctx().clone();
    let layers = |images: &[(std::sync::Arc<report::Picture>, om_layout::Rect)]| {
        (images.iter())
            .map(|(picture, frame)| (picture_texture(&ctx, picture).id(), rect(frame)))
            .collect::<Vec<_>>()
    };
    let painter = ui.painter().clone();
    painter.rect_filled(ui.max_rect(), CornerRadius::ZERO, theme::PRINT_WORKSPACE);
    let page = Rect::from_min_size(
        pos2(gutter, gutter),
        vec2(paper.width as f32 * scale, paper.height as f32 * scale),
    );
    painter.rect_filled(page, CornerRadius::ZERO, Color32::WHITE);
    for part in &scene.parts {
        let painter = painter.with_clip_rect(rect(&part.bounds).intersect(ui.clip_rect()));
        let fill = layers(&part.images);
        box_style(&painter, rect(&part.bounds), &part.style, 0.0, scale, &fill);
        for object in &part.objects {
            let painter = match &object.row_clip {
                Some(clip) => painter.with_clip_rect(rect(clip)),
                None => painter.clone(),
            };
            let r = rect(&object.bounds);
            match object.kind {
                ObjectKind::Line => {
                    // The endpoints are corners of the bounds (`line_endpoints`).
                    let b = &object.bounds;
                    let corner = |(x, y): (f64, f64)| {
                        pos2(
                            if x == b.left { r.left() } else { r.right() },
                            if y == b.top { r.top() } else { r.bottom() },
                        )
                    };
                    let ends = object
                        .line
                        .map(|ends| ends.map(corner))
                        .unwrap_or([r.left_top(), r.right_bottom()]);
                    painter.line_segment(
                        ends,
                        Stroke::new(
                            object.style.border_width[0].unwrap_or(1.0) as f32 * scale,
                            color(
                                object.style.border_color[0]
                                    .or(object.style.color)
                                    .unwrap_or_else(black),
                            ),
                        ),
                    );
                }
                ObjectKind::Graphic => {
                    let fill = layers(&object.images);
                    box_style(&painter, r, &object.style, object.radius, scale, &fill);
                    if let Some(picture) = &object.picture {
                        painter.image(
                            picture_texture(ui.ctx(), picture).id(),
                            r,
                            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                }
                ObjectKind::Oval => {
                    painter.add(egui::epaint::EllipseShape {
                        center: r.center(),
                        angle: 0.0,
                        radius: r.size() / 2.0,
                        fill: object.style.background.map_or(Color32::TRANSPARENT, color),
                        stroke: if object.style.background.is_some_and(|c| c.alpha != 0.0) {
                            Stroke::NONE
                        } else {
                            Stroke::new(scale, Color32::BLACK)
                        },
                    });
                }
                _ => {
                    let fill = layers(&object.images);
                    box_style(&painter, r, &object.style, object.radius, scale, &fill);
                    if let (Some(picture), Some([clip, image])) = (&object.picture, &object.placed)
                    {
                        painter
                            .with_clip_rect(rect(clip).intersect(painter.clip_rect()))
                            .image(
                                picture_texture(ui.ctx(), picture).id(),
                                rect(image),
                                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                Color32::WHITE,
                            );
                    }
                    if !object.checks.is_empty() {
                        let clipped = painter.with_clip_rect(painter.clip_rect().intersect(r));
                        for check in &object.checks {
                            check.draw(&clipped, rect(&check.bounds), scale);
                        }
                    }
                    if let Some(icon) = &object.file_icon {
                        crate::icons::paint(
                            &painter,
                            rect(icon),
                            crate::icons::Icon::File,
                            color(object.style.color.unwrap_or_else(black)),
                            Color32::TRANSPARENT,
                        );
                    }
                    let turn = object.turn;
                    // A turned button's icon turns in its square.
                    if let Some((icon, square)) = &object.icon {
                        let (texture, square) =
                            (picture_texture(ui.ctx(), icon).id(), rect(square));
                        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                        if turn == crate::document::LabelTurn::Upright {
                            painter.image(texture, square, uv, Color32::WHITE);
                        } else {
                            // As `egui::Image::rotate` turns Browse's icon.
                            let mut mesh = egui::Mesh::with_texture(texture);
                            mesh.add_rect_with_uv(square, uv, Color32::WHITE);
                            mesh.rotate(
                                egui::emath::Rot2::from_angle(turn.angle()),
                                square.center(),
                            );
                            painter.add(mesh);
                        }
                    }
                    let center = r.center();
                    // What of a rect shows in the object's portal row.
                    let visible = |r: Rect| {
                        object
                            .row_clip
                            .as_ref()
                            .map_or(r, |clip| r.intersect(rect(clip)))
                    };
                    for line in &object.text {
                        // Overflowing field text is cut at its box.
                        let painter = match &line.clip {
                            Some(clip) => painter.with_clip_rect(
                                turn.rect(center, rect(clip)).intersect(painter.clip_rect()),
                            ),
                            None => painter.clone(),
                        };
                        let font = egui::FontId::new(
                            line.size as f32 * scale,
                            theme::report_family(line.face),
                        );
                        // Use shared measured advances and baselines; egui only
                        // rasterizes the bundled font glyphs at those positions,
                        // each part of the line in its color.
                        for (glyphs, part_color, start) in line.parts() {
                            let mut x = start as f32 * scale + gutter;
                            for (_, advance, ch) in glyphs {
                                let mut galley = painter.layout_no_wrap(
                                    ch.to_string(),
                                    font.clone(),
                                    color(part_color),
                                );
                                if line.stretch != report::Stretch::Normal {
                                    condense_glyph(&mut galley, line.stretch, scale);
                                }
                                let baseline = galley
                                    .rows
                                    .first()
                                    .and_then(|r| r.glyphs.first().map(|g| r.pos.y + g.pos.y))
                                    .unwrap_or(0.0);
                                let origin =
                                    pos2(x, line.baseline as f32 * scale + gutter - baseline);
                                painter.add(
                                    egui::epaint::TextShape::new(
                                        turn.point(center, origin),
                                        galley,
                                        color(part_color),
                                    )
                                    .with_angle(turn.angle()),
                                );
                                x += *advance as f32 * scale;
                            }
                        }
                        // Underlines and strikethroughs, in the line's clip.
                        for (decoration, decoration_color) in line.decorations() {
                            painter.rect_filled(
                                turn.rect(center, rect(&decoration)),
                                CornerRadius::ZERO,
                                color(decoration_color),
                            );
                        }
                    }
                    // One accessible label per physical line, without any
                    // field editor or interaction in the read-only scene. A
                    // run that continues a line (a caption's value) reads on
                    // from it as written, adding no separator; other objects
                    // on the same baseline keep their own labels. Each label
                    // covers its lines where they are drawn, turned with the
                    // object, and only what of them their clip, the portal
                    // row and the part leave. Only runs that show join a
                    // label's box: the empty edge rects of two runs cut away
                    // on different edges would enclose a box that shows
                    // neither, so a label none of whose runs show keeps its
                    // first run's. A checkbox set's lines are its items'
                    // labels, which name the items below.
                    if object.checks.is_empty() {
                        let mut labels: Vec<(String, Rect)> = Vec::new();
                        for line in &object.text {
                            let text = line.glyphs.iter().map(|g| g.2);
                            let mut area = visible(rect(&part.bounds));
                            if let Some(clip) = &line.clip {
                                area = area.intersect(turn.rect(center, rect(clip)));
                            }
                            let drawn = shown(turn.rect(center, rect(&line.extent())), area);
                            match labels.last_mut() {
                                Some((label, bounds)) if line.continues => {
                                    label.extend(text);
                                    if drawn.is_positive() {
                                        *bounds = if bounds.is_positive() {
                                            bounds.union(drawn)
                                        } else {
                                            drawn
                                        };
                                    }
                                }
                                _ => labels.push((text.collect(), drawn)),
                            }
                        }
                        for (label, bounds) in labels {
                            let response = ui.allocate_rect(bounds, Sense::hover());
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Label, true, &label)
                            });
                        }
                    }
                    // Each item of a checkbox set is a checkbox where it is
                    // drawn, in its own portal row, named by its value even
                    // when the field is too narrow for its label. As Browse
                    // exposes a set the user may not change, it is checked or
                    // not and disabled. Only the part of an item that the
                    // field, its row and the part let show is exposed; an
                    // item cut away entirely, as in the next row or past the
                    // printable width, is not.
                    for check in &object.checks {
                        let shown =
                            visible(rect(&check.item).intersect(r).intersect(rect(&part.bounds)));
                        if !shown.is_positive() {
                            continue;
                        }
                        let response = ui.allocate_rect(shown, Sense::hover());
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::Role::CheckBox,
                                false,
                                check.checked(),
                                &check.value,
                            )
                        });
                    }
                }
            }
        }
    }
    let m = &paper.margins;
    let printable = Rect::from_min_max(
        page.min + vec2(m.left as f32, m.top as f32) * scale,
        page.max - vec2(m.right as f32, m.bottom as f32) * scale,
    );
    for [a, b] in [
        [printable.left_top(), printable.right_top()],
        [printable.right_top(), printable.right_bottom()],
        [printable.right_bottom(), printable.left_bottom()],
        [printable.left_bottom(), printable.left_top()],
    ] {
        painter.add(egui::Shape::dashed_line(
            &[a, b],
            Stroke::new(0.7 / magnify, MARGIN_GUIDE),
            2.0 / magnify,
            3.0 / magnify,
        ));
    }
}
