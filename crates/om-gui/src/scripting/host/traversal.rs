//! Go to Next Field and Go to Previous Field in Browse (script-runtime.md
//! 13.24). The layout can put a field of the parent between two columns
//! of a portal. Only crossing the portal's own last or first column wraps
//! to another row. Do not expand every column for every related record.

use std::collections::BTreeSet;

use om_data::runtime::{ErrorCode, HostError, HostResult, Mode};
use om_layout::{panels::PanelContents, ObjectKind};

use super::{Act, PortalRow, WorkerHost};
use crate::scripting::WindowState;

#[derive(Clone, Debug)]
pub(crate) struct Destination {
    window: u32,
    layout: u32,
    record: Option<i64>,
    object: u64,
    row: Option<PortalRow>,
}

enum RowMove {
    Enter,
    Stay(PortalRow),
    Advance(PortalRow),
}

struct Stop {
    object: u64,
    portal: Option<u64>,
}

pub(super) fn visible(layout: &om_layout::Layout, state: &WindowState) -> impl Fn(u64) -> bool {
    let panels = PanelContents::for_window(&layout.objects);
    let front = crate::calc::front_panels(&state.panels, state.layout);
    let open = state
        .popovers
        .get(&layout.id)
        .copied()
        .into_iter()
        .collect();
    move |object| panels.visible(object, &front, &open)
}

impl WorkerHost<'_> {
    /// False leaves a layout without a stored field order to the usual
    /// top-to-bottom order.
    pub(super) fn follow_tab_order(&mut self, forward: bool) -> HostResult<bool> {
        let Some(layout) = self.s.file.window.state.layout else {
            return Ok(false);
        };
        let Some(render) = self.render(layout) else {
            return Ok(false);
        };
        let objects = &render.layout.objects;
        let mut fields: Vec<_> = objects
            .objects
            .iter()
            .filter(|o| {
                o.tab_order > 0 && o.kind() == ObjectKind::Field && o.field_spec().is_some()
            })
            .collect();
        if fields.is_empty() {
            return Ok(false);
        }
        fields.sort_by_key(|o| o.tab_order);
        let shown = visible(&render.layout, &self.s.file.window.state);
        let mut stops = Vec::new();
        for field in fields.into_iter().filter(|o| shown(o.id)) {
            let portal = crate::document::portals::enclosing(&render.layout, field.id);
            if portal.is_some() || render.field_bindings.contains_key(&field.id) {
                stops.push(Stop {
                    object: field.id,
                    portal,
                });
            }
        }
        if !forward {
            stops.reverse();
        }
        let current = self.focused_object();
        let from = stops.iter().position(|s| Some(s.object) == current);
        let start = from.map_or(0, |i| i + 1);
        let active = self
            .s
            .file
            .window
            .state
            .portal
            .filter(|row| from.is_some_and(|i| stops[i].portal == Some(row.object)));
        // A wrap within the portal precedes the next layout position.
        // An intervening field on the layout keeps its own position.
        if let Some(row) = active {
            let in_portal = |s: &Stop| s.portal == Some(row.object);
            if !stops[start..].iter().any(in_portal) {
                if let Some(first) = stops.iter().find(|s| in_portal(s)) {
                    if let Some(next) = self.traversal_row(
                        row.object,
                        first.object,
                        RowMove::Advance(row),
                        forward,
                    )? {
                        return self.traverse(layout, first.object, Some(next));
                    }
                }
            }
        }
        let mut empty = BTreeSet::new();
        for (i, stop) in stops
            .iter()
            .enumerate()
            .cycle()
            .skip(start)
            .take(stops.len())
        {
            let Some(id) = stop.portal else {
                return self.traverse(layout, stop.object, None);
            };
            if empty.contains(&id) {
                continue;
            }
            let movement = match active {
                Some(row) if row.object == id && i >= start => RowMove::Stay(row),
                _ => RowMove::Enter,
            };
            if let Some(row) = self.traversal_row(id, stop.object, movement, forward)? {
                return self.traverse(layout, stop.object, Some(row));
            }
            empty.insert(id);
        }
        Ok(true)
    }

    fn traversal_row(
        &mut self,
        id: u64,
        field: u64,
        movement: RowMove,
        forward: bool,
    ) -> HostResult<Option<PortalRow>> {
        let portal = self.portal_by_id(id).ok_or(HostError::Unsupported)?;
        if portal.ordered || self.s.file.occurrence == Some(portal.occurrence) {
            return Err(HostError::Unsupported);
        }
        let rows = self.portal_rows(&portal)?;
        let index = match movement {
            RowMove::Enter if rows.is_empty() => return Ok(None),
            RowMove::Enter if forward => 0,
            RowMove::Enter => rows.len() - 1,
            RowMove::Advance(row) | RowMove::Stay(row) => {
                let current = match row.identity {
                    Some(identity) => rows.iter().position(|r| *r == identity),
                    None => usize::try_from(row.row)
                        .ok()
                        .and_then(|n| n.checked_sub(portal.first.saturating_add(1))),
                }
                .filter(|&i| i < rows.len())
                .ok_or(ErrorCode::RECORD_MISSING)?;
                if matches!(movement, RowMove::Stay(_)) {
                    current
                } else if forward && current + 1 < rows.len() {
                    current + 1
                } else if !forward && current > 0 {
                    current - 1
                } else {
                    return Ok(None);
                }
            }
        };
        Ok(Some(PortalRow {
            object: id,
            occurrence: portal.occurrence,
            row: (portal.first as u64).saturating_add(index as u64 + 1),
            identity: Some(rows[index]),
            binding: crate::scripting::PortalBinding::Position,
            field: Some(field),
            repetition: 1,
        }))
    }

    fn traverse(&mut self, layout: u32, object: u64, row: Option<PortalRow>) -> HostResult<bool> {
        let window = &self.s.file.window;
        let target = Destination {
            window: window.id(),
            layout,
            record: window.state.record,
            object,
            row,
        };
        self.run_act(Act::Traverse(target), 0)?;
        Ok(true)
    }

    /// An exit trigger may have left the record or hidden the field.
    /// Never bring a back panel forward as a side effect of traversal.
    pub(super) fn enter_destination(&mut self, target: Destination) -> HostResult {
        let window = &self.s.file.window;
        if window.id() != target.window
            || window.state.layout != Some(target.layout)
            || window.state.mode != Mode::Browse
            || window.state.record != target.record
        {
            return Err(HostError::Unsupported);
        }
        let render = self.render(target.layout).ok_or(HostError::Unsupported)?;
        if !visible(&render.layout, &self.s.file.window.state)(target.object) {
            return Err(HostError::Unsupported);
        }
        let object = render
            .layout
            .objects
            .get(target.object)
            .ok_or(HostError::Unsupported)?;
        let select = object
            .field_obj
            .as_ref()
            .is_some_and(om_layout::FieldObject::tab_selects_content);
        let spec = object.field_spec().ok_or(HostError::Unsupported)?;
        if spec.repetition > 1 {
            return Err(HostError::Unsupported);
        }
        if let Some(row) = target.row {
            if om_layout::occurrence_id(spec.table_key) != Some(row.occurrence) {
                return Err(HostError::Unsupported);
            }
            return self.perform(Act::Portal {
                target: super::PortalTarget::Object(target.layout),
                row: target.row,
                select,
            });
        }
        let field = render
            .field_bindings
            .get(&target.object)
            .ok_or(HostError::Unsupported)?;
        if render.layout.def.as_ref().map(|d| d.table_alias_key) != Some(spec.table_key) {
            return Err(HostError::Unsupported);
        }
        self.s.file.window.state.select = select;
        self.s.file.window.state.selection = None;
        self.focus_field_object(Some(field.clone()), Some(target.object), None);
        Ok(())
    }
}
