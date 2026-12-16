//! Static layout artwork. The design canvas supplies draft frames and owns
//! all interaction. No record values are read, and no calculations or
//! actions are run here.

use std::borrow::Cow;
use std::collections::BTreeSet;

use egui::{pos2, vec2, Color32, CornerRadius, FontId, Rect, Stroke, StrokeKind, Ui};
use om_data::{formula, host::CalcSchema};
use om_layout::{Layout, ObjectKind, TextRun};

use super::{
    color, layout_cache::LayoutCache, line, paint_box, paint_label_icon, paint_library_image,
    paint_styled_box, paint_turned_text, rich_text, scaled_text, ButtonIconMode, LabelTurn,
    Session,
};

pub(crate) struct Surface<'a> {
    layout: &'a Layout,
    cache: &'a LayoutCache,
    schema: Option<&'a CalcSchema>,
}

#[derive(Default)]
pub(crate) struct TabArtwork {
    framed_panels: BTreeSet<u64>,
    pub(crate) selected_labels: Vec<Rect>,
}

impl<'a> Surface<'a> {
    pub(super) fn new(
        session: &'a Session,
        cache: &'a LayoutCache,
        schema: Option<&'a CalcSchema>,
    ) -> Option<Self> {
        let crate::session::RenderState::Loaded(render) = &session.render else {
            return None;
        };
        let layout = &render.layout;
        (session.layout.map(u64::from) == Some(layout.id)).then_some(Self {
            layout,
            cache,
            schema,
        })
    }

    pub(crate) fn background(&self) -> Option<Color32> {
        self.cache
            .background_style(self.layout, 1, 1)
            .background
            .map(color)
    }

    pub(crate) fn paint_parts(&self, ui: &Ui, surface: Rect) {
        for part in &self.layout.parts {
            let rect = Rect::from_min_size(
                pos2(surface.left(), surface.top() + part.top as f32),
                vec2(surface.width(), part.height as f32),
            );
            if !rect.is_finite() || !rect.is_positive() || !ui.clip_rect().intersects(rect) {
                continue;
            }
            let style = self.cache.part_style(self.layout, part, 1, 1);
            let library = (self.cache, self.layout);
            paint_styled_box(ui, library, rect, &style, ObjectKind::Rectangle);
        }
    }

    fn paint_web_viewer(&self, ui: &Ui, rect: Rect, object: &om_layout::LayoutObject) {
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
        // The glyph occupies three quarters of its grid. At this size it
        // covers about 31% of the viewer's shorter side, as in the reference.
        let grid = rect.width().min(rect.height()) * (5.0 / 12.0);
        crate::icons::paint(
            &painter,
            Rect::from_center_size(rect.center(), vec2(grid, grid)),
            crate::icons::Icon::WebViewer,
            Color32::from_gray(156),
            Color32::TRANSPARENT,
        );
        let caption = rect.shrink(2.0);
        if !caption.is_positive() || !painter.clip_rect().intersects(caption) {
            return;
        }
        let text = web_viewer_caption(object.calcs.web_address_source.as_deref(), self.schema);
        let ink = crate::theme::TEXT;
        let mut job =
            egui::text::LayoutJob::simple(text, FontId::proportional(12.0), ink, caption.width());
        job.wrap.max_rows = 1;
        let galley = super::layer_galley(ui, job);
        painter
            .with_clip_rect(painter.clip_rect().intersect(caption))
            .galley(caption.min, galley, ink);
    }

    /// The canvas keeps the portal's ordinary editing frame. Its caption
    /// belongs below the authored row, which paints through the child objects.
    pub(crate) fn paint_portal_caption(&self, ui: &Ui, key: u64, rect: Rect) -> bool {
        let Some(object) = self
            .cache
            .object(self.layout, key)
            .filter(|object| object.kind() == ObjectKind::Portal)
        else {
            return false;
        };
        let style = self.cache.formatted_style(self.layout, object, &[], 1, 1);
        let Some(geometry) = super::portals::PortalGeometry::new(object, rect, &style) else {
            return true;
        };
        let mut room = geometry.viewport.shrink(3.0);
        room.min.y = room
            .top()
            .max(geometry.viewport.top() + geometry.row_height);
        let clip = ui.clip_rect().intersect(room);
        if !clip.is_positive() {
            return true;
        }
        let name = self
            .schema
            .zip(object.portal.as_ref())
            .and_then(|(schema, portal)| {
                let occurrence = om_layout::occurrence_id(portal.table_alias_key)?;
                schema
                    .occurrence(occurrence)
                    .map(|occurrence| occurrence.name.as_str())
                    .or_else(|| {
                        schema
                            .external_occurrence(occurrence)
                            .map(|occurrence| occurrence.name.as_str())
                    })
            })
            .map(|name| &name[..name.floor_char_boundary(1024)])
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("Portal");
        let ink = crate::theme::TEXT;
        let mut job = egui::text::LayoutJob::simple(
            name.to_owned(),
            crate::theme::small(),
            ink,
            room.width(),
        );
        job.wrap.max_rows = 1;
        let galley = super::layer_galley(ui, job);
        if galley.size().y <= room.height() {
            ui.painter().with_clip_rect(clip).galley(
                pos2(room.left(), room.bottom() - galley.size().y),
                galley,
                ink,
            );
        }
        true
    }

    /// Draw the saved headers and front-panel background before the canvas
    /// paints the panel's children. Collect selected labels' ink bounds so
    /// their editing frames can be painted above the artwork.
    fn paint_tabs(
        &self,
        ui: &mut Ui,
        control: &om_layout::LayoutObject,
        rect: Rect,
        (visible, artwork, selected): (&dyn Fn(u64) -> bool, &mut TabArtwork, bool),
    ) -> bool {
        let Some(tab) = control
            .tab
            .as_ref()
            .filter(|tab| tab.tab_height > 0 && rect.is_positive())
        else {
            return false;
        };
        let height = (tab.tab_height as f32).min(rect.height());
        let panels = control
            .children
            .iter()
            .filter_map(|&id| self.cache.object(self.layout, id))
            .filter(|panel| {
                panel.parent == Some(control.id) && panel.kind() == ObjectKind::TabPanel
            });

        let clip = ui.clip_rect();
        ui.set_clip_rect(clip.intersect(rect.expand(1.0)));
        let body = Rect::from_min_max(rect.left_top() + vec2(0.0, height), rect.max);
        let front = panels.clone().find(|panel| visible(panel.id));
        let mut front_painted = false;
        if let Some(front) = front.filter(|_| body.is_positive()) {
            let style = self.cache.formatted_style(self.layout, front, &[], 1, 7);
            paint_box(ui, body, &style, ObjectKind::Rectangle);
            front_painted = true;
        }
        let scale = ui
            .ctx()
            .layer_transform_to_global(ui.layer_id())
            .map_or(1.0, |transform| transform.scaling);
        let mut painted = front_painted;
        for panel in panels {
            let Some(position) = panel.tab_panel.as_ref().filter(|info| info.tab_width > 0) else {
                continue;
            };
            let header = Rect::from_min_size(
                pos2(rect.left() + position.tab_left_edge as f32, rect.top()),
                vec2(position.tab_width as f32, height),
            );
            if !header.intersect(rect).is_positive() {
                continue;
            }
            let active = front.is_some_and(|front| front.id == panel.id);
            front_painted |= active;
            painted = true;
            if !ui.clip_rect().intersects(header) {
                continue;
            }
            let state = if active { 7 } else { 1 };
            let mut style = self
                .cache
                .formatted_style(self.layout, panel, &[], 1, state);
            let mut box_rect = header;
            if active
                && body.is_positive()
                && style.background.is_some_and(|fill| color(fill).is_opaque())
            {
                // Join the active tab to its panel by covering the panel's
                // top border under the tab and omitting the tab's bottom rule.
                box_rect.max.y += super::border_width(&style, 0).unwrap_or_default() * 0.5;
                style.border_width[2] = None;
            }
            paint_box(ui, box_rect, &style, ObjectKind::Rectangle);
            let Some(label) = panel.text.as_deref().filter(|text| !text.is_empty()) else {
                continue;
            };
            let mut text = self.cache.text_style(self.layout, panel, &[], state);
            let defaults = self.cache.text_style(self.layout, control, &[], state);
            text.font_size = text.font_size.or(defaults.font_size);
            text.color = text.color.or(defaults.color);
            text.text_align = Some(2);
            let [top, right, bottom, left] =
                text.padding.map(|value| value.unwrap_or_default() as f32);
            let label_rect = Rect::from_min_max(
                header.min + vec2(left, top),
                header.max - vec2(right, bottom),
            );
            if !label_rect.is_positive() {
                continue;
            }
            let galley = ui.fonts_mut(|fonts| {
                let job = rich_text::layout_job(fonts, label, &text, None, label_rect.width());
                scaled_text::layout_galley(fonts, job, scale)
            });
            let space = (label_rect.height() - galley.size().y).max(0.0);
            let origin = pos2(label_rect.center().x, label_rect.top() + space * 0.5);
            let painter = ui
                .painter()
                .with_clip_rect(ui.clip_rect().intersect(label_rect));
            if selected {
                artwork.selected_labels.push(
                    galley
                        .mesh_bounds
                        .translate(origin.to_vec2())
                        .expand(1.0)
                        .intersect(painter.clip_rect()),
                );
            }
            painter.galley(
                origin,
                galley,
                text.color.map(color).unwrap_or(Color32::BLACK),
            );
        }
        ui.set_clip_rect(clip);
        if let Some(front) = front.filter(|_| front_painted) {
            artwork.framed_panels.insert(front.id);
        }
        painted
    }

    /// Paint the object in its current draft frame. Unsupported objects
    /// keep the canvas's outline and caption.
    pub(crate) fn paint_object(
        &self,
        ui: &mut Ui,
        key: u64,
        rect: Rect,
        field_caption: &str,
        draft_words: Option<&str>,
        tabs: (&dyn Fn(u64) -> bool, &mut TabArtwork, bool),
    ) -> bool {
        let Some(object) = self.cache.object(self.layout, key) else {
            return false;
        };
        let kind = object.kind();
        if kind == ObjectKind::TabControl {
            return self.paint_tabs(ui, object, rect, tabs);
        }
        if kind == ObjectKind::TabPanel {
            // The parent paints the panel frame and headers. Canvas traversal
            // still owns visibility, selection and drawing the children.
            return tabs.1.framed_panels.contains(&key);
        }
        if kind == ObjectKind::Group && object.script_step().is_none() {
            // A plain group has no artwork of its own. Its drawable members
            // are painted by the canvas in stored order.
            return object.children.iter().any(|&child| {
                child != key
                    && self.cache.object(self.layout, child).is_some_and(|member| {
                        member.parent == Some(key)
                            && member.bounds.as_ref().is_some_and(|bounds| {
                                [bounds.left, bounds.top, bounds.right, bounds.bottom]
                                    .into_iter()
                                    .all(f64::is_finite)
                            })
                    })
            });
        }
        let web_viewer = object.web_viewer().is_some();
        if !web_viewer
            && !matches!(
                kind,
                ObjectKind::Field
                    | ObjectKind::Text
                    | ObjectKind::Rectangle
                    | ObjectKind::RoundedRectangle
                    | ObjectKind::Oval
                    | ObjectKind::Line
                    | ObjectKind::Button
                    | ObjectKind::PopoverButton
                    | ObjectKind::Popover
                    | ObjectKind::Graphic
            )
        {
            return false;
        }
        if kind != ObjectKind::Line && !rect.is_positive() {
            return false;
        }
        if !ui.clip_rect().intersects(rect.expand(1.0)) {
            return true;
        }
        let style = self.cache.formatted_style(self.layout, object, &[], 1, 1);
        if kind == ObjectKind::Popover
            && style.background.is_none()
            && (0..4).all(|side| super::border_width(&style, side).is_none())
            && super::background_images(self.layout, &style, kind)
                .next()
                .is_none()
        {
            return false;
        }
        if kind == ObjectKind::Line {
            line::paint(ui.painter(), rect, object.flags, &style);
            return true;
        }
        let library = (self.cache, self.layout);
        paint_styled_box(ui, library, rect, &LabelTurn::frame(object, &style), kind);
        if (web_viewer || matches!(kind, ObjectKind::Field | ObjectKind::Text))
            && !(0..4).any(|side| {
                super::border_width(&style, side).is_some()
                    && style.border_color[side].is_none_or(|c| color(c).a() > 0)
            })
        {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.0, crate::theme::HAIRLINE),
                StrokeKind::Inside,
            );
        }
        if web_viewer {
            self.paint_web_viewer(ui, rect, object);
            return true;
        }
        if kind == ObjectKind::Graphic {
            let Some(image) = object.graphic.as_ref().filter(|g| g.library_key != 0) else {
                return false;
            };
            if self
                .cache
                .library_image(self.layout, image.library_key, None)
                .is_none()
            {
                return false;
            }
            paint_library_image(ui, self.cache, self.layout, image.library_key, rect, None);
            return true;
        }
        if matches!(
            kind,
            ObjectKind::Text | ObjectKind::Field | ObjectKind::Button | ObjectKind::PopoverButton
        ) {
            let button = matches!(kind, ObjectKind::Button | ObjectKind::PopoverButton);
            let text = if kind == ObjectKind::Field {
                Cow::Borrowed(field_caption)
            } else if !button && !object.shows_label() {
                return false;
            } else if let Some(words) = draft_words {
                Cow::Borrowed(words)
            } else if object.text_runs.is_empty() {
                Cow::Borrowed(object.text.as_deref().unwrap_or_default())
            } else {
                Cow::Owned(
                    object
                        .text_runs
                        .iter()
                        .map(|run| match run {
                            TextRun::Literal(text) => Cow::Borrowed(text.as_str()),
                            TextRun::MergeField(name) => Cow::Owned(format!("<<{name}>>")),
                        })
                        .collect(),
                )
            };
            let text_style = self.cache.text_style(self.layout, object, &[], 1);
            let rich = draft_words
                .is_none()
                .then_some(object.rich_text.as_ref())
                .flatten();
            let label = if button {
                let (label, has_icon) = paint_label_icon(
                    ui,
                    self.cache,
                    (self.layout, object),
                    rect,
                    (&text, &text_style, rich),
                    ButtonIconMode::Layout,
                    (1, style.border_color[0]),
                );
                let Some(label) = label else {
                    return has_icon;
                };
                label
            } else {
                rect
            };
            let _ = paint_turned_text(
                ui,
                label,
                &text,
                &text_style,
                rich,
                None,
                LabelTurn::read(object).unwrap_or_default(),
            );
        }
        true
    }
}

fn web_viewer_caption(source: Option<&[formula::Token]>, schema: Option<&CalcSchema>) -> String {
    let Some(tokens) = source.filter(|tokens| !tokens.is_empty()) else {
        return "Web Viewer".into();
    };
    // A pending or unavailable schema cannot tell us which names are missing.
    if schema.is_none()
        && tokens.iter().any(|token| match token {
            formula::Token::Field(_) | formula::Token::CustomFunction(_) => true,
            formula::Token::PluginFunction(id) => formula::catalog::builtin(*id).is_none(),
            _ => false,
        })
    {
        return "Web Viewer".into();
    }
    let names: &dyn formula::Names = match schema {
        Some(schema) => schema.names(),
        None => &formula::NoNames,
    };
    let ctx = formula::Context {
        decimal_comma: schema.is_some_and(|schema| schema.locale.decimal_separator == ','),
        ..formula::Context::new(names)
    };
    let mut text = formula::print(tokens, &ctx);
    // Limit the text passed to the single-line painter, even for a long
    // data URL. egui needs LF to clip at the stored formula's line breaks.
    text.truncate(text.floor_char_boundary(1024));
    if text.contains('\r') {
        text = text.replace('\r', "\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_viewer_caption_keeps_line_breaks_and_waits_for_field_names() {
        let mut schema = CalcSchema::new("Items", om_data::calc::Locale::en_us());
        let names = schema.names_mut();
        names.add_occurrence(0xd0_0002, "Items", 0x8002);
        names.add_field(0x8002, 2, "Name");
        let source = "\"https://example.invalid/?q=\" &\rItems::Name";
        let compiled = formula::compile(source, &formula::Context::new(names)).unwrap();
        let tokens = Some(compiled.tokens.as_slice());

        assert_eq!(web_viewer_caption(tokens, None), "Web Viewer");
        assert_eq!(
            web_viewer_caption(tokens, Some(&schema)),
            "\"https://example.invalid/?q=\" &\nItems::Name"
        );
        assert_eq!(
            web_viewer_caption(Some(&compiled.tokens[..1]), None),
            "\"https://example.invalid/?q=\""
        );
    }
}
