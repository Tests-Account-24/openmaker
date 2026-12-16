//! Select All, Select Same and marquee rules for the layout hierarchy.

use std::collections::{BTreeMap, BTreeSet};

use om_layout::{ExternalObject, LayoutObject, ObjectKind};

use crate::{GeomRect, ObjectGeom};

pub const ID: &str = "select-all-layout-objects";
pub const LABEL: &str = "Select All";
/// Selecting the objects of the selected objects' kinds. FileMaker runs it
/// as Edit > Select All with Option held on macOS (labeled Select Same) or
/// Shift held on Windows, and as Command-Option-A or Ctrl+Shift+A
/// (client-ui.md, "Select All").
pub const SAME_ID: &str = "select-same-layout-objects";
pub const SAME_LABEL: &str = "Select Same";

/// The kind of selection requested by the active tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectAll {
    Layout,
    Kind(ObjectKind),
    External(ExternalType),
}

/// A frame's role in Select All. Providers that supply only geometry can
/// still participate in the all-object selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Unclassified,
    /// An object of this kind. A plug-in object, or an external object of
    /// an unknown type, is `Object(ObjectKind::External)`.
    Object(ObjectKind),
    /// A chart or web viewer.
    External(ExternalType),
    Panel,
    Excluded,
}

/// The external objects (`ObjectKind::External`) Select All and Select
/// Same tell apart, by their external type code (layout-model.md 5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalType {
    /// `CHRT`.
    Chart,
    /// `WEBV`, or an external object stored without its type in the web
    /// viewer's style ([`LayoutObject::web_viewer`]).
    WebViewer,
}

impl ExternalType {
    /// The object's type when it is a chart or web viewer. A plug-in
    /// object, or an unknown external type, has none.
    pub fn of(object: &LayoutObject) -> Option<Self> {
        if object.web_viewer().is_some() {
            Some(Self::WebViewer)
        } else if object.kind() == ObjectKind::External
            && object
                .external
                .as_ref()
                .is_some_and(|external| external.type_code == ExternalObject::CHART)
        {
            Some(Self::Chart)
        } else {
            None
        }
    }
}

impl SelectAll {
    /// Whether to include a present, finite frame. Selection is independent
    /// of whether edits are available for the object or its panel is front.
    pub fn includes(self, target: Target) -> bool {
        match (self, target) {
            (_, Target::Excluded) => false,
            (Self::Layout, _) => true,
            (Self::Kind(requested), Target::Object(kind)) => kind == requested,
            // Every external object is still of the stored kind External,
            // whatever its type.
            (Self::Kind(ObjectKind::External), Target::External(_)) => true,
            (Self::External(requested), Target::External(external)) => external == requested,
            (Self::Kind(_) | Self::External(_), _) => false,
        }
    }
}

/// The object kinds Select Same selects: those of the selected objects
/// that Select All can select by kind. Panels, and objects inside groups,
/// portals, button bars and popovers, add none, so a selection of only
/// those has nothing to match. Nor does a plug-in object or an external
/// object of an unknown type, which no tool's Select All selects. Taking
/// every selected kind, rather than one, is OpenMaker's choice: FileMaker
/// documents one selected object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SameKinds(Vec<SelectAll>);

impl SameKinds {
    pub fn of(selected: impl IntoIterator<Item = Target>) -> Self {
        let mut kinds = Vec::new();
        for target in selected {
            let kind = match target {
                Target::Object(kind) if kind != ObjectKind::External => SelectAll::Kind(kind),
                Target::External(external) => SelectAll::External(external),
                _ => continue,
            };
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        Self(kinds)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether to include a present, finite frame, as the active tool's
    /// Select All of one of these kinds would.
    pub fn includes(&self, target: Target) -> bool {
        self.0.iter().any(|kind| kind.includes(target))
    }
}

/// The object's selection unit when hit by a marquee.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarqueeRole {
    #[default]
    Frame,
    GroupMember(u64),
    TabControl,
    OnTab(u64),
}

#[derive(Clone, Copy, Debug, Default)]
enum Branch {
    #[default]
    Layout,
    TabControl,
    SlideControl,
    Excluded,
}

impl Branch {
    fn visit(self, object: &LayoutObject) -> (Target, Self) {
        use ObjectKind::*;
        match (self, object.kind()) {
            (Self::Layout, TabControl) => (Target::Excluded, Self::TabControl),
            (Self::Layout, SlideControl) => (Target::Excluded, Self::SlideControl),
            (Self::TabControl, TabPanel) | (Self::SlideControl, SlidePanel) => {
                (Target::Panel, Self::Layout)
            }
            (Self::Layout, Popover | TabPanel | SlidePanel) => (Target::Excluded, Self::Excluded),
            (Self::Layout, External) => (
                ExternalType::of(object).map_or(Target::Object(External), Target::External),
                Self::Excluded,
            ),
            // A group or other ordinary container is one selection unit.
            (Self::Layout, kind) => (Target::Object(kind), Self::Excluded),
            _ => (Target::Excluded, Self::Excluded),
        }
    }
}

/// Selection scope carried along the provider's existing geometry walk.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scope {
    branch: Branch,
    enclosing: MarqueeRole,
}

impl Scope {
    /// The object's roles and the scope of its children.
    pub fn visit(self, object: &LayoutObject) -> (Target, MarqueeRole, Self) {
        let (target, branch) = self.branch.visit(object);
        let (role, enclosing) = match (self.branch, object.kind()) {
            (Branch::Layout, ObjectKind::Group) => {
                (self.enclosing, MarqueeRole::GroupMember(object.id))
            }
            (Branch::Layout, ObjectKind::TabControl) => {
                (MarqueeRole::TabControl, MarqueeRole::OnTab(object.id))
            }
            _ => (self.enclosing, self.enclosing),
        };
        (target, role, Self { branch, enclosing })
    }
}

/// Whether to include partial intersections or only fully enclosed frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Intersects,
    Contains,
}

/// An object or field draft's current frame in layout points.
pub struct MarqueeFrame<'a> {
    pub index: usize,
    pub object: Option<&'a ObjectGeom>,
    pub rect: GeomRect,
    pub visible: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MarqueeSelection {
    pub indices: BTreeSet<usize>,
    /// Draw one set of handles and include the selected inactive panel outlines.
    pub aggregate: bool,
    /// Outer frames for fully selected tab controls. The controls themselves
    /// are represented in the selection by their panels.
    pub tab_controls: BTreeMap<u64, usize>,
}

/// Select from the finite frames provided by the window. A group is one
/// selection unit even when only a member is crossed. A fully enclosed tab
/// control selects its panels and their content without switching panels.
pub fn marquee(
    bounds: GeomRect,
    coverage: Coverage,
    frames: &[MarqueeFrame<'_>],
) -> MarqueeSelection {
    let groups: BTreeMap<_, _> = frames
        .iter()
        .rev()
        .filter_map(|frame| {
            let object = frame.object?;
            (object.selection == Target::Object(ObjectKind::Group)).then_some((object.key, frame))
        })
        .collect();
    let enclosed_tabs: BTreeMap<_, _> = frames
        .iter()
        .filter_map(|frame| {
            let object = frame.object?;
            (frame.visible
                && object.marquee == MarqueeRole::TabControl
                && contains(bounds, frame.rect))
            .then_some((object.key, frame.index))
        })
        .collect();
    let mut result = MarqueeSelection::default();
    for frame in frames {
        let role = frame
            .object
            .map_or(MarqueeRole::Frame, |object| object.marquee);
        match role {
            MarqueeRole::OnTab(key) if enclosed_tabs.contains_key(&key) => {
                if frame
                    .object
                    .is_some_and(|object| SelectAll::Layout.includes(object.selection))
                {
                    result.indices.insert(frame.index);
                    result.aggregate = true;
                    result.tab_controls.insert(key, enclosed_tabs[&key]);
                }
            }
            MarqueeRole::TabControl
                if frame
                    .object
                    .is_some_and(|object| enclosed_tabs.contains_key(&object.key)) => {}
            _ if !frame.visible => {}
            MarqueeRole::GroupMember(key) => {
                if let Some(group) = groups.get(&key).filter(|group| group.visible) {
                    let hit = match coverage {
                        Coverage::Contains => contains(bounds, group.rect),
                        Coverage::Intersects => intersects(bounds, frame.rect),
                    };
                    if hit {
                        result.indices.insert(group.index);
                        result.aggregate = true;
                    }
                }
            }
            _ => {
                let hit = match coverage {
                    Coverage::Contains => contains(bounds, frame.rect),
                    Coverage::Intersects => intersects(bounds, frame.rect),
                };
                if hit {
                    result.indices.insert(frame.index);
                    result.aggregate |= frame.object.is_some_and(|object| {
                        object.selection == Target::Object(ObjectKind::Group)
                    });
                }
            }
        }
    }
    // A legacy or damaged control with no selectable panel frames can still
    // be picked by its own frame.
    for (key, index) in enclosed_tabs {
        if !result.tab_controls.contains_key(&key) {
            result.indices.insert(index);
        }
    }
    result
}

fn contains(bounds: GeomRect, frame: GeomRect) -> bool {
    bounds.left <= frame.left
        && bounds.right >= frame.right
        && bounds.top <= frame.top
        && bounds.bottom >= frame.bottom
}

fn intersects(bounds: GeomRect, frame: GeomRect) -> bool {
    bounds.left <= frame.right
        && bounds.right >= frame.left
        && bounds.top <= frame.bottom
        && bounds.bottom >= frame.top
}
