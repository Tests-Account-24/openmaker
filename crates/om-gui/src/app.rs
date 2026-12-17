//! The top-level OpenMaker window, laid out like a FileMaker document
//! window: menu bar, status toolbar, layout bar, then the file's content. With
//! no file open it shows the Hosts dialog instead.
//!
//! Drawing code never calls the provider. It records [`Action`]s, which the app
//! applies after the frame is laid out; actions that need data become worker
//! requests, and replies are folded back in at the start of the next frame.

use egui::{
    vec2, CornerRadius, Id, Key, KeyboardShortcut, Modifiers, RichText, Ui, ViewportCommand,
};
use om_data::found::FindRequest;
use om_data::layout_move::{Delta, NudgeDirection, NudgeStep};
use om_data::scripts::save_records::{Format as SaveFormat, SaveRecords};
use om_data::{DataError, DataProvider, LocalOpen};

use crate::connect::{self, ConnectForm, ConnectStatus};
use crate::content;
use crate::content::PartsSent;
use crate::icons::{self, Icon};
use crate::layout_bar::{self, LayoutBarContext};
use crate::layout_setup::{LayoutSetup, LayoutSetupAnswer};
use crate::licensing::{LicenseAction, LicenseDialog, LicenseKey, LicenseOperation};
use crate::manage_layouts::{ManageLayouts, ManageLayoutsResult};
use crate::menubar::{self, MenuContext};
use crate::new_layout::{NewLayout, NewLayoutAnswer};
use crate::part_setup::{PartRow, PartSetup, PartSetupAnswer};
use crate::session::{PageKey, Session, Target, DEFAULT_PAGE_SIZE};
use crate::theme;
use crate::toolbar::{self, ToolbarContext};
use crate::widgets;
use crate::worker::{self, PollError, Reply, Request, Worker};

pub mod mobile;
mod portal_clicks;
mod recovery;
mod scripts;
mod trackpad;
mod web_viewers;
mod window_styles;
pub use window_styles::CardFrame;
mod windows;
use crate::scripting::Start;

/// The window title when no file is open.
pub const APP_TITLE: &str = "OpenMaker";

/// FileMaker's four modes. The View menu checks the current one; the
/// toolbar and layout bar change with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Work with records.
    #[default]
    Browse,
    /// Enter find requests.
    Find,
    /// Design the layout.
    Layout,
    /// See the printed result.
    Preview,
}

impl Mode {
    pub const ALL: [Self; 4] = [Self::Browse, Self::Find, Self::Layout, Self::Preview];

    /// The View menu label.
    pub fn menu_label(self) -> &'static str {
        match self {
            Self::Browse => "Browse Mode",
            Self::Find => "Find Mode",
            Self::Layout => "Layout Mode",
            Self::Preview => "Preview Mode",
        }
    }

    /// FileMaker's mode shortcut (Cmd/Ctrl + B, F, L, U).
    pub fn shortcut(self) -> KeyboardShortcut {
        let key = match self {
            Self::Browse => Key::B,
            Self::Find => Key::F,
            Self::Layout => Key::L,
            Self::Preview => Key::U,
        };
        KeyboardShortcut::new(Modifiers::COMMAND, key)
    }

    /// The script runtime's name for the mode.
    pub fn runtime(self) -> om_data::runtime::Mode {
        match self {
            Self::Browse => om_data::runtime::Mode::Browse,
            Self::Find => om_data::runtime::Mode::Find,
            Self::Layout => om_data::runtime::Mode::Layout,
            Self::Preview => om_data::runtime::Mode::Preview,
        }
    }
}

/// How records are presented, mirroring FileMaker's View As choices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    /// One record at a time.
    #[default]
    Form,
    /// The records one after another.
    List,
    /// The records as a spreadsheet grid.
    Table,
}

impl From<crate::scripting::View> for ViewMode {
    fn from(view: crate::scripting::View) -> Self {
        match view {
            crate::scripting::View::Form => ViewMode::Form,
            crate::scripting::View::List => ViewMode::List,
            crate::scripting::View::Table => ViewMode::Table,
        }
    }
}

impl From<ViewMode> for crate::scripting::View {
    fn from(view: ViewMode) -> Self {
        match view {
            ViewMode::Form => crate::scripting::View::Form,
            ViewMode::List => crate::scripting::View::List,
            ViewMode::Table => crate::scripting::View::Table,
        }
    }
}

impl ViewMode {
    pub const ALL: [Self; 3] = [Self::Form, Self::List, Self::Table];

    pub fn label(self) -> &'static str {
        match self {
            Self::Form => "Form",
            Self::List => "List",
            Self::Table => "Table",
        }
    }
}

/// An Edit menu command on the field the user is typing in
/// (`OpenMakerApp::edit_field`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditCommand {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Clear,
    SelectAll,
}

/// Where keys a keyboard commit held for the next frame were typed
/// (`OpenMakerApp::shortcuts`): the window's file, mode, layout and record,
/// and the active field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct HeldKeysOwner {
    file: u64,
    mode: Mode,
    record: Option<(u32, i64)>,
    field: Option<String>,
}

/// The target of a field command at the time it was chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FieldMenuTarget {
    owner: HeldKeysOwner,
    object: Option<u64>,
    related: Option<crate::document::RelatedFocus>,
    focused: Option<egui::Id>,
    container: Option<crate::document::ContainerSelection>,
}

/// Whether a field editor applies `event` to its text or selection: typed
/// text, a paste or cut, an input method's text, a key pressed.
fn edits_text(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Text(_)
            | egui::Event::Paste(_)
            | egui::Event::Cut
            | egui::Event::Ime(_)
            | egui::Event::Key { pressed: true, .. }
    )
}

/// The keys that move to another field depend on the field's options.
#[derive(Clone, Copy)]
struct FieldTraversal {
    enter: bool,
    return_key: bool,
}

impl FieldTraversal {
    fn matches(self, event: &egui::Event) -> bool {
        crate::document::tab_key(event).is_some()
            || (self.enter && crate::keypad::is_enter_press(event))
            || (self.return_key && crate::keypad::is_return_press(event))
    }
}

/// Insert has first claim on Command-minus and Shift-Command-N while
/// editing. The input queue and the menu dispatcher must agree on them.
fn insert_shortcut(event: &egui::Event) -> Option<u16> {
    let egui::Event::Key {
        key,
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    let (required, step) = match key {
        Key::Minus => (Modifiers::COMMAND, steps::INSERT_CURRENT_DATE),
        Key::Semicolon => (Modifiers::COMMAND, steps::INSERT_CURRENT_TIME),
        Key::N => (
            Modifiers::COMMAND.plus(Modifiers::SHIFT),
            steps::INSERT_CURRENT_USER_NAME,
        ),
        Key::I => (Modifiers::COMMAND, steps::INSERT_FROM_INDEX),
        Key::Quote => (Modifiers::COMMAND, steps::INSERT_FROM_LAST_VISITED),
        _ => return None,
    };
    modifiers.matches_logically(required).then_some(step)
}

/// A menu step on the field entered: a menu shown outside egui (the macOS
/// system menu bar, OpenMaker Go's) runs it on the field it was chosen for.
fn native_field_step(step: u16) -> bool {
    matches!(
        step,
        steps::COPY_RECORD
            | steps::EXPORT_FIELD_CONTENTS
            | steps::INSERT_CURRENT_DATE
            | steps::INSERT_CURRENT_TIME
            | steps::INSERT_CURRENT_USER_NAME
            | steps::INSERT_FROM_INDEX
            | steps::INSERT_FROM_LAST_VISITED
            | steps::INSERT_PICTURE
            | steps::INSERT_AUDIO_VIDEO
            | steps::INSERT_PDF
            | steps::INSERT_FILE
            | om_data::scripts::relookup::STEP_ID
    )
}

/// Step ids of the commands that run as a single step.
pub(crate) mod steps {
    pub const UNSORT: u16 = 21;
    pub const SHOW_ALL: u16 = 23;
    pub const MODIFY_LAST_FIND: u16 = 24;
    pub const OMIT_RECORD: u16 = 25;
    pub const OMIT_MULTIPLE: u16 = 26;
    pub const SHOW_OMITTED: u16 = 27;
    pub const PERFORM_FIND: u16 = 28;
    pub const EXPORT_RECORDS: u16 = 36;
    pub const IMPORT_RECORDS: u16 = 35;
    pub const SORT_RECORDS: u16 = 39;
    pub const DELETE_ALL: u16 = 10;
    pub const NEW_RECORD: u16 = 7;
    pub const DUPLICATE_RECORD: u16 = 8;
    pub const DELETE_RECORD: u16 = 9;
    pub const CONSTRAIN: u16 = 126;
    pub const EXTEND: u16 = 127;
    pub const NEW_WINDOW: u16 = 122;
    pub const INSERT_PICTURE: u16 = 56;
    pub const INSERT_FROM_INDEX: u16 = 11;
    pub const INSERT_FROM_LAST_VISITED: u16 = 12;
    pub const INSERT_CURRENT_DATE: u16 = 13;
    pub const INSERT_CURRENT_TIME: u16 = 14;
    pub const INSERT_CURRENT_USER_NAME: u16 = 60;
    pub const COPY_RECORD: u16 = 101;
    pub const INSERT_FILE: u16 = 131;
    pub const INSERT_PDF: u16 = 158;
    pub const INSERT_AUDIO_VIDEO: u16 = 159;
    pub const EXPORT_FIELD_CONTENTS: u16 = 132;
    pub const PERFORM_QUICK_FIND: u16 = 150;
}

/// Keyboard shortcuts for implemented commands. `COMMAND` is Cmd on macOS
/// and Ctrl elsewhere.
pub(crate) mod shortcuts {
    use egui::{Key, KeyboardShortcut, Modifiers};

    const CMD: Modifiers = Modifiers::COMMAND;

    pub const QUIT: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::Q);
    pub const SETTINGS: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::Comma);
    pub const OPEN: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::O);
    pub const PRINT: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::P);
    pub const CLOSE: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::W);
    pub const UNDO: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::Z);
    pub const REDO: KeyboardShortcut = KeyboardShortcut::new(CMD.plus(Modifiers::SHIFT), Key::Z);
    pub const MINIMIZE: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::M);
    pub const SELECT_ALL: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::A);
    /// Layout mode's Select Same: Command-Option-A on macOS, Ctrl+Shift+A
    /// on Windows (Claris's keyboard shortcut lists), and here elsewhere.
    pub const SELECT_SAME: KeyboardShortcut = KeyboardShortcut::new(
        if cfg!(target_os = "macos") {
            CMD.plus(Modifiers::ALT)
        } else {
            CMD.plus(Modifiers::SHIFT)
        },
        Key::A,
    );
    pub const ZOOM_IN: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::Plus);
    pub const ZOOM_IN_ALTERNATE: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::Equals);
    pub const ZOOM_OUT: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::Minus);
    pub const REFRESH: KeyboardShortcut = KeyboardShortcut::new(CMD.plus(Modifiers::SHIFT), Key::R);
    pub const STATUS_TOOLBAR: KeyboardShortcut =
        KeyboardShortcut::new(CMD.plus(Modifiers::ALT), Key::S);
    /// FileMaker uses the Control key for these on every platform.
    pub const PREVIOUS: KeyboardShortcut = KeyboardShortcut::new(Modifiers::CTRL, Key::ArrowUp);
    pub const NEXT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::CTRL, Key::ArrowDown);
    pub const NEW_REQUEST: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::N);
    pub const DELETE_REQUEST: KeyboardShortcut = KeyboardShortcut::new(CMD, Key::E);
}

/// The Layout-mode tool palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LayoutTool {
    #[default]
    Selection,
    Text,
    Shape,
    Field,
    Button,
    Panel,
    Portal,
    Chart,
    WebViewer,
    FormatPainter,
    Part,
}

impl LayoutTool {
    pub const ALL: [Self; 11] = [
        Self::Selection,
        Self::Text,
        Self::Shape,
        Self::Field,
        Self::Button,
        Self::Panel,
        Self::Portal,
        Self::Chart,
        Self::WebViewer,
        Self::FormatPainter,
        Self::Part,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Selection => "Selection",
            Self::Text => "Text Tools",
            Self::Shape => "Shape Tools",
            Self::Field => "Field Tools",
            Self::Button => "Button Tools",
            Self::Panel => "Panel Tools",
            Self::Portal => "Portal",
            Self::Chart => "Chart",
            Self::WebViewer => "Web Viewer",
            Self::FormatPainter => "Format Painter",
            Self::Part => "Part Tool",
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            Self::Selection => Icon::Selection,
            Self::Text => Icon::TextTool,
            Self::Shape => Icon::ShapeTool,
            Self::Field => Icon::FieldTool,
            Self::Button => Icon::ButtonTool,
            Self::Panel => Icon::PanelTool,
            Self::Portal => Icon::Portal,
            Self::Chart => Icon::Chart,
            Self::WebViewer => Icon::WebViewer,
            Self::FormatPainter => Icon::FormatPainter,
            Self::Part => Icon::PartTool,
        }
    }

    /// Whether FileMaker shows an options chevron beside the tool.
    pub fn has_options(self) -> bool {
        matches!(
            self,
            Self::Text | Self::Shape | Self::Field | Self::Button | Self::Panel
        )
    }

    /// What Edit > Select All selects with this tool: everything with the
    /// Selection tool, otherwise the objects of the tool's default kind
    /// (Claris: "Click the tool for the type of object to select, then
    /// choose Edit menu > Select All"). Only the Selection and Rectangle
    /// tools were measured. Without sub-tools, Shape Tools stands for the
    /// Rectangle tool. The Chart and Web Viewer tools select their own
    /// external type, not each other's or plug-in objects (inferred from
    /// "the same type"). Panel Tools has no Select All here: whether it
    /// selects the controls or their panels is unmeasured, and Select All
    /// represents a control by its panels.
    fn select_all_filter(self) -> Option<om_data::layout_selection::SelectAll> {
        use om_data::layout_selection::{ExternalType, SelectAll};
        use om_layout::ObjectKind;
        match self {
            Self::Selection => Some(SelectAll::Layout),
            Self::Text => Some(SelectAll::Kind(ObjectKind::Text)),
            Self::Shape => Some(SelectAll::Kind(ObjectKind::Rectangle)),
            Self::Field => Some(SelectAll::Kind(ObjectKind::Field)),
            Self::Button => Some(SelectAll::Kind(ObjectKind::Button)),
            Self::Portal => Some(SelectAll::Kind(ObjectKind::Portal)),
            Self::Chart => Some(SelectAll::External(ExternalType::Chart)),
            Self::WebViewer => Some(SelectAll::External(ExternalType::WebViewer)),
            Self::Panel | Self::FormatPainter | Self::Part => None,
        }
    }
}

/// The fields Layout mode's Field tool can place: those of the layout's own
/// table occurrence's table that `om_data::layout_placement` places (not
/// containers), in id order, each with that table.
fn placeable_fields(
    calcs: &crate::calc::Calculations,
    session: &Session,
) -> Vec<crate::layout_canvas::FieldChoice> {
    let Some(schema) = calcs.schema() else {
        return Vec::new();
    };
    let Some(table) = crate::calc::layout_occurrence(session).and_then(|o| schema.table_of(o))
    else {
        return Vec::new();
    };
    table
        .fields
        .values()
        .filter(|field| field.value_type != om_data::calc::ValueType::Container)
        .map(|field| crate::layout_canvas::FieldChoice {
            table: table.id,
            field: field.id,
            name: field.name.clone(),
            date: field.value_type == om_data::calc::ValueType::Date,
        })
        .collect()
}

/// The find requests being edited in Find mode, by field name as Perform
/// Find takes them: the layout's own fields bare, related ones
/// `Occurrence::Field`. There is always at least one.
#[derive(Clone, Debug)]
pub(crate) struct FindState {
    requests: Vec<FindRequest>,
    current: usize,
    /// The criteria field that last had focus, for Insert > Operators.
    focused_field: Option<String>,
    /// The request was just made: its first field takes the focus.
    focus_first: bool,
    /// The field object to focus next, when the one chosen was not drawn
    /// (on another tab panel, in a closed popover).
    focus_object: Option<u64>,
}

impl Default for FindState {
    fn default() -> Self {
        Self {
            requests: vec![FindRequest::default()],
            current: 0,
            focused_field: None,
            focus_first: true,
            focus_object: None,
        }
    }
}

impl FindState {
    pub fn len(&self) -> usize {
        self.requests.len()
    }

    pub fn current_index(&self) -> usize {
        self.current
    }

    pub fn current(&self) -> &FindRequest {
        &self.requests[self.current]
    }

    pub fn current_mut(&mut self) -> &mut FindRequest {
        &mut self.requests[self.current]
    }

    pub fn set_focused_field(&mut self, field: &str) {
        if self.focused_field.as_deref() != Some(field) {
            self.focused_field = Some(field.to_owned());
        }
    }

    /// Whether the current request's first field should take the focus,
    /// once.
    pub fn take_focus_first(&mut self) -> bool {
        std::mem::take(&mut self.focus_first)
    }

    /// The field object to focus instead of the first one, once.
    pub fn take_focus_object(&mut self) -> Option<u64> {
        self.focus_object.take()
    }

    pub fn focus_object(&mut self, object: u64) {
        self.focus_object = Some(object);
    }

    fn add(&mut self, request: FindRequest) {
        self.requests.push(request);
        self.current = self.requests.len() - 1;
        self.focus_first = true;
    }

    fn delete(&mut self) {
        if self.requests.len() > 1 {
            self.requests.remove(self.current);
            self.current = self.current.min(self.requests.len() - 1);
        }
    }

    fn set_omit(&mut self, omit: bool) {
        self.requests[self.current].omit = omit;
    }

    fn go_to(&mut self, index: usize) {
        self.current = index.min(self.requests.len() - 1);
    }

    fn insert_operator(&mut self, operator: &str) {
        let Some(field) = self.focused_field.clone() else {
            return;
        };
        let request = &mut self.requests[self.current];
        let text = format!("{}{operator}", request.get(&field).unwrap_or_default());
        request.set(&field, text);
    }
}

/// How long Quit waits for the provider to finish closing the files.
const QUIT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Records > Delete Record's confirmation, as FileMaker Pro words it
/// (client-ui.md, "Delete confirmations"); the Delete Record step's with
/// its dialog too.
pub(crate) const DELETE_RECORD_MESSAGE: &str = "Permanently delete this ENTIRE record?";

/// Something the user asked for during a frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    /// List the files of the host at this address and port (Home's host
    /// pages).
    ListFiles((String, u16)),
    ManageLicense,
    /// The app menu's Settings...: the Settings dialog.
    ShowSettings,
    /// Window > Show Window and the Window menu's list: bring window `id`
    /// to the front, shown if it was hidden
    /// (`OpenMakerApp::show_window`).
    SelectWindow(u32),
    /// Open the hosted file the connection form names (a sign-in's or Open
    /// Network File's Open, a launch's file).
    Connect,
    /// Stop the hosted file opening.
    CancelConnect,
    /// File > Open: choose a file on this computer (the file open
    /// closes first).
    ShowOpenFile,
    /// File > Create New...: name a new, blank file, which then opens
    /// (the file open closes first).
    ShowCreateNew,
    /// Open this file on this computer.
    OpenLocal(std::path::PathBuf),
    /// Home on this list (Home's tabs, File > Favorites > Show Favorites,
    /// File > Recent > Show Recent); the file open closes first.
    ShowHome(crate::file_history::Tab),
    /// File > Hosts > Show Hosts: Home's saved hosts.
    ShowHosts,
    /// File > Hosts > Open Network File..., and Home's ways to open a file
    /// a host does not list: the dialog, its path filled in with this.
    OpenNetworkFile(String),
    /// Home's Add Host (`None`) and Edit Host...: the host dialog.
    EditHost(Option<crate::file_history::SavedHost>),
    /// Open a Recent, Favorites or listed file: one on this computer opens,
    /// and a hosted one asks for its sign-in.
    OpenSaved(crate::file_history::SavedFile),
    /// Pin, unpin or forget a Recent or Favorites file.
    EditHistory(crate::file_history::Change),
    /// Close the open file (if any): every window closes, one at a time
    /// ([`Action::CloseWindow`]).
    CloseFile,
    /// Open the window's file again after its connection was lost
    /// (recovery.rs).
    Reconnect,
    /// After a reconnect: let the edits the host's copy no longer matches
    /// be saved, read records that could not be read back again, give the
    /// held edits up for the host's records, or put the reconnected
    /// window's notes away.
    KeepRecoveredEdits,
    CheckRecoveredEdits,
    DiscardRecoveredEdits,
    DismissRecovery,
    /// The window's partly applied save (#1006): read back the files whose
    /// outcome is unknown, send only the work not applied, or discard what
    /// was not applied.
    CheckUnsettledSave,
    ResumeUnsettledSave,
    DiscardUnsettledSave,
    /// The window's new record a reconnect could not make again (#152):
    /// try again, or discard it.
    RecreateRecord,
    DiscardNewRecord,
    /// Close the window the app works on, its record committed first,
    /// after OnWindowClose (and OnLastWindowClose for the file's last
    /// window, which closes the file).
    CloseWindow,
    /// A file close's window action held by a trigger or record commit.
    ContinueCloseWindow(u64),
    /// The file close's Commit Record held by OnRecordCommit.
    ContinueCloseCommit(u64),
    SelectLayout(u32),
    GoToRecord(u64),
    /// Records > Go to Record from an entered field. Carry the field
    /// through the exit triggers and save, restoring it only on success.
    GoToRecordInField(u64, String),
    GoToPage(u64),
    NewRecord,
    DuplicateRecord,
    DeleteRecord,
    /// The dialog of Delete Record with a portal row selected.
    CancelDeletePortalRow,
    ConfirmDeletePortalRow,
    ConfirmDeleteRecord,
    CancelDeleteRecord,
    CommitRecord,
    RevertRecord,
    /// A menu action waiting for the field exit it caused, including any
    /// record edit preparation before the exit triggers can run.
    MenuFieldExit(Box<Action>),
    RunButton {
        object_id: u64,
        record_index: u64,
        /// The portal row the button was clicked in, if any.
        portal: Option<PortalClick>,
    },
    /// A protected field makes its portal row active without opening an editor.
    ActivatePortalRow {
        object_id: u64,
        record_index: u64,
        click: PortalClick,
    },
    RunScript(u64),
    /// File > Export Records, after the current record's commit/veto flow.
    ExportRecords,
    /// File > Save/Send Records As > Excel or PDF, and the toolbars' Save
    /// as buttons: the command (`om_scripts::save_records`) as the menus run
    /// it, after the same commit/veto flow.
    SaveRecordsAs(SaveFormat),
    /// File > Import Records > File, through the shared import worker.
    ImportRecords,
    /// A command that is one script step (found-set commands, Perform
    /// Find): the step id and its flags.
    Step(u16, u32),
    /// A menu step that can only run against the field or record it targeted.
    FieldMenuStep(u16, u32, Box<FieldMenuTarget>),
    #[cfg(target_os = "macos")]
    NativeEditField(egui::Id, EditCommand),
    /// Edit > Undo, Redo, Cut, Copy, Paste, Clear or Select All in the
    /// field the user is typing in.
    EditField(EditCommand),
    EditLayoutDraft(crate::layout_canvas::DraftEdit),
    /// The toolbar's Quick Find: Perform Quick Find with the search box's
    /// text.
    QuickFind(String),
    ScriptWorkspace,
    DismissScriptWorkspace,
    /// The Scripts menu shows the file's scripts: read its catalog once.
    ReadScripts,
    Refresh,
    LoadRecordRange(u64),
    SetView(ViewMode),
    ZoomIn,
    ZoomOut,
    ActualSize,
    SetMode(Mode),
    NewRequest,
    DuplicateRequest,
    DeleteRequest,
    GoToRequest(usize),
    SetOmit(bool),
    InsertOperator(&'static str),
    PerformFind,
    SelectTool(LayoutTool),
    /// Double-click Field Tools to keep it selected after each draft.
    LockFieldTool,
    ToggleInspector,
    ToggleObjects,
    ManageLayouts,
    ManageDatabase,
    /// File > Change Password… (#830).
    ChangePassword,
    DismissDatabase,
    ManageSecurity,
    DismissSecurity,
    ManageValueLists,
    DismissValueLists,
    DismissManageLayouts,
    /// Layouts > New Layout / Report..., Manage Layouts' New: the dialog.
    NewLayout,
    /// Its Finish: add the layout, then open it in Layout mode.
    CreateLayout(om_data::layout_catalog::LayoutRequest),
    /// Layouts > Duplicate Layout, Manage Layouts' Duplicate: copy the
    /// layout, then open the copy in Layout mode.
    DuplicateLayout(u32),
    /// Layouts > Delete Layout..., Manage Layouts' Delete: ask, as
    /// FileMaker Pro asks, then delete the layout.
    DeleteLayout(u32),
    /// Layouts > Layout Setup...: its dialog, over the layout shown.
    LayoutSetup,
    SetUpLayout(om_data::layout_catalog::LayoutSetupChange),
    /// Layouts > Part Setup...: its dialog, and Part Definition's change.
    PartSetup,
    /// Insert > Part... (None), or the Part tool used at the layout point
    /// with this y (in points): Part Definition alone, whose OK adds a part
    /// as Part Setup's Create does (`PartSetup::creating_alone`).
    InsertPart(Option<f64>),
    /// Insert > Field...: an edit box staged and selected on the layout,
    /// its field chosen in the Inspector (`CanvasState::insert_field`).
    InsertField,
    SetPartOptions(om_data::layout_placement::PartOptionsChange),
    ConfirmDeleteLayout,
    CancelDeleteLayout,
    /// Go to the layout the window added and, once it is shown, Layout
    /// mode: one navigation, so a record saved first does not split it.
    OpenNewLayout(u32),
    /// Layouts > Save Layout: place the Field tool's new field.
    SaveLayout,
    /// Layouts > Revert Layout: drop it.
    RevertLayout,
    /// Edit > Select All in Layout mode changes the window's selection.
    SelectAllLayoutObjects,
    /// Select Same: Edit > Select All with Option (macOS) or Shift held,
    /// or its own shortcut, selects the objects of the selected kinds.
    SelectSameLayoutObjects,
    /// An arrow key moves the selection in the current layout draft.
    NudgeLayoutObjects(Delta),
    /// Delete or Edit > Clear in Layout mode: delete the selected object,
    /// as a change Save Layout stores.
    DeleteLayoutObject,
    /// Arrange > Align, Distribute or Resize To in Layout mode: move or
    /// resize the selected objects, as changes Save Layout stores.
    Arrange(om_data::layout_arrange::Arrangement),
    ToggleToolbar,
    ToggleFormattingBar,
    /// The user typed into a field the account's privilege set lets them
    /// enter but not change: FileMaker Pro's alert, the value unchanged.
    RefuseTyping(om_data::EditRefusal),
    /// An edit box clicked with an empty found set, on the named layout.
    ClickEmptyField(u64),
    /// A value-list control's command it cannot do here: its alert.
    RefuseChoice(om_data::choice::ChoiceError),
    /// A pop-up menu's Edit…: read the list and open Edit Value List
    /// (#869).
    EditValueList(u64),
    /// Edit Value List's OK: save the list's values.
    SetValueListValues(om_data::value_lists::ValuesChange),
    /// Explicit confirmation from the stopped close, including its target.
    DiscardHiddenEdit(scripts::HiddenEdit),
    DismissAlert,
    /// Close the host administrator's message shown (`host_message`).
    DismissHostMessage,
    /// The OK of the alert that the host disconnected file `0` (a file id):
    /// its windows close ([`OpenMakerApp::disconnected_by_host`]).
    CloseDisconnectedFile(u64),
    /// Discard input refused by before-mutation preparation, keeping accepted drafts.
    DiscardEntryCandidates,
    Minimize,
    Quit,
}

/// The account dialog of a related file that refused the window's file's
/// account (#214): the window that needed it and the file as the provider
/// names it.
struct RelatedLogin {
    window: u32,
    file: String,
    dialog: crate::open_file::LoginDialog,
}

/// A click on a button or protected field in a portal row (layout-model.md 5.3): the portal,
/// the record whose portal it is, and the row's related record and number
/// as the window showed them. The record identifies the row; its number is
/// only what the user saw then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PortalClick {
    pub layout: u64,
    /// The portal object.
    pub portal: u64,
    /// The portal's table occurrence.
    pub occurrence: u64,
    /// The window's record (the portal's parent).
    pub parent: u64,
    /// The row's related record.
    pub record: u64,
    /// The row, from 1, in the portal's own order.
    pub row: u64,
    /// The row's number was read from the rows the window showed in the
    /// frame that handles the click. A click held for exit triggers or a
    /// save is not: its row is found again by its record first
    /// (portal_clicks.rs).
    pub current: bool,
    /// A row without a record (`record` is `NO_RECORD`): which one.
    pub unsaved: Option<UnsavedRow>,
}

/// A portal row without a record: the creation row, or the row of a record
/// the user began in it (its `RelatedRow::New` id).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UnsavedRow {
    Creation,
    Begun(u64),
}

impl Action {
    fn is_close_window(&self) -> bool {
        matches!(self, Self::CloseWindow | Self::ContinueCloseWindow(_))
    }

    fn close_id(&self) -> Option<u64> {
        match self {
            Self::ContinueCloseWindow(id) | Self::ContinueCloseCommit(id) => Some(*id),
            _ => None,
        }
    }

    /// The action as it goes on after waiting (for field exit triggers or
    /// a save): a portal click must find its row again.
    pub(crate) fn held(self) -> Action {
        let mut action = self;
        if let Action::RunButton {
            portal: Some(click),
            ..
        }
        | Action::ActivatePortalRow { click, .. } = &mut action
        {
            click.current = false;
        }
        action
    }

    /// Whether the window can still do this once the connection to the
    /// host is lost: close (the file closes window by window), quit,
    /// dismiss, bring another window to the front, edit local layout draft
    /// history, and change only how the window looks.
    fn works_offline(&self) -> bool {
        matches!(
            self,
            Action::CloseFile
                | Action::CloseWindow
                | Action::ContinueCloseWindow(_)
                | Action::ShowHosts
                | Action::OpenNetworkFile(_)
                | Action::EditHost(_)
                | Action::ShowHome(_)
                | Action::OpenSaved(_)
                | Action::EditHistory(_)
                | Action::Reconnect
                | Action::SelectWindow(_)
                | Action::SetView(_)
                | Action::CancelConnect
                | Action::Quit
                | Action::Minimize
                | Action::DismissAlert
                | Action::DismissHostMessage
                | Action::CloseDisconnectedFile(_)
                | Action::DiscardEntryCandidates
                | Action::RevertLayout
                | Action::EditLayoutDraft(_)
                | Action::ZoomIn
                | Action::ZoomOut
                | Action::ActualSize
                | Action::ToggleToolbar
                | Action::ToggleFormattingBar
                | Action::ToggleInspector
                | Action::ToggleObjects
                | Action::SelectTool(_)
                | Action::DismissScriptWorkspace
                | Action::DismissDatabase
                | Action::DismissSecurity
                | Action::DismissValueLists
                | Action::DismissManageLayouts
                | Action::CancelDeleteRecord
                | Action::CancelDeletePortalRow
        )
    }

    /// Whether the window can do this while edits a reconnect could not
    /// verify are held (recovery.rs): nothing that saves, moves to another
    /// record, closes or runs a script, only what looks, and the edits'
    /// own choices.
    fn works_while_held(&self) -> bool {
        matches!(
            self,
            Action::ReadScripts
                | Action::SelectWindow(_)
                | Action::SetView(_)
                | Action::Minimize
                | Action::DismissAlert
                | Action::DismissHostMessage
                | Action::CloseDisconnectedFile(_)
                | Action::ZoomIn
                | Action::ZoomOut
                | Action::ActualSize
                | Action::ToggleToolbar
                | Action::ToggleFormattingBar
                | Action::ToggleInspector
                | Action::ToggleObjects
                | Action::SelectTool(_)
                | Action::DismissScriptWorkspace
                | Action::DismissDatabase
                | Action::DismissSecurity
                | Action::DismissValueLists
                | Action::DismissManageLayouts
                | Action::CancelDeleteRecord
                | Action::CancelDeletePortalRow
                | Action::LoadRecordRange(_)
                | Action::RevertRecord
                | Action::KeepRecoveredEdits
                | Action::CheckRecoveredEdits
                | Action::DiscardRecoveredEdits
        )
    }
}

/// How long the host administrator's message stays up, in seconds:
/// FileMaker Pro's closed itself about 30 s after it came
/// (network-protocol.md 6.5, Medium: polled every 20 s).
const HOST_MESSAGE_SECONDS: f64 = 30.0;

/// FileMaker Pro's alert when the host disconnects a file
/// (network-protocol.md 6.5); the administrator's text follows it.
const HOST_DISCONNECTED: &str =
    "File has been forcefully disconnected by the host. All affected windows will be closed.";

/// The alert for a command that would drop a layout's unsaved changes:
/// the user saves or reverts them first (OpenMaker's choice; FileMaker Pro
/// asks whether to save the layout).
const LAYOUT_UNSAVED: &str =
    "This layout's changes are not saved. Choose Layouts > Save Layout or Revert Layout first.";
const LAYOUT_OFFLINE: &str = "This layout has unsaved changes. Reconnect to save them, or choose \
     Layouts > Revert Layout to discard them.";

/// The alert for a launch command while the front file, its connection
/// lost, holds unsaved changes: closing it for the command would lose them
/// (the lost banner offers Reconnect, and Close File to give them up).
const LOST_EDITS: &str = "The connection to this file was lost, and closing it would lose \
     its unsaved changes. Reconnect to save them, or choose File > Close to give them up.";

/// The alert for a launch command while files other than the front one
/// are open: OpenMaker shows Home and opens files in a window no file
/// holds, and closes only the front file to free it. FileMaker has no
/// such alert (its Home is a window of its own), so the wording is
/// OpenMaker's; it names where a hidden file shows, as nothing else does
/// (#679).
const OTHER_FILES_OPEN: &str =
    "Other files are open. Close them first: Window > Show Window lists them, hidden ones too.";

/// What the window shows while no file is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launcher {
    /// Open Network File alone: an app built without Home (embedding
    /// hosts, most tests).
    Network,
    /// Home ([`OpenMakerApp::with_home`]), with its saved hosts.
    Home,
}

impl Launcher {
    fn has_home(self) -> bool {
        self == Launcher::Home
    }
}

/// A command that starts something with no file open: Home's and the File
/// menu's file commands. Each waits for the open file to close first.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Launch {
    /// File > Open; `asking` when Shift or Option was held as it was
    /// chosen, which asks for an account however the file opens: through a
    /// panel or OpenMaker's own chooser, and after the front file closes.
    OpenFile {
        asking: bool,
    },
    CreateNew,
    Home(crate::file_history::Tab),
    Hosts,
    NetworkFile(String),
    Saved(crate::file_history::SavedFile),
}

/// A file being opened: where, for its window, and where Recent records it
/// once it opens (with a hosted file's port, which `Target` lacks).
#[derive(Clone, Debug)]
struct Opening {
    target: Target,
    destination: crate::file_history::SavedFile,
    /// Open Network File's Add to Hosts: saved once the file opens, so a
    /// failed open and a failed save never share the one alert.
    save_host: Option<crate::file_history::SavedHost>,
}

impl Opening {
    fn local(path: std::path::PathBuf) -> Self {
        let file = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            destination: crate::file_history::SavedFile::local(path.clone()),
            target: Target {
                host: String::new(),
                file,
                local: Some(path),
            },
            save_host: None,
        }
    }
}

/// File > Close or Quit closing the front file, one window at a time.
#[derive(Clone, Debug, PartialEq)]
struct Closing {
    id: u64,
    file: u64,
    /// The file's windows when the close began, closed in turn whichever
    /// window comes to the front meanwhile
    /// ([#652](https://github.com/OpenMaker-Dev/openmaker/issues/652)). A
    /// window of the file a close trigger opens is not among them: the
    /// close stops there and leaves it open, edits and all, rather than
    /// close it unasked or loop
    /// ([#653](https://github.com/OpenMaker-Dev/openmaker/issues/653)).
    windows: Vec<u32>,
    /// Quit once the files are closed.
    quit: bool,
    /// The windows close without their close triggers, each still
    /// committing: a close trigger's own Close File or Exit Application
    /// took the close over (`take_over_close`, app/scripts.rs), and its
    /// triggers running again would run it again without end.
    quiet: bool,
}

/// The OpenMaker application.
pub struct OpenMakerApp {
    /// OpenMaker Go's chrome around the window (`app/mobile.rs`), which
    /// replaces the menu bar and status toolbar; `None` on the desktop.
    mobile: Option<Box<mobile::Chrome>>,
    worker: Worker,
    /// Bumped whenever a session is abandoned; replies from older epochs are
    /// dropped.
    epoch: u64,
    /// The hosted file to open, or last opened, and its account.
    form: ConnectForm,
    /// Open the next hosted file with the saved FileMaker license, as its
    /// sign-in last chose.
    use_saved_license: bool,
    /// Open Network File, or a hosted file's sign-in.
    network: Option<connect::NetworkDialog>,
    /// Home's Add Host or Edit Host.
    host_dialog: Option<connect::HostDialog>,
    launcher: Launcher,
    home: crate::home::Home,
    /// Recent and Favorites (file_history.rs), from the settings file once
    /// Home is on.
    file_history: crate::file_history::History,
    /// Why Recent and Favorites could not be read or saved, shown on Home.
    history_error: Option<String>,
    /// Alerts that wait for the one up: each shows once no other is up, and
    /// stays until its own alert is dismissed, so an error that replaces it
    /// meanwhile does not lose it. A host Add to Hosts could not save as
    /// its file opened, when the file's own errors may follow at once; the
    /// layout menus of a file a script opened that could not be read.
    waiting_alerts: std::collections::VecDeque<String>,
    status: ConnectStatus,
    /// The file being opened while `status` is `Connecting`.
    opening: Option<Opening>,
    /// A host page's file list, for the host it was asked of.
    listing: connect::Listing,
    /// The token of the last listing asked for.
    listings: u64,
    /// The front window, or the one being drawn or updated; the file's
    /// other windows wait in `windows` (windows.rs), the most recently in
    /// front last.
    w: windows::Doc,
    /// The logical front while `with_window` temporarily installs another window.
    front_before_swap: Option<u32>,
    windows: Vec<windows::Doc>,
    presentation: Option<windows::Presentation>,
    closed_windows: std::collections::HashSet<u32>,
    window_files: std::collections::HashMap<u32, u64>,
    /// The windows' ids, titles and names (`Get ( WindowName )`), front
    /// first, as this frame began.
    window_list: Vec<(u32, String, String)>,
    /// Window > Show Window's windows (`OpenMakerApp::show_window_list`),
    /// hidden ones too, as this frame began.
    show_window_list: Vec<(u32, String, bool)>,
    manage_layouts: Option<ManageLayouts>,
    new_layout: Option<NewLayout>,
    layout_setup: Option<LayoutSetup>,
    /// Edit Value List, and the window whose menu's Edit… opened it (#869).
    value_list_edit: Option<(u32, crate::document::value_dialogs::EditDialog)>,
    part_setup: Option<PartSetup>,
    error: Option<String>,
    /// The last failure `fail` reported, for OpenMaker Go to tell a refused
    /// account, or a host whose certificate could not be verified, from
    /// other failures.
    failure: Option<DataError>,
    /// The host administrators' messages still to show, the first shown
    /// now ([`Self::host_message`]; #156), and when it was first shown
    /// (`InputState::time`).
    host_messages: std::collections::VecDeque<om_data::HostMessage>,
    /// Files the host disconnected (`0x0870`), by file id, each with the
    /// alert that says so ([`Self::disconnected_by_host`]).
    forced_disconnects: std::collections::VecDeque<(u64, String)>,
    /// The one of them alerted now: the alert's OK closes that file.
    forced_alert: Option<(u64, String)>,
    host_message_since: Option<f64>,
    worker_stopped: bool,
    /// File > Close or Quit under way: each window that closes closes the
    /// next, until a trigger or a save stops it.
    closing: Option<Closing>,
    next_close_id: u64,
    /// Every window closed for Quit: the root viewport may close now.
    quit_ready: bool,
    /// Quit waits from then for the provider to handle the files' Closes,
    /// and the saves queued before them (`Request::KeepFoundSet`), so a
    /// save is never cut off by the app ending.
    quit_waiting: Option<std::time::Instant>,
    title: String,
    styled: bool,
    sample_data: bool,
    database: Option<crate::database::ManageDatabase>,
    security: Option<crate::security::ManageSecurity>,
    security_requests: u64,
    value_lists: Option<crate::value_lists::ManageValueLists>,
    value_list_requests: u64,
    /// Scripts the worker runs, as the window sees them.
    script: scripts::ScriptUi,
    workspace: Option<crate::script_workspace::ScriptWorkspace>,
    /// Workspaces of open files whose windows are all behind the front file.
    parked_workspaces: std::collections::HashMap<u64, crate::script_workspace::ScriptWorkspace>,
    /// The last request made for a Script Workspace: each reply names its
    /// own, so only the workspace that asked takes it.
    workspace_requests: u64,
    /// What the Script Workspace asked for once a save it waited for came
    /// back (Run): the front window's next frame takes it, as it takes the
    /// workspace's own buttons (not while a script runs).
    workspace_followups: Vec<Action>,
    client_license: bool,
    license_dialog: Option<LicenseDialog>,
    /// App-wide sequence shared by all windows and License dialogs.
    license_requests: u64,
    /// The Settings dialog, and the file its OK saves in.
    settings: Option<crate::settings::SettingsDialog>,
    settings_path: Option<std::path::PathBuf>,
    /// The windows' web viewers, the native window eframe made for the
    /// root viewport (the only one whose handle eframe gives out), and those
    /// found for the other windows' viewports.
    web: crate::web_viewer::WebViewers,
    native_parent: Result<crate::web_viewer::NativeParent, crate::web_viewer::Unavailable>,
    /// The macOS menu bar, while the app runs in a window of its own.
    #[cfg(target_os = "macos")]
    system_menu: Option<crate::system_menu::SystemMenuBar>,
    /// The platform's native window, when the app runs in one (not in a
    /// test harness): file panels show beside it (`file_panel`).
    panel_parent: Option<crate::file_panel::Parent>,
    /// The platform's open or save panel of File > Open or Create New, in
    /// place of `open_file` or `create_new`'s own chooser; with whether
    /// Shift or Option (Alt) was held as the command was chosen.
    file_panel: Option<(Launch, bool, crate::file_panel::FilePanel)>,
    /// File > Open's own chooser asks for an account for the file chosen
    /// in it: Shift or Option was held as File > Open was chosen.
    open_file_asking: bool,
    viewport_windows: crate::web_viewer::ViewportWindows,
    /// The layer the window being drawn paints in: its viewport's (the
    /// root's background, or the egui window an embedded viewport is shown
    /// in), or a card's own layer (`window_styles.rs`). Web viewers hide
    /// under what egui paints above it (`web_viewers.rs`).
    window_layer: egui::LayerId,
    /// The close box of the card being drawn, in window points: native web
    /// views are kept out of it (`web_viewers.rs`).
    card_close_box: Option<egui::Rect>,
    /// Open the form's file when the app first draws (`open_on_launch`).
    open_on_launch: bool,
    /// The reconnect of a file whose connection was lost (recovery.rs).
    reconnect: Option<recovery::ReconnectDialog>,
    /// File > Open's chooser, and the account a local file asks for.
    open_file: Option<crate::open_file::OpenFileDialog>,
    create_new: Option<crate::create_new::CreateNewDialog>,
    local_login: Option<crate::open_file::LoginDialog>,
    /// A new password for the account the local file refused with 211
    /// (#157), shown in the sign-in dialog's place.
    change_password: Option<crate::open_file::ChangePasswordDialog>,
    /// File > Change Password…'s dialog for the open local file (#830), with
    /// the window and file it was asked in.
    own_password: Option<(u32, u64, crate::open_file::ChangePasswordDialog)>,
    /// The related files of each open file, by file id, that refused its
    /// account and that no dialog has asked about yet (#214).
    related_sign_ins: std::collections::BTreeMap<u64, Vec<om_data::RelatedSignIn>>,
    /// Those asked about, by file id and name: not again in the session.
    related_asked: std::collections::BTreeSet<(u64, String)>,
    /// The account dialog of a related file, in the window that needed it.
    related_login: Option<RelatedLogin>,
    /// A launch command waiting for the front file to close, with that
    /// file. A veto or refused save leaves the file open and drops the
    /// command; so does a quit.
    launch_after_close: Option<(Launch, u64)>,
    /// The file Create New just made: when it opens, Manage Database opens
    /// on it, as in FileMaker Pro. Kept by path, so an open that was
    /// cancelled leaves no other file's open to take it.
    database_after_open: Option<std::path::PathBuf>,
    /// Why the open local file cannot be written, when it cannot.
    local_read_only: Option<String>,
}

impl OpenMakerApp {
    /// Create the app around a data provider. The provider moves to a
    /// background thread; the UI never calls it directly.
    pub fn new(provider: Box<dyn DataProvider>) -> Self {
        Self::with_license_store(provider, Box::<crate::licensing::OsLicenseStore>::default())
    }

    /// Supply a secure store, for embedding the client or isolated UI tests.
    pub fn with_license_store(
        provider: Box<dyn DataProvider>,
        store: Box<dyn crate::licensing::LicenseStore>,
    ) -> Self {
        Self::with_print_dispatcher(provider, store, crate::printing::default_dispatcher())
    }

    pub(crate) fn with_print_dispatcher(
        provider: Box<dyn DataProvider>,
        store: Box<dyn crate::licensing::LicenseStore>,
        dispatcher: std::sync::Arc<dyn crate::printing::Dispatcher>,
    ) -> Self {
        let sample_data = provider.is_sample();
        let client_license = provider.supports_client_license();
        Self {
            worker: Worker::with_print_dispatcher(provider, store, dispatcher),
            epoch: 0,
            form: ConnectForm::default(),
            use_saved_license: true,
            network: None,
            host_dialog: None,
            launcher: Launcher::Network,
            home: Default::default(),
            file_history: Default::default(),
            history_error: None,
            waiting_alerts: Default::default(),
            status: ConnectStatus::Idle,
            opening: None,
            listing: connect::Listing::None,
            listings: 0,
            w: windows::Doc::new(windows::FIRST),
            front_before_swap: None,
            windows: Vec::new(),
            presentation: None,
            closed_windows: Default::default(),
            window_files: std::collections::HashMap::from([(windows::FIRST, 0)]),
            window_list: Vec::new(),
            show_window_list: Vec::new(),
            manage_layouts: None,
            new_layout: None,
            layout_setup: None,
            value_list_edit: None,
            part_setup: None,
            error: None,
            failure: None,
            host_messages: Default::default(),
            forced_disconnects: Default::default(),
            forced_alert: None,
            host_message_since: None,
            worker_stopped: false,
            closing: None,
            next_close_id: 1,
            quit_ready: false,
            quit_waiting: None,
            title: APP_TITLE.to_owned(),
            styled: false,
            sample_data,
            mobile: None,
            database: None,
            security: None,
            security_requests: 0,
            value_lists: None,
            value_list_requests: 0,
            script: scripts::ScriptUi::default(),
            workspace: None,
            parked_workspaces: Default::default(),
            workspace_requests: 0,
            workspace_followups: Vec::new(),
            client_license,
            license_dialog: None,
            license_requests: 0,
            settings: None,
            settings_path: crate::settings::default_path(),
            web: Default::default(),
            native_parent: Err(crate::web_viewer::Unavailable::Window),
            #[cfg(target_os = "macos")]
            system_menu: None,
            panel_parent: None,
            file_panel: None,
            open_file_asking: false,
            viewport_windows: Default::default(),
            window_layer: egui::LayerId::background(),
            card_close_box: None,
            open_on_launch: false,
            reconnect: None,
            open_file: None,
            create_new: None,
            local_login: None,
            change_password: None,
            own_password: None,
            related_sign_ins: Default::default(),
            related_asked: Default::default(),
            related_login: None,
            launch_after_close: None,
            database_after_open: None,
            local_read_only: None,
        }
    }

    /// Start the desktop launcher on Home. An explicit host prefill opens
    /// Open Network File over it, filled in.
    pub(crate) fn with_desktop_startup(self) -> Self {
        let mut app = self.with_home();
        if !app.sample_data {
            app.form = ConnectForm::from_env();
        }
        if !app.form.host.trim().is_empty() {
            app.network = Some(connect::NetworkDialog::from_form(
                &app.form,
                app.use_saved_license,
            ));
        }
        app
    }

    /// Start at Home and use the selected settings file for Recent and
    /// Favorites. Call after [`Self::with_settings_file`] to isolate history.
    #[must_use]
    pub fn with_home(mut self) -> Self {
        self.launcher = Launcher::Home;
        if let Some(path) = self.history_path() {
            match crate::file_history::History::load(path) {
                Ok(history) => self.file_history = history,
                Err(error) => self.history_error = Some(error.message),
            }
        }
        self
    }

    /// Save Settings in `path` rather than the OS account's settings file
    /// (embedding hosts, isolated tests).
    #[must_use]
    pub fn with_settings_file(mut self, path: std::path::PathBuf) -> Self {
        self.settings_path = Some(path);
        self
    }

    /// Open `connection`'s file when the app first draws, as Open Network
    /// File's Open does (embedding hosts, scripted launches, tests).
    #[must_use]
    pub fn open_on_launch(mut self, connection: om_data::Connection) -> Self {
        self.form = ConnectForm::from(connection);
        self.open_on_launch = true;
        self
    }

    /// Start in the given view.
    #[must_use]
    pub fn with_view(mut self, view: ViewMode) -> Self {
        self.w.view = view;
        self
    }

    /// The current view.
    pub fn view(&self) -> ViewMode {
        self.w.view
    }

    /// The current mode.
    pub fn mode(&self) -> Mode {
        self.w.mode
    }

    /// Whether a file is open.
    pub fn is_open(&self) -> bool {
        self.w.session.is_some()
    }

    /// Why the open file's connection to the host was lost, if it was.
    pub fn connection_lost(&self) -> Option<&str> {
        self.w.connection_lost.as_deref()
    }

    /// The error shown in the alert, if any (a script's error alert
    /// included).
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref().or_else(|| self.script.alert_text())
    }

    /// Whether a script is running (paused included).
    pub fn script_running(&self) -> bool {
        self.script.running
    }

    /// The window's record edit, as the removed "Unsaved record changes"
    /// bar showed it (#871): `Some(false)` while the record has changes
    /// not committed, `Some(true)` while a save of it is in flight, `None`
    /// otherwise, and while the lost-connection banner or the recovery bar
    /// (Keep / Discard My Changes) shows instead. For tests and agents: the
    /// window shows no bar for it, as FileMaker Pro shows none.
    pub fn record_edit_state(&self) -> Option<bool> {
        let recovering = self
            .w
            .recovery
            .as_ref()
            .is_some_and(recovery::Recovery::shows);
        (self.w.session.is_some()
            && self.w.connection_lost.is_none()
            && !recovering
            && (self.record_modified() || self.w.document.pending))
            .then_some(self.w.document.pending)
    }

    /// Why Browse refuses typing in field `name` of the current record
    /// with an alert (`document::browse_refusal`): the record's
    /// `Get ( RecordAccess )` and the set's access to the field. For tests
    /// and agents.
    pub fn typing_refusal(&self, name: &str) -> Option<om_data::EditRefusal> {
        let session = self.w.session.as_ref()?;
        let (fields, _) = session.current_record()?;
        let field = fields.iter().find(|field| field.name == name)?;
        crate::document::browse_refusal(
            session,
            &self.w.document.capabilities,
            field,
            session.current,
        )
    }

    /// The current record's id while it is one New Record made that no
    /// commit has saved yet (`Get ( RecordOpenState )` 1). For tests and
    /// agents.
    pub fn current_new_record(&self) -> Option<i64> {
        let record = self.w.session.as_ref()?.current_record()?.1.id;
        self.uncommitted()
            .is_some_and(|open| open.new)
            .then_some(record)
    }

    /// The window's layout and current record ids, whether the record is
    /// new or saved. For tests and agents.
    pub fn current_record(&self) -> Option<(u32, i64)> {
        let session = self.w.session.as_ref()?;
        Some((session.layout?, session.current_record()?.1.id))
    }

    /// Whether the window has settled: a file is open, its layout and
    /// records have loaded, the data its calculations, portals and their
    /// rows' records read is in (`Calculations::awaiting_data`), no portal
    /// row click waits for its row (`DocumentState::awaiting_portal`), and
    /// no script runs or is about to (OnLayoutEnter or a queued Tab).
    pub fn is_settled(&self) -> bool {
        self.w.session.as_ref().is_some_and(|s| {
            // A layout the account may not see loads nothing: its gray
            // page is complete at once (#696).
            s.layout.is_some_and(|id| !s.shows_layout(id)) && s.pending.is_none()
                || !matches!(s.render, crate::session::RenderState::Loading)
                    && s.page.is_some()
                    && s.pending.is_none()
        }) && !self.script.running
            && self.w.pending_enter.is_none()
            && !self.navigation_key_pending()
            && !self.w.reconnected
            // A window whose connection is gone reads nothing: it waits
            // for no data.
            && (self.w.connection_lost.is_some() || !self.w.calcs.awaiting_data())
            && !self.w.document.awaiting_portal()
            && !self.w.document.preparing_edit()
            && !self.w.layout_workspace.edits_held()
    }

    /// Sends a change of the layout's parts from this window, holding its
    /// canvas until the host answers and the layout is read again
    /// (`LayoutWorkspace::hold_parts`).
    /// A request the worker does not take holds nothing, and the dialog
    /// that sent it stops waiting: no answer will come.
    fn send_parts(&mut self, ctx: &egui::Context, sent: PartsSent) {
        let request = match &sent {
            PartsSent::Parts(change) => Request::SetLayoutParts(change.clone()),
            PartsSent::Options(change) => Request::SetPartOptions(*change),
        };
        if self.enqueue_request(ctx, request) {
            self.w.layout_workspace.hold_parts(sent);
            return;
        }
        let window = self.w.id;
        if let Some(dialog) = self.part_setup.as_mut().filter(|d| d.window == window) {
            match &sent {
                PartsSent::Parts(change) => dialog.parts_answered(change, None),
                PartsSent::Options(change) => dialog.answered(change, None),
            };
        }
    }

    /// After the host answers a change Part Setup or a part boundary sent:
    /// without a connection, this window's Part Setup closes, since no
    /// answer comes; refused because the layout changed meanwhile (306), the
    /// dialog that sent it closes, as its parts and revision are stale (it
    /// opens again on the layout as read now). Every window of the file
    /// reads the layout again when it may have changed.
    fn part_change_answered(
        &mut self,
        ctx: &egui::Context,
        answered: bool,
        result: Result<om_data::layout_objects::FramedObjects, DataError>,
    ) {
        let window = self.w.id;
        let stale = result.as_ref().is_err_and(|err| {
            err.lost || (answered && err.code == Some(om_data::layout_placement::CONFLICT))
        });
        if stale {
            self.part_setup = self.part_setup.take().filter(|d| d.window != window);
        }
        if let Err(err) = &result {
            self.fail(err);
        }
        if layout_needs_refresh(&result) {
            self.reread_file_layouts(ctx);
        }
    }

    /// Whether Layout mode holds changes not saved yet, or sent with Save
    /// Layout and not answered.
    pub fn layout_unsaved(&self) -> bool {
        self.w.layout_unsaved()
    }

    /// The document window's title (`Get ( WindowName )`).
    pub fn window_name(&self) -> String {
        self.window_title()
    }

    /// Whether a script is paused.
    pub fn script_paused(&self) -> bool {
        self.script.paused.is_some()
    }

    /// What started each script the window sent to run, oldest first: a
    /// Scripts menu script (`Script 12`), a button (`Button Perform
    /// Script`), a trigger (`LayoutEnter 7`: its event and script id); for
    /// tests and measures that run a file's scripts and triggers.
    pub fn scripts_started(&self) -> &[String] {
        &self.script.started
    }

    /// What a script shows and waits on (`alert`, `custom dialog`,
    /// `confirmation`, ...), if anything; for tests and measures that run a
    /// file's scripts.
    pub fn script_prompt(&self) -> Option<&'static str> {
        self.script.prompt_kind()
    }

    /// Draw one frame. [`eframe::App::ui`] calls this; it is public so the app
    /// can be hosted elsewhere (tests, other shells).
    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if !self.styled {
            theme::install(&ctx);
            // Layout zoom leaves menus/toolbars at the application's scale.
            ctx.options_mut(|options| options.zoom_with_keyboard = false);
            // Keys go to the keystroke triggers before egui sees them.
            ctx.add_plugin(scripts::KeyGate::default());
            if self.mobile.is_none() {
                ctx.add_plugin(trackpad::TrackpadScroll::default());
            }
            // A dialog reopened by a quick click comes in front of the one
            // it was opened from.
            ctx.add_plugin(crate::widgets::RaiseOpened::default());
            self.styled = true;
        }
        if std::mem::take(&mut self.open_on_launch) {
            // Over Home, the launch's file shows in Open Network File,
            // which waits with Cancel and stays filled in if it fails.
            if self.launcher.has_home() {
                self.network = Some(connect::NetworkDialog::from_form(
                    &self.form,
                    self.use_saved_license,
                ));
            }
            self.apply(&ctx, Action::Connect);
        }
        self.poll_worker(&ctx);
        // A reply may have settled the preparation an answer to a pause
        // waited for.
        self.send_pause_answers(&ctx);
        self.web_viewer_outcomes(&ctx);
        self.tick_timer(&ctx);
        self.abort_keys(&ctx);
        if self.closing.is_none() {
            if let Some((launch, closed)) = self.launch_after_close.take() {
                let open: Vec<u64> = self
                    .docs()
                    .filter(|doc| doc.session.is_some())
                    .map(|doc| doc.file_id)
                    .collect();
                if open.contains(&closed) {
                    // Its close was vetoed, its save refused (which said
                    // why) or it stopped at a window a close trigger
                    // opened: the command is dropped.
                } else if !open.is_empty() {
                    // A close trigger opened another file.
                    self.error = Some(OTHER_FILES_OPEN.into());
                } else {
                    self.launch(&ctx, launch);
                }
            }
        }
        // The root viewport shows the file's first window; each other
        // window has a viewport of its own (windows.rs). Embedded
        // viewports (a backend without native windows) share the root's
        // input, which goes to the front window only.
        let embedded = ctx.embed_viewports();
        self.window_list = self
            .window_ids()
            .into_iter()
            .filter_map(|id| {
                self.with_window(id, |app| {
                    (id, app.window_title(), app.window_name_for_get())
                })
            })
            .collect();
        self.show_window_list = self.show_window_list();
        self.quit_after_closes_done(&ctx);
        // The root window's close box quits: every open file's windows,
        // a hidden file's too, close first, as Quit closes them, and a
        // veto or a refused save keeps the app open.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quit_ready {
            if self.quit_waiting.is_some() {
                // Quit already waits for the files to close.
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            } else if self.docs().any(|doc| doc.session.is_some()) {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.apply(&ctx, Action::Quit);
            }
        }
        let root = self.root_window();
        // A window's cards are drawn on it, in its viewport
        // (window_styles.rs). Web viewers are children of the viewport's
        // native window: eframe gives out the root's, and the others' are
        // found as they are shown (`ViewportWindows`). An embedded
        // viewport is an egui window in the root viewport, drawn in the
        // root's coordinates: its web viewers are children of the root's
        // native window, where that egui window shows them.
        let parent = self.native_parent;
        self.viewport_windows
            .begin(parent, !embedded && self.web.hosts_pages());
        self.draw_viewport(ui, root, embedded, parent);
        self.note_idle_activity(ui.ctx());
        self.with_window(root, |app| app.sync_title(&ctx));
        for id in self.window_ids() {
            if id == root || self.is_card(id) {
                continue;
            }
            let (title, dialog) = self
                .with_window(id, |app| (app.window_title(), app.w.style.is_dialog()))
                .unwrap_or_default();
            let mut builder = egui::ViewportBuilder::default()
                .with_title(title.clone())
                .with_inner_size([960.0, 680.0]);
            builder.icon = crate::app_icon();
            if dialog {
                // A dialog stays in front of the other windows, and cannot
                // be minimized.
                builder = builder
                    .with_window_level(egui::WindowLevel::AlwaysOnTop)
                    .with_minimize_button(false);
            }
            let mut close = false;
            self.viewport_windows.before_show();
            ctx.show_viewport_immediate(windows::viewport(id), builder, |ui, class| {
                let embedded = class == egui::ViewportClass::EmbeddedWindow;
                close = ui.input(|i| i.viewport().close_requested());
                let parent = if embedded {
                    parent
                } else {
                    self.viewport_windows.parent(id, &title)
                };
                self.draw_viewport(ui, id, embedded, parent);
                self.note_idle_activity(ui.ctx());
            });
            if close {
                // The window's own close box closes it as the user's
                // action: OnWindowClose, then its record's commit (with
                // OnRecordCommit); the window stays until both let it go
                // (a veto or a refused save keeps it open). A window an
                // open dialog blocks stays; one with a card closes the card
                // first (`apply`).
                ctx.send_viewport_cmd_to(windows::viewport(id), egui::ViewportCommand::CancelClose);
                if let Some(dialog) = self.blocking_dialog(id) {
                    ctx.send_viewport_cmd_to(self.viewport_of(dialog), ViewportCommand::Focus);
                    continue;
                }
                self.with_window(id, |app| {
                    if !app.script.busy() {
                        app.apply(&ctx, Action::CloseWindow);
                    }
                });
            }
        }
        // All windows have taken their input and requested any edit locks.
        // Continue or a permitted Cancel may already have ended the pause.
        if let Some((owner, id)) = self.script.pause_request.take() {
            self.answer_pause_window(&ctx, owner, Some(id));
        }
        self.present_window(&ctx);
        // After every window has noted its input: a key pressed in another
        // window this frame is activity, not a script's start.
        self.tick_idle(&ctx);
        self.retain_web_viewers();
        let open = self.window_ids();
        self.viewport_windows.retain(|id| open.contains(&id));
        self.web_viewer_outcomes(&ctx);
    }

    /// The window's menu bar at the top of `ui`. The Window menu lists no
    /// cards (Claris: "FileMaker Pro does not include cards in the Window
    /// menu").
    /// Edit > `command` in the field the user is typing in. Cut, Copy and
    /// Paste go to its editor through the platform's clipboard, as its keys
    /// do; the others change its text or selection here.
    fn edit_field(&mut self, ctx: &egui::Context, command: EditCommand) {
        use crate::document::FieldEdit;
        let edit = match command {
            EditCommand::Cut => return ctx.send_viewport_cmd(ViewportCommand::RequestCut),
            EditCommand::Copy => return ctx.send_viewport_cmd(ViewportCommand::RequestCopy),
            EditCommand::Paste => return ctx.send_viewport_cmd(ViewportCommand::RequestPaste),
            EditCommand::Undo => FieldEdit::Undo,
            EditCommand::Redo => FieldEdit::Redo,
            EditCommand::Clear => FieldEdit::Clear,
            EditCommand::SelectAll => FieldEdit::SelectAll,
        };
        let Some((layout, record)) = self.current_layout_record() else {
            return;
        };
        if let Some(refusal) = self.w.document.edit_field(ctx, layout, record, edit) {
            self.apply(ctx, Action::RefuseTyping(refusal));
        }
    }

    /// The window's layout and current record.
    fn current_layout_record(&self) -> Option<(u64, i64)> {
        let session = self.w.session.as_ref()?;
        Some((u64::from(session.layout?), session.current_record()?.1.id))
    }

    /// A text field of the current record is entered for typing in Browse,
    /// where Insert's Current Date, Current Time, Current User Name, From
    /// Index and From Last Visited Record put their text.
    /// Records > Relookup Field Contents can run
    /// (`om_data::scripts::relookup::available`): asked when the menu is
    /// drawn and again when its step is dispatched, since typing in the
    /// same frame, or an edit preparation the step waited for, can change
    /// the record in between. Not under a paused script either: the step
    /// would run in a frame above it, and its error, a Cancel's 1
    /// included, would fail the script's open transaction. Nor while a
    /// hosted edit is being prepared.
    pub(super) fn relookup_available(&self) -> bool {
        !self.script.running
            && self.script.prompt.is_none()
            && !self.recovery_holds()
            && !self.w.document.preparing_edit()
            && !self.w.document.failed_edit()
            && om_data::scripts::relookup::available(
                self.w.mode.runtime(),
                self.text_field_entered() && self.w.document.active_related.is_none(),
                self.record_modified(),
            )
    }

    fn text_field_entered(&self) -> bool {
        self.w.mode == Mode::Browse
            && self.w.connection_lost.is_none()
            && !self.w.document.pending
            && self.w.document.active.is_some()
            && self
                .w
                .session
                .as_ref()
                .is_none_or(|session| self.w.document.selected_container(session).is_none())
    }

    // Management commands need the host. Undo, Redo and Revert work on the local draft.
    fn can_manage_design(&self) -> bool {
        self.w.connection_lost.is_none() && self.design_allowed()
    }

    fn layout_history_has_focus(&self, ctx: &egui::Context) -> bool {
        self.w.mode == Mode::Layout
            && self.design_allowed()
            && self.full_menus()
            && !self.script.busy()
            && !self.recovery_holds()
            && !self.dialog_over_document()
            && !ctx.text_edit_focused()
    }

    fn layout_history_commands(&self, ctx: &egui::Context) -> (bool, bool) {
        if !self.layout_history_has_focus(ctx) {
            return (false, false);
        }
        self.w.session.as_ref().map_or((false, false), |session| {
            self.w.layout_workspace.draft_edits(session)
        })
    }

    fn field_menu_target(&self, ctx: &egui::Context) -> FieldMenuTarget {
        FieldMenuTarget {
            owner: self.held_keys_owner(),
            object: self.w.document.active_object,
            related: self.w.document.active_related,
            focused: ctx.memory(|memory| memory.focused()),
            container: self
                .w
                .session
                .as_ref()
                .and_then(|session| self.w.document.selected_container(session))
                .cloned(),
        }
    }

    fn held_keys_owner(&self) -> HeldKeysOwner {
        HeldKeysOwner {
            file: self.w.file_id,
            mode: self.w.mode,
            record: self
                .w
                .session
                .as_ref()
                .and_then(|session| Some((session.layout?, session.current_record()?.1.id))),
            field: self.w.document.active.clone(),
        }
    }

    /// Returns whether this frame's pointer is on the window's own menu
    /// bar or its open menus (`menubar::show`); never with the system menu
    /// bar.
    pub(super) fn menu_bar(&mut self, ui: &mut Ui, input: bool, actions: &mut Vec<Action>) -> bool {
        let ctx = ui.ctx().clone();
        // On macOS the system menu bar shows the front window's menus
        // (`system_menu.rs`): the window draws none.
        #[cfg(target_os = "macos")]
        if let Some(mut bar) = self.system_menu.take() {
            // Only the window AppKit has in front shows its menus there, and
            // a choice made in them reaches only that window, also once
            // another is in front. A modal dialog in the window's viewport
            // (as of the last frame) leaves its rows disabled, as it does the
            // window's own bar.
            let owner = (self.epoch, self.w.id);
            let key = input && ui.ctx().input(|i| i.viewport().focused == Some(true));
            let open = self.window_ids();
            let epoch = self.epoch;
            bar.retain_choices(|(made, id)| made == epoch && open.contains(&id));
            if !key {
                bar.behind(owner);
            }
            if key || bar.has_choice_for(owner) {
                let blocked = self.menus_blocked(ui);
                let target = self.field_menu_target(&ctx);
                // Native edits target the editor the menu was shown for.
                // They cannot follow a queued Tab to another field.
                let editor = if key
                    && !egui::Popup::is_any_open(&ctx)
                    && !self.keys_waiting()
                    && !self.w.document.tab_in_progress()
                    && !self
                        .w
                        .document
                        .restoring_related_focus(self.current_layout_record())
                {
                    self.current_layout_record()
                        .and_then(|(layout, record)| self.w.document.entered_editor(layout, record))
                        .filter(|id| target.focused == Some(*id))
                } else {
                    None
                };
                let mut chosen = Vec::new();
                let shown_target = self.with_menu_context(&ctx, input, true, editor, |context| {
                    bar.record(owner, key, blocked, &target, |menu| {
                        menubar::menus(context, &mut chosen, menu);
                    })
                });
                Self::native_menu_actions(chosen, shown_target, &target, editor, actions);
            }
            if bar.has_choices() {
                // Choices answered one a frame: the rest on the next.
                ui.ctx().request_repaint();
            }
            self.system_menu = Some(bar);
            return false;
        }
        self.with_menu_context(&ctx, input, false, None, |context| {
            menubar::show(ui, context, actions)
        })
    }

    /// A dialog is over the window: menus shown outside egui (the macOS
    /// system menu bar, OpenMaker Go's) run none of their rows. The
    /// window's own dialogs count from the frame they are asked for, before
    /// egui first draws them.
    fn menus_blocked(&self, ui: &Ui) -> bool {
        !ui.is_enabled()
            || ui.ctx().memory(|m| m.top_modal_layer().is_some())
            || self.w.delete_record.is_some()
            || self.w.delete_layout.is_some()
            || self.w.delete_portal_row.is_some()
            || self.w.document.other_dialog_open()
    }

    /// The actions of rows chosen in menus shown outside egui. A field
    /// command runs only on the field the menu was shown for (`shown`),
    /// which must still be the one entered (`target`): an editing command
    /// in that field's `editor`, a field step with its target.
    fn native_menu_actions(
        chosen: Vec<Action>,
        shown: Option<FieldMenuTarget>,
        target: &FieldMenuTarget,
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] editor: Option<egui::Id>,
        actions: &mut Vec<Action>,
    ) {
        for action in chosen {
            match action {
                // Editing commands in a field go to its editor (the macOS
                // menu bar's Edit menu); Go's menus have none.
                #[cfg(target_os = "macos")]
                Action::EditField(command) => {
                    if let Some(editor) = editor.filter(|_| shown.as_ref() == Some(target)) {
                        actions.push(Action::NativeEditField(editor, command));
                    }
                }
                #[cfg(not(target_os = "macos"))]
                Action::EditField(_) => {}
                Action::Step(step, flags) if native_field_step(step) => {
                    if shown.as_ref() == Some(target) {
                        actions.push(Action::FieldMenuStep(step, flags, Box::new(target.clone())));
                    }
                }
                action => actions.push(action),
            }
        }
    }

    /// Whether the system menu bar shows the menus (macOS), so the windows
    /// draw no menu bar of their own.
    pub(super) fn system_menu_bar(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.system_menu.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// What the window's menus read, for `f`.
    fn with_menu_context<R>(
        &self,
        ctx: &egui::Context,
        input: bool,
        native: bool,
        native_editor: Option<egui::Id>,
        f: impl FnOnce(&MenuContext<'_>) -> R,
    ) -> R {
        let window_title = self.window_title();
        let selection = self.w.session.as_ref().and_then(|session| {
            if input
                && !self.script.busy()
                && self.script.prompt.is_none()
                && self.w.mode == Mode::Browse
                && self.w.connection_lost.is_none()
                && !self.w.document.pending
            {
                self.w
                    .document
                    .selected_container(session)
                    .map(|selection| (selection, session))
            } else {
                None
            }
        });
        let windows: Vec<_> = self
            .window_list
            .iter()
            .filter(|(id, _, _)| !self.is_card(*id))
            .cloned()
            .collect();
        f(&MenuContext {
            go: self.mobile.is_some(),
            mode: self.w.mode,
            view: self.w.view,
            zoom: self.w.document.zoom.percent(),
            zooms: self.zooms(),
            session: self.w.session.as_ref(),
            file_history: &self.file_history,
            current_file: self
                .w
                .session
                .as_ref()
                .and_then(|session| session.destination.as_ref()),
            launch_available: self.can_launch(),
            home: self.launcher.has_home(),
            find: &self.w.find,
            toolbar: self.w.show_toolbar,
            toolbar_toggle_available: self.toolbar_toggle_available(),
            formatting: self.w.formatting_allowed.then_some(self.w.show_formatting),
            inspector: self.w.inspector,
            objects: self.w.objects,
            window_title: &window_title,
            windows: &windows,
            show_windows: &self.show_window_list,
            window: self.w.id,
            scripts: &self.w.scripts,
            scripts_read: self.w.scripts_read == windows::ScriptsRead::Read,
            scripts_unread: self.w.scripts_read == windows::ScriptsRead::Unread,
            set_access: self
                .w
                .calcs
                .schema()
                .and_then(|schema| schema.authenticated_account.set_access.as_ref()),
            records: self.browse_commands(),
            partial: self.w.found_set.is_some_and(|set| set.partial),
            // Held edits wait for Keep or Discard My Changes, which
            // refuses every other command until then.
            revert_record: input
                && !self.script.busy()
                && self.script.prompt.is_none()
                && !self.recovery_holds()
                && om_data::scripts::revert_record::available(
                    self.w.mode.runtime(),
                    if self.w.mode == Mode::Find {
                        self.w
                            .find
                            .current()
                            .criteria
                            .iter()
                            .any(|(_, text)| !text.is_empty())
                    } else {
                        self.record_modified()
                    },
                    self.w.document.pending,
                ),
            design: self.can_manage_design(),
            export_records: input
                && !self.script.busy()
                && self.script.prompt.is_none()
                && self.can_export_records()
                && self.exports(),
            print: self.prints(),
            menus: self.menu_commands(),
            save_records: &self.save_records_enabled(input),
            import_records: input
                && !self.script.busy()
                && self.script.prompt.is_none()
                && self.can_import_records(),
            container: selection.is_some(),
            // A related container's row was checked as it was selected.
            container_insert: selection.is_some_and(|(selection, session)| {
                selection.allows_entry(session)
                    && (self.w.record_capabilities.update || selection.row.is_some())
            }),
            container_interactive: selection
                .is_some_and(|(selection, session)| selection.is_interactive(session)),
            text_field: input
                && !self.script.busy()
                && self.script.prompt.is_none()
                && self.text_field_entered()
                && (!native || native_editor.is_some()),
            relookup: input && self.relookup_available() && (!native || native_editor.is_some()),
            own_field: self.w.document.active_related.is_none(),
            field_undo: self
                .current_layout_record()
                .filter(|_| self.text_field_entered())
                .map_or((false, false), |(layout, record)| {
                    self.w.document.field_undo(ctx, layout, record)
                }),
            record_copy: input
                && !self.script.busy()
                && self.script.prompt.is_none()
                && self.w.mode == Mode::Browse
                && self.w.connection_lost.is_none()
                && self.w.document.active.is_none()
                && (!native || !ctx.egui_wants_keyboard_input())
                && selection.is_none()
                && self.current_layout_record().is_some(),
            client_license: self.client_license,
            layout_edit: self.w.mode == Mode::Layout
                && self.w.connection_lost.is_none()
                && self.w.layout_workspace.has_changes()
                && !self.w.layout_workspace.edits_held(),
            layout_revert: self.w.session.as_ref().is_some_and(|session| {
                let workspace = &self.w.layout_workspace;
                if workspace.edits_held() {
                    return false;
                }
                if self.w.mode == Mode::Layout {
                    workspace.has_changes() || workspace.draft_edits(session).1
                } else {
                    self.w.connection_lost.is_some() && workspace.has_changes()
                }
            }),
            layout_history: if input {
                self.layout_history_commands(ctx)
            } else {
                (false, false)
            },
            layout_select_all: input && self.can_select_all_layout_objects(ctx),
            // FileMaker's menu choice for Select Same: Option on macOS,
            // Shift on Windows.
            layout_select_same_held: input
                && ctx.input(|input| {
                    if cfg!(target_os = "macos") {
                        input.modifiers.alt
                    } else {
                        input.modifiers.shift
                    }
                }),
            layout_select_same: input && self.can_select_same_layout_objects(ctx),
            layout_delete: self.w.mode == Mode::Layout
                && self.design_allowed()
                && self.w.session.as_ref().is_some_and(|session| {
                    !self.w.layout_workspace.edits_held()
                        && self.w.layout_workspace.selection_count(session) > 0
                }),
            insert_part: self.can_insert_part(),
            insert_field: self.can_insert_field(),
            layout_arrange: match self.w.session.as_ref() {
                Some(session)
                    if self.w.mode == Mode::Layout
                        && self.design_allowed()
                        && !self.w.layout_workspace.edits_held() =>
                {
                    self.w.layout_workspace.arrangeable_count(session)
                }
                _ => 0,
            },
        })
    }

    /// Draw the window the app works on in `ui`. `input`: the window takes
    /// the keyboard; `front`: it shows the app's dialogs; `parent`: the
    /// native window of its viewport, when known (web viewers); `sharing`:
    /// for a window that shares its viewport or waits behind another
    /// (window_styles.rs), whether its menu bar shows, the menu bar's
    /// actions, and whether it is covered.
    /// Adjust Window [Resize to Fit] that ran before this window's content
    /// area (or a bar the step showed) was measured, now that it is
    /// (#1115): the size the step would have given it (`Placement::fit`),
    /// with the layout, zoom and bars as the step saw them, in this
    /// window's viewport. A bar the step showed that still was not drawn
    /// waits while the script runs (its window update can be held back, by
    /// Freeze Window); after that the window fits with the bars as drawn.
    fn fit_window(&mut self, ctx: &egui::Context) {
        let Some(fit) = self.w.fit else {
            return;
        };
        if self.w.style.card().is_some() {
            self.w.fit = None;
            return;
        }
        let Some(mut placement) = self.w.placement.clone() else {
            return;
        };
        let size = placement
            .fit(fit.toolbar, fit.menubar, fit.zoom, fit.layout)
            .or_else(|| {
                (!self.script.busy())
                    .then(|| {
                        placement.fit(placement.toolbar, placement.menubar, fit.zoom, fit.layout)
                    })
                    .flatten()
            });
        let Some((width, height)) = size else {
            return;
        };
        self.w.fit = None;
        let (chrome_w, chrome_h) = placement.chrome();
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            (width - chrome_w).max(1.0) as f32,
            (height - chrome_h).max(1.0) as f32,
        )));
        placement.move_resize(None, None, Some(width), Some(height));
        self.w.placement = Some(placement);
    }

    fn draw_window_with(
        &mut self,
        ui: &mut Ui,
        input: bool,
        front: bool,
        parent: Result<crate::web_viewer::NativeParent, crate::web_viewer::Unavailable>,
        sharing: window_styles::Sharing,
    ) {
        let window_styles::Sharing {
            menu,
            covered,
            mut actions,
        } = sharing;
        if self.w.hidden {
            self.w.keys = Default::default();
            self.w.document.drop_portal_click();
            self.w.document.drop_option_change();
            ui.painter()
                .rect_filled(ui.max_rect(), egui::CornerRadius::ZERO, theme::PASTEBOARD);
            self.w.document.web_viewers.clear();
            self.reconcile_web_viewers(ui.ctx(), parent);
            return;
        }
        self.web_viewer_note(parent);

        let ctx = ui.ctx().clone();
        let drawn = self.w.id;
        // A window whose save may be partly applied edits nothing (#1006),
        // from the frame it learns so, not once the provider's capabilities
        // say so: no typing is taken that settling the save would drop.
        self.w.document.capabilities = if self.w.unsettled.is_some() || self.w.unrecreated.is_some()
        {
            om_data::RecordCapabilities::default()
        } else {
            self.w.record_capabilities.clone()
        };
        // A portal row's focus a step left on another record or layout
        // has nothing to land on any more.
        let here =
            self.w.session.as_ref().and_then(|session| {
                Some((u64::from(session.layout?), session.current_record()?.1.id))
            });
        if self
            .w
            .document
            .portal_focus
            .zip(here)
            .is_some_and(|(focus, here)| (focus.layout, focus.parent) != here)
        {
            self.w.document.portal_focus = None;
        }
        // A portal row selected on another record or layout is not
        // selected any more, also when the window comes back to it.
        if self.selected_portal_row().is_none() {
            self.w.document.selected_row = None;
        }
        // A background selection or a move away ends a protected click.
        // Its row must not come back when that selection is cleared.
        if self.w.portal.is_some_and(|(layout, parent, row)| {
            row.protected_click()
                && (self.w.document.selected_row.is_some()
                    || here.is_some_and(|at| at != (u64::from(layout), parent)))
        }) {
            self.w.portal = None;
        }
        // Related records the record deletes with its next commit leave
        // their portals now; what it keeps uncommitted of the others shows.
        let open = self.uncommitted().cloned().unwrap_or_default();
        self.w.document.show_clicked_row(self.w.portal, &open);
        self.w.document.deleted_related = open
            .related
            .iter()
            .filter(|d| d.deleted)
            .filter_map(|d| Some((d.table, d.record?)))
            .collect();
        let mut related_drafts: crate::document::RelatedDrafts = open
            .related
            .iter()
            .filter(|d| !d.deleted)
            .filter_map(|d| Some((d.table, d.record?, d.cells.clone())))
            .collect();
        // What scripts left in the current record's later repetitions shows
        // in their boxes before the commit, as the user's own typing there
        // does: the window's uncommitted cells, under that typing.
        let scripted = self.scripted_repetitions(&open);
        if let Some((table, record, cells)) = scripted.clone() {
            match related_drafts
                .iter_mut()
                .find(|(t, r, _)| *t == table && *r == record)
            {
                Some((_, _, typed)) => {
                    for (cell, value) in cells {
                        typed.entry(cell).or_insert(value);
                    }
                }
                None => related_drafts.push((table, record, cells)),
            }
        }
        self.w.document.related_drafts = related_drafts;
        self.w.document.line_display.clear();
        let baselines = &mut self.w.document.scripted;
        baselines.clear();
        baselines.extend(scripted);
        for draft in open.related.iter().filter(|d| d.can_preview_line()) {
            let record = if let Some(record) = draft.record {
                if !draft.assigned_inputs.is_empty() {
                    baselines.push((draft.table, record, draft.assigned_inputs.clone()));
                }
                record
            } else if let Some(id) = draft.begun {
                crate::calc::begun_record(id)
            } else {
                continue;
            };
            for (&field, text) in &draft.line_display {
                self.w
                    .document
                    .line_display
                    .insert((draft.occurrence, record, field), text.clone());
            }
        }
        let mut begun: std::collections::BTreeMap<u64, Vec<_>> = Default::default();
        // A begun row shows what was typed over what its rules entered,
        // once an ordinary commit's OnObjectSave previewed them (#1047).
        for d in open.related.iter().filter(|d| d.record.is_none()) {
            if let Some(id) = d.begun {
                begun
                    .entry(d.occurrence)
                    .or_default()
                    .push((id, d.table, d.previewed_cells()));
            }
        }
        self.w.document.begun_rows = begun;
        // A script that selected a whole row, left the portal or left the
        // record's own field: the old editor must not take its row or its
        // field back in this frame.
        self.w.document.leave_exited_editor(&ctx);
        self.take_keystrokes(&ctx);
        let scroll_context = self.scroll_context();
        let zoom = self.w.document.zoom.percent();
        self.w.document.scroll.context(scroll_context, zoom);
        self.w
            .document
            .keep_container(self.w.session.as_ref(), self.w.mode == Mode::Browse);
        self.w.document.begin_frame();
        if covered {
            // A card over it or a dialog in front: its web viewers' native
            // views, which take input of their own, hide.
            self.w.document.overlays.push(egui::Rect::EVERYTHING);
        }
        // A portal click or option set change that waited goes on only
        // when no script runs and the record's page is in
        // (portal_clicks.rs, document.rs).
        self.w.document.clicks_held = self.script.busy()
            || self.script.prompt.is_some()
            || self.w.session.as_ref().is_some_and(|s| s.pending.is_some());
        // Tab moves the document's focus only while its keyboard is its own:
        // no dialog, alert, card, script or prompt over it.
        self.w.document.keys_held =
            !input || covered || self.script.busy() || self.dialog_over_document();

        if input && !self.script.busy() && self.script.prompt.is_none() {
            self.shortcuts(ui, &mut actions);
        }

        // With the system menu bar the window's menus are there, and take
        // none of the window's height, shown or hidden: known, and nothing.
        let system = self.system_menu_bar();
        self.w.menu_drawn = self.mobile.is_none() && ((menu && self.w.menubar) || system);
        let mut on_menus = false;
        if self.mobile.is_some() && menu {
            // A choice in Go's menus or chrome leaves the field entered, as
            // a click in the window's own menus does.
            let mut chosen = Vec::new();
            self.mobile_menus(ui, input, &mut chosen);
            self.w.document.menu_leaves_field(ui, &mut chosen);
            actions.extend(chosen);
        }
        if self.w.menu_drawn && !system {
            let top = ui.available_rect_before_wrap().top();
            let mut chosen = Vec::new();
            on_menus = self.menu_bar(ui, input, &mut chosen);
            self.w.document.menu_leaves_field(ui, &mut chosen);
            actions.extend(chosen);
            self.w.menu_height = ui.available_rect_before_wrap().top() - top;
        } else if system && menu {
            self.w.menu_height = 0.0;
            // A choice in the system menu leaves the field entered, as a
            // click in the window's own menus does.
            let mut chosen = Vec::new();
            self.menu_bar(ui, input, &mut chosen);
            self.w.document.menu_leaves_field(ui, &mut chosen);
            actions.extend(chosen);
        }
        #[cfg(target_os = "macos")]
        actions.retain(|action| {
            if let Action::NativeEditField(editor, command) = *action {
                if !self.w.document.keys_held
                    && !self.recovery_holds()
                    && !egui::Popup::is_any_open(&ctx)
                    && !ctx.input(|input| {
                        input.events.iter().any(|event| {
                            matches!(event, egui::Event::PointerButton { pressed: true, .. })
                        })
                    })
                {
                    crate::system_menu::edit_field(&ctx, editor, command);
                }
                false
            } else {
                true
            }
        });
        let pause_holds_field = front && self.pause_bar(ui);

        if self.sample_data {
            egui::Panel::top("sample_data_notice")
                .exact_size(22.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Sample data - no server connection").color(theme::CAPTION),
                    );
                });
        }
        if let Some(reason) = self.local_read_only.as_ref().filter(|_| {
            self.w
                .session
                .as_ref()
                .is_some_and(|s| s.target.local.is_some())
        }) {
            egui::Panel::top("read_only_notice")
                .exact_size(22.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "This file is read-only: {reason}. Changes cannot be saved."
                        ))
                        .color(theme::CAPTION),
                    );
                });
        }
        if self.w.session.is_some() && self.w.connection_lost.is_some() {
            self.lost_banner(ui, &mut actions);
        } else if self.w.session.is_some() && self.w.unsettled.is_some() {
            self.unsettled_bar(ui, &mut actions);
        } else if self.w.session.is_some() && self.w.unrecreated.is_some() {
            self.unrecreated_bar(ui, &mut actions);
        } else if self.w.session.is_some()
            && self
                .w
                .recovery
                .as_ref()
                .is_some_and(recovery::Recovery::shows)
        {
            self.recovery_bar(ui, &mut actions);
        }
        if self.w.document.failed_edit() {
            egui::Panel::top("refused_entry_notice").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Field entry was refused. Discard that input before trying again.");
                    if ui.button("Discard Input").clicked() {
                        actions.push(Action::DiscardEntryCandidates);
                    }
                });
            });
        }
        // A record being edited takes no bar: FileMaker Pro shows none, and
        // the layout keeps its place (#871). Clicking outside the fields,
        // Command-Enter, another record, mode or layout, and closing commit
        // it; Records > Revert Record... reverts it.
        // The Share menu's Save as and Print are File menu commands, which
        // Editing only and Minimum menus leave out.
        let save_records = if self.full_menus() {
            self.save_records_enabled(input)
        } else {
            Vec::new()
        };
        let (mut content_rect, mut bars) = (None, None);
        match &self.w.session {
            Some(session) => {
                let bars_top = ui.available_rect_before_wrap().top();
                if self.w.show_toolbar && self.mobile.is_none() {
                    toolbar::show(
                        ui,
                        &ToolbarContext {
                            height: if cfg!(target_os = "macos")
                                && self.w.mode == Mode::Browse
                                && self.w.style == crate::scripting::WindowStyle::Document
                            {
                                theme::MACOS_BROWSE_TOOLBAR_HEIGHT
                            } else {
                                theme::TOOLBAR_HEIGHT
                            },
                            mode: self.w.mode,
                            session,
                            document: &self.w.document,
                            find: &self.w.find,
                            tool: self.w.tool,
                            inspector: self.w.inspector,
                            objects: self.w.objects,
                            records: self.browse_commands(),
                            save_records: &save_records,
                            print: self.prints() && self.full_menus(),
                            usable: self.bars_usable(),
                            design: self.can_manage_design(),
                            commands: self.full_menus(),
                            found_set: self.w.found_set,
                        },
                        &mut self.w.toolbar,
                        &mut actions,
                    );
                    layout_bar::show(
                        ui,
                        &LayoutBarContext {
                            mode: self.w.mode,
                            view: self.w.view,
                            session,
                            schema: self.w.calcs.schema().map(|schema| schema.as_ref()),
                            find: &self.w.find,
                            formatting: self.w.formatting_allowed.then_some(self.w.show_formatting),
                            design: self.can_manage_design(),
                            layouts: self.bars_usable(),
                            modes: self.full_menus(),
                        },
                        &mut actions,
                    );
                }
                if self.w.show_toolbar {
                    bars = Some(ui.available_rect_before_wrap().top() - bars_top);
                }
                // Off masks the user's choice until the script allows the bar again.
                if self.w.formatting_allowed && self.w.show_formatting {
                    layout_bar::formatting_bar(ui);
                }
                let frame = egui::Frame::new().fill(theme::CONTENT_BG);
                let globals = self.w.globals.clone();
                let mut info = crate::calc::session_info(
                    session,
                    self.w.calcs.schema().map(|s| s.as_ref()),
                    &self.w.calcs.account,
                    self.window_mode(),
                );
                info.front_panels =
                    crate::calc::front_panels(&self.w.document.panels, session.layout);
                info.host_application_version = self.w.calcs.host_version.clone();
                info.privileges = self.w.calcs.privileges.clone();
                info.privilege_set_name = info
                    .privileges
                    .as_ref()
                    .map(|p| p.account_set_name.clone())
                    .unwrap_or_default();
                info.window = Some({
                    let mut window = self.window_placement(&ctx).window_info(
                        self.w.show_toolbar,
                        self.w.menubar,
                        self.w.document.zoom.percent(),
                        &self.w.uuid,
                    );
                    window.toolbar_locked = self.w.toolbar_locked;
                    window.formatting_allowed = self.w.formatting_allowed;
                    window.touch_keyboard = self.w.touch_keyboard;
                    window.style = self.w.style.number();
                    window
                });
                // The window's name, and the file's windows front first
                // (`WindowNames`).
                info.window_name = self.window_name_for_get();
                // The window's view, as a script in this window reads it.
                info.layout_view_state = Some(match self.w.view {
                    ViewMode::Form => 0,
                    ViewMode::List => 1,
                    ViewMode::Table => 2,
                });
                // The focus, the record's open state and changed fields, the
                // find requests and the sort.
                self.window_get_state(
                    session,
                    self.w.calcs.schema().map(|s| s.as_ref()),
                    &mut info,
                );
                if self.window_list.len() > 1 {
                    info.windows = self
                        .window_list
                        .iter()
                        .map(|(_, _, name)| (info.file_name.clone(), name.clone()))
                        .collect();
                }
                let evaluator = crate::calc::Evaluator::new(
                    &self.w.calcs,
                    session,
                    &self.w.document,
                    info,
                    &globals,
                );
                // A loaded schema without an evaluator: the layout has no
                // table occurrence to evaluate in.
                self.w.document.calculations_unavailable = evaluator.is_none()
                    && (self.w.calcs.unavailable() || self.w.calcs.schema().is_some());
                let placeable = if self.w.mode == Mode::Layout {
                    placeable_fields(&self.w.calcs, session)
                } else {
                    Vec::new()
                };
                // A click on the menu bar or its menus leaves the field
                // entered, with its selection, as FileMaker Pro leaves it:
                // the Insert commands act on it. egui gives a text editor's
                // focus up on a click anywhere else, as the editor draws.
                // A click on the pause bar whose answer waits for the
                // field's edit to be prepared leaves it entered too
                // (`pause_bar`).
                let surrender = ctx.options(|o| o.input_options.surrender_focus_on);
                if on_menus || pause_holds_field {
                    ctx.options_mut(|o| {
                        o.input_options.surrender_focus_on = egui::SurrenderFocusOn::Never;
                    });
                }
                let shown =
                    egui::CentralPanel::default()
                        .frame(frame)
                        .show(ui, |ui| match self.w.mode {
                            Mode::Browse => content::browse(
                                ui,
                                session,
                                self.w.view,
                                &mut self.w.document,
                                evaluator.as_ref(),
                                &mut actions,
                            ),
                            Mode::Find => content::find(
                                ui,
                                session,
                                self.w.view,
                                &mut self.w.find,
                                &mut self.w.document,
                                (
                                    self.w.calcs.schema().map(|schema| schema.as_ref()),
                                    evaluator.as_ref(),
                                ),
                                &mut actions,
                            ),
                            Mode::Layout => content::layout(
                                ui,
                                session,
                                self.w.tool,
                                content::LayoutPanels {
                                    inspector: self.w.inspector,
                                    objects: self.w.objects,
                                    closing: self.script.closing_peer == Some(self.w.file_id)
                                        || self.script.closing_windows.contains(&self.w.id),
                                },
                                (
                                    &placeable,
                                    self.w.calcs.schema().map(|schema| schema.as_ref()),
                                ),
                                &mut self.w.layout_workspace,
                                &mut self.w.document,
                            ),
                            Mode::Preview => crate::preview::show(
                                ui,
                                session,
                                evaluator.as_ref(),
                                &self.w.document.panels,
                                self.w.document.zoom,
                                &mut self.w.document.scroll,
                                &mut actions,
                            ),
                        });
                if self.w.mode == Mode::Layout
                    && self.w.layout_workspace.take_field_finished()
                    && !self.w.layout_workspace.field_tool_locked
                {
                    // Completing a single-use placement keeps its new draft
                    // selected for binding; an explicit tool click clears it.
                    self.w.tool = LayoutTool::Selection;
                }
                ctx.options_mut(|o| o.input_options.surrender_focus_on = surrender);
                content_rect = Some(shown.response.rect);
            }
            None if !self.launcher.has_home() => {
                // Without Home, Open Network File is the launcher, drawn in
                // the window, until another dialog takes its place.
                let other = self.open_file.is_some()
                    || self.create_new.is_some()
                    || self.file_panel.is_some()
                    || self.local_login.is_some()
                    || self.change_password.is_some();
                // Not while a local file opens: its sign-in may follow. A
                // hosted file opening (a launch's) shows here, with Cancel.
                let hosted_opening = self
                    .opening
                    .as_ref()
                    .is_some_and(|opening| opening.target.local.is_none());
                if self.network.is_none()
                    && !other
                    && (self.status == ConnectStatus::Idle || hosted_opening)
                {
                    self.network = Some(
                        connect::NetworkDialog::from_form(&self.form, self.use_saved_license)
                            .closable(false),
                    );
                }
                let mut network = self
                    .network
                    .take_if(|dialog| !dialog.is_closable() && !other);
                let mut action = None;
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(theme::PASTEBOARD))
                    .show(ui, |ui| {
                        if let Some(dialog) = &mut network {
                            action = dialog.show_inline(ui, self.network_view());
                        }
                    });
                if network.is_some() {
                    self.network = network;
                }
                if let Some(action) = action {
                    self.network_action(&ctx, action);
                }
            }
            None => {
                let view = crate::home::HomeView {
                    history: &self.file_history,
                    listing: &self.listing,
                    busy: self.status == ConnectStatus::Connecting,
                    in_front: !self.dialog_over_document(),
                    history_error: self.history_error.as_deref(),
                };
                self.home.show(ui, view, &mut actions);
            }
        }
        // A listing goes on only while its host's page shows.
        let shown_host = (self.w.session.is_none() && self.launcher.has_home())
            .then(|| self.home.shown_host().cloned())
            .flatten();
        if front {
            self.forget_other_hosts(shown_host.as_ref());
        }
        #[cfg(target_os = "macos")]
        crate::system_menu::clear_field_edit(&ctx);
        if content_rect.is_some() {
            self.w.content_rect = content_rect;
        }
        if let Some(bars) = bars {
            self.w.bars = bars;
        }
        // Where this window is on the desktop, as its viewport reports it.
        if self.w.session.is_some() {
            self.w.placement = Some(self.window_placement(&ctx));
        }
        if self.w.fit.is_some() && content_rect.is_some() {
            self.fit_window(&ctx);
        }

        if front {
            self.dialogs(&ctx, &mut actions);
        }
        if self.w.delete_portal_row.is_some() {
            // FileMaker Pro's text is not known (as for Delete Portal Row's
            // dialog, script-runtime.md).
            egui::Modal::new(Id::unique(("delete_portal_row", self.w.id))).show(&ctx, |ui| {
                ui.heading("Delete this related record?");
                ui.label("The record is deleted from its table when this record is saved.");
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        actions.push(Action::CancelDeletePortalRow);
                    }
                    if ui.button("Delete").clicked() {
                        actions.push(Action::ConfirmDeletePortalRow);
                    }
                });
            });
        }
        if self.w.delete_layout.is_some() {
            // FileMaker Pro's alert, word for word.
            match crate::script_workspace::alert(
                &ctx,
                "Permanently delete this layout?",
                &["Cancel", "Delete"],
            ) {
                Some(0) => actions.push(Action::CancelDeleteLayout),
                Some(_) => actions.push(Action::ConfirmDeleteLayout),
                None => {}
            }
        }
        if self.w.delete_record.is_some() {
            // FileMaker Pro's alert, local or hosted (client-ui.md,
            // "Delete confirmations"): its message and no more.
            egui::Modal::new(Id::unique(("delete_record", self.w.id))).show(&ctx, |ui| {
                ui.heading(DELETE_RECORD_MESSAGE);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        actions.push(Action::CancelDeleteRecord);
                    }
                    if ui.button("Delete").clicked() {
                        actions.push(Action::ConfirmDeleteRecord);
                    }
                });
            });
        }
        // Everything over the document is drawn: the window's web views
        // follow what Browse painted, hidden where something covers them.
        self.reconcile_web_viewers(&ctx, parent);

        self.w.document.sync_clicked_row(&mut self.w.portal);

        // Field focus and edits, for object triggers.
        let existing = self.w.session.is_some().then(|| {
            self.scroll_context().mode == om_data::runtime::Mode::Browse
                && !self
                    .w
                    .uncommitted
                    .as_ref()
                    .is_some_and(|(_, _, open)| open.new)
        });
        if let Some(existing) = existing {
            self.prepare_record_edits(&ctx, existing);
        }
        let (mut left, mut entered, mut modified) = self.w.document.end_frame();
        // The field the focus left takes its exit default before anything
        // holds or runs that exit. A value the default put in is an edit
        // like typing: prepared and held for here, then retained, before
        // the field's triggers or a Commit read it (#1475).
        let background_click = self.w.document.take_background_click();
        // The default changed what the field was left with: an edit for
        // the exit's validate and save triggers even when it put back the
        // stored value, as a clear and Tab in one frame has. It stays with
        // the exit while a preparation holds it.
        let mut defaulted = false;
        if let Some((field, _)) = &left {
            if self.apply_auto_entry_on_field_exit(&ctx, field) {
                defaulted = true;
                // A click on the background commits what the record now
                // has, as for a change made before the click.
                if background_click && !actions.contains(&Action::CommitRecord) {
                    actions.push(Action::CommitRecord);
                }
                if let Some(existing) = existing {
                    self.prepare_record_edits(&ctx, existing);
                }
            }
        }
        let visit = self
            .w
            .session
            .as_ref()
            .filter(|_| self.w.mode == Mode::Browse)
            .and_then(|session| Some((session.layout?, session.current_record()?.1.id)));
        self.w.document.track_visit(visit);
        self.sync_portal_selection(left.is_some());
        self.w.document.hold_candidate_actions(
            &mut left,
            &mut entered,
            &mut modified,
            &mut defaulted,
            &mut actions,
        );
        // Related records the user edited belong to the record before any
        // action or trigger of this frame looks at it.
        self.sync_related_edits();
        // A first edit and focus change can share a frame. Retain before
        // validation, save, exit or enter triggers can send the draft.
        self.retain_drafts(&ctx);
        if left.is_some() || entered.is_some() {
            let was_modified = left.as_ref().is_some_and(|(f, _)| {
                defaulted
                    || modified.iter().any(|(m, _)| m == f)
                    || match self.w.document.left_related {
                        // Edited, and not saved since (#1040).
                        Some(related) => {
                            self.w.document.related_field_edited(&related)
                                && !self.related_saved(&related)
                        }
                        None => self.w.document.edited(f),
                    }
            });
            // The click that left the field: a menu command's, a button's,
            // else the layout background's, which commits the record
            // (#1066).
            let menu_exit = actions
                .iter()
                .find(|a| matches!(a, Action::MenuFieldExit(_)));
            let button = menu_exit
                .and_then(|action| match action {
                    Action::MenuFieldExit(action) => Some(action.as_ref().clone()),
                    _ => None,
                })
                .or_else(|| {
                    actions
                        .iter()
                        .find(|action| {
                            matches!(
                                action,
                                Action::RunButton { .. } | Action::ActivatePortalRow { .. }
                            )
                        })
                        .cloned()
                })
                .or_else(|| {
                    actions
                        .iter()
                        .find(|action| matches!(action, Action::CommitRecord))
                        .cloned()
                });
            let held = menu_exit.or(button.as_ref()).map(std::mem::discriminant);
            if self.focus_changed(&ctx, left, entered, was_modified, button) {
                // This click began the exit chain; its held continuation
                // runs only after all exit triggers approve. Later input
                // while a script is already running remains discarded.
                actions.retain(|action| Some(std::mem::discriminant(action)) != held);
            }
        }
        for (field, object) in modified {
            self.field_modified(&ctx, &field, object);
        }
        // A portal click waiting for its row goes once the user does
        // anything else in the window (portal_clicks.rs).
        if actions
            .iter()
            .any(|action| !matches!(action, Action::LoadRecordRange(_) | Action::ReadScripts))
        {
            self.w.document.drop_portal_click();
        }
        self.w.document.open_ready_popup(&ctx);

        let action_for_dispatch = |action| match action {
            Action::MenuFieldExit(action) => *action,
            action => action,
        };
        let busy = self.script.busy() || self.script.prompt.is_some();
        let card = self.w.style.card().is_some();
        // What this frame painted asked for the context it painted (#987).
        let painted = (self.w.id, self.w.calcs.reads_for(self.w.read_context()));
        for action in actions.into_iter().map(action_for_dispatch) {
            // A running script owns the window. A card has no toolbars.
            if busy
                && !matches!(
                    action,
                    Action::DismissAlert
                        | Action::DismissHostMessage
                        | Action::CloseDisconnectedFile(_)
                        | Action::Quit
                        | Action::Minimize
                )
            {
                continue;
            }
            if card && matches!(action, Action::ToggleToolbar | Action::ToggleFormattingBar) {
                continue;
            }
            self.apply(&ctx, action);
        }
        // Edits begun this frame answer to the record as the window showed
        // it; those given up release it (recovery.rs).
        self.retain_drafts(&ctx);
        // The reads of a layout, view or found set the window has left stop
        // (#987). Needs the frame painted before an action left its context
        // go with that context's token, now cancelled: they are answered
        // superseded and the next frame asks for what the window shows.
        let current = self.w.calcs.reads_for(self.w.read_context());
        let reads = if painted.0 == self.w.id {
            painted.1
        } else {
            current
        };
        // A field's list is built on the worker with the same reads
        // (#745), stopped with them. Nothing goes to a host whose
        // connection is gone (`request`): a list is asked for again once it
        // is back, not waited for meanwhile.
        let builds = self.w.calcs.take_list_builds();
        if self.w.connection_lost.is_some() {
            self.w.calcs.unsent_builds(&builds);
        }
        for build in builds {
            let cancel = reads.clone();
            let build = Box::new(build);
            self.request(&ctx, Request::BuildValueList { build, cancel });
        }
        // The script and the window share a worker: between its steps the
        // worker leaves a read that would scan a whole table for later
        // (#1245). A paused script, or one waiting at a dialog, serves it
        // in full, as the worker does once the script ends.
        if !self.script.busy() || self.script.prompt.is_some() {
            self.w.calcs.ask_deferred();
        }
        let needs = self.w.calcs.take_wanted();
        if !needs.is_empty() {
            if self.w.connection_lost.is_some() {
                // Nothing goes to a host whose connection is gone
                // (`request`): what was found missing is asked for once
                // it is back, not counted as on its way.
                self.w.calcs.unsent(needs);
            } else {
                self.request(
                    &ctx,
                    Request::CalcData {
                        needs,
                        cancel: reads,
                    },
                );
            }
        }
        // A frame that sent nothing and waits for nothing drew only fresh
        // results: needs that failed or wait for an unreachable host are
        // not sent, and keep no result from before the last change. Needs
        // left for when a script yields keep theirs until then.
        self.w.calcs.settle_last_results();
        // What waits for a related file's unreachable host is asked again
        // then (#740): draw again at that time.
        if let Some(at) = self.w.calcs.retry_at() {
            ctx.request_repaint_after(at.saturating_duration_since(std::time::Instant::now()));
        }
        // A list a control opened asks the host now, never from paint.
        let (epoch, wants) = self.w.calcs.take_list_wants();
        for (list, table, field) in wants {
            let request = Request::HostFieldValues {
                list,
                table,
                field,
                epoch,
            };
            self.request(&ctx, request);
        }
        self.w.calcs.end_list_frame();
        // An action may have brought another window to the front: that
        // one settles its keys when it is drawn.
        if self.w.id == drawn {
            self.settle_keystrokes(&ctx, input);
        }
    }

    /// The app's dialogs, over the front window.
    fn dialogs(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let ctx = ctx.clone();
        if let (Some(dialog), Some(session)) = (&mut self.manage_layouts, &self.w.session) {
            // Associated Table: each layout's table occurrence, by name.
            let tables: std::collections::BTreeMap<u32, String> =
                self.w
                    .calcs
                    .schema()
                    .map(|schema| {
                        schema
                            .layouts()
                            .iter()
                            .filter_map(|layout| {
                                // Another file's occurrence keeps its name when
                                // that file is not open.
                                let id = layout.occurrence?;
                                let name = schema.occurrence(id).map(|o| o.name.clone()).or_else(
                                    || schema.external_occurrence(id).map(|o| o.name.clone()),
                                )?;
                                Some((layout.id, name))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            if let Some(result) = dialog.show(&ctx, session, &tables) {
                actions.push(Action::DismissManageLayouts);
                match result {
                    ManageLayoutsResult::Open(id) => actions.push(Action::SelectLayout(id)),
                    ManageLayoutsResult::New => actions.push(Action::NewLayout),
                    ManageLayoutsResult::Duplicate(id) => actions.push(Action::DuplicateLayout(id)),
                    ManageLayoutsResult::Delete(id) => actions.push(Action::DeleteLayout(id)),
                    ManageLayoutsResult::Cancel => {}
                }
            }
        }
        // Layout Setup's dialog is its window's and its layout's: it goes
        // when another window comes to the front, the window leaves Layout
        // mode or shows another layout.
        if self.layout_setup.as_ref().is_some_and(|dialog| {
            dialog.window != self.w.id
                || self.w.mode != Mode::Layout
                || self.w.session.as_ref().and_then(|s| s.layout) != Some(dialog.layout)
        }) {
            self.layout_setup = None;
        }
        // A parts change held until the layout is read again.
        self.w
            .layout_workspace
            .release_parts(self.w.session.as_ref());
        // Part Setup closes as Layout Setup does.
        if self.part_setup.as_ref().is_some_and(|dialog| {
            dialog.window != self.w.id
                || self.w.mode != Mode::Layout
                || self.w.session.as_ref().and_then(|s| s.layout) != Some(dialog.layout)
        }) {
            self.part_setup = None;
        }
        // A part added or deleted goes to the host once the dialog is drawn.
        let mut parts_change = None;
        if let Some(dialog) = &mut self.part_setup {
            match dialog.show(&ctx) {
                PartSetupAnswer::Open => {}
                PartSetupAnswer::Done => self.part_setup = None,
                // A window whose connection is gone sends nothing, so the
                // dialog would wait for an answer that never comes.
                PartSetupAnswer::Change(_) | PartSetupAnswer::Parts(_)
                    if self.w.connection_lost.is_some() =>
                {
                    self.part_setup = None;
                }
                PartSetupAnswer::Change(change) => actions.push(Action::SetPartOptions(change)),
                PartSetupAnswer::Parts(change) => parts_change = Some(change),
            }
        }
        if let Some(change) = parts_change {
            self.send_parts(&ctx, PartsSent::Parts(change));
        }
        if let Some(dialog) = &mut self.layout_setup {
            match dialog.show(&ctx) {
                LayoutSetupAnswer::Open => {}
                LayoutSetupAnswer::Cancel => self.layout_setup = None,
                LayoutSetupAnswer::Ok(change) => {
                    self.layout_setup = None;
                    actions.push(Action::SetUpLayout(change));
                }
            }
        }
        // Edit Value List is its window's: it closes when another window
        // comes to the front or the file closes.
        if self
            .value_list_edit
            .as_ref()
            .is_some_and(|(window, _)| *window != self.w.id || self.w.session.is_none())
        {
            self.value_list_edit = None;
        }
        if let Some((_, dialog)) = &mut self.value_list_edit {
            use crate::document::value_dialogs::{self, EditAnswer};
            match value_dialogs::edit(&ctx, dialog) {
                None => {}
                Some(EditAnswer::Cancel) => self.value_list_edit = None,
                // A window whose connection is gone sends nothing.
                Some(EditAnswer::Ok(_)) if self.w.connection_lost.is_some() => {
                    self.value_list_edit = None;
                }
                Some(EditAnswer::Ok(values)) => {
                    dialog.pending = true;
                    actions.push(Action::SetValueListValues(
                        om_data::value_lists::ValuesChange {
                            list: dialog.list,
                            expected: dialog.revision,
                            values,
                        },
                    ));
                }
            }
        }
        // A window of another file came to the front: the dialog was its
        // file's.
        if self
            .new_layout
            .as_ref()
            .is_some_and(|dialog| dialog.file != self.w.file_id || self.w.session.is_none())
        {
            self.new_layout = None;
        }
        if let Some(dialog) = &mut self.new_layout {
            let occurrences: Vec<(u64, String)> = self
                .w
                .calcs
                .schema()
                .map(|schema| {
                    schema
                        .occurrences_in_order()
                        .into_iter()
                        .map(|o| (o.id, o.name.clone()))
                        .collect()
                })
                .unwrap_or_default();
            match dialog.show(&ctx, &occurrences) {
                NewLayoutAnswer::Open => {}
                NewLayoutAnswer::Cancel => self.new_layout = None,
                NewLayoutAnswer::Finish(request) => {
                    self.new_layout = None;
                    actions.push(Action::CreateLayout(request));
                }
            }
        }
        if self.w.mode == Mode::Layout {
            self.w
                .layout_workspace
                .show_button_setup(&ctx, self.w.calcs.schema().cloned());
            let own = self
                .w
                .session
                .as_ref()
                .and_then(crate::calc::layout_occurrence);
            self.w
                .layout_workspace
                .show_portal_setup(&ctx, self.w.calcs.schema().cloned(), own);
            self.w.layout_workspace.show_web_viewer_setup(
                &ctx,
                self.w.calcs.schema().cloned(),
                own,
            );
            // Changes another client's deletion made impossible to save
            // stay as unsaved changes (closing and quitting wait for Save
            // or Revert Layout); the window says why they cannot be saved.
            // After an alert already shown, on a later frame.
            if self.error.is_none() && self.w.layout_workspace.take_orphaned_drafts() {
                self.error = Some(
                    "Another user deleted objects of this layout that you had changed. Your \
                     changes to them cannot be saved; choose Revert Layout to discard them."
                        .into(),
                );
            }
            // The Part tool, single use as the Field tool is: Part
            // Definition opens, and the tool goes back to Selection.
            if let Some(at) = self.w.layout_workspace.take_part_tool() {
                self.w.tool = LayoutTool::Selection;
                actions.push(Action::InsertPart(Some(at)));
            }
            // A part boundary dragged with the Selection tool goes to the
            // host at once, as Part Setup's changes do.
            if let Some(resize) = self.w.layout_workspace.take_part_resize() {
                let layout = self.w.session.as_ref().and_then(|s| s.layout);
                if let (Some(layout), Some(expected), None, false) = (
                    layout,
                    resize.revision,
                    &self.w.connection_lost,
                    self.w.layout_workspace.edits_held(),
                ) {
                    let change = om_data::layout_placement::PartsChange {
                        layout,
                        expected,
                        added_top: None,
                        change: om_data::layout_placement::PartChange::Resize {
                            part: resize.part,
                            part_type: resize.part_type,
                            size: resize.size,
                        },
                    };
                    self.send_parts(&ctx, PartsSent::Parts(change));
                }
            }
        }
        actions.append(&mut self.workspace_followups);
        // Only the windows of the workspace's file show it.
        let file = self.w.file_id;
        if let Some(workspace) = self.workspace.as_mut().filter(|w| w.owns(file)) {
            workspace.set_names(self.w.calcs.schema().cloned());
            let workspace_actions = workspace.show(&ctx);
            self.workspace_actions(&ctx, workspace_actions, actions);
        }
        if let Some(database) = &mut self.database {
            database.set_names(self.w.calcs.schema().cloned());
            if let Some(action) = database.show(&ctx) {
                match action {
                    crate::database::DatabaseAction::Cancel => {
                        self.request(&ctx, Request::CancelSchema);
                        actions.push(Action::DismissDatabase);
                    }
                    crate::database::DatabaseAction::Save => {
                        self.request(&ctx, Request::CommitSchema)
                    }
                    crate::database::DatabaseAction::Apply(change) => {
                        self.request(&ctx, Request::ChangeSchema(change))
                    }
                }
            }
        }
        if let Some(security) = self.security.as_mut().filter(|s| s.owns(self.w.file_id)) {
            match security.show(&ctx) {
                Some(crate::security::SecurityAction::Close) => {
                    actions.push(Action::DismissSecurity)
                }
                Some(crate::security::SecurityAction::Reload) => {
                    self.request_security_catalog(&ctx)
                }
                None => {}
            }
        }
        if let Some(dialog) = self.value_lists.as_mut().filter(|d| d.owns(self.w.file_id)) {
            if dialog.show(&ctx) {
                actions.push(Action::DismissValueLists);
            }
        }
        if let Some(dialog) = &mut self.license_dialog {
            if let Some(action) = dialog.show(&ctx) {
                let operation = match action {
                    LicenseAction::Save => Some(LicenseOperation::Save(LicenseKey::new(
                        dialog.input.trim().to_owned(),
                    ))),
                    LicenseAction::Remove => Some(LicenseOperation::Remove),
                    LicenseAction::Check => Some(LicenseOperation::Status),
                    LicenseAction::Close => {
                        self.license_dialog = None;
                        None
                    }
                };
                if let Some(operation) = operation {
                    self.license_request(&ctx, operation);
                }
            }
        }
        if let Some(dialog) = &mut self.settings {
            use crate::settings::SettingsAction;
            match dialog.show(&ctx) {
                Some(SettingsAction::Save(setting)) => {
                    match crate::settings::set_user_name(self.settings_path.as_deref(), setting) {
                        Ok(()) => self.settings = None,
                        Err(err) => dialog.error = Some(err.to_string()),
                    }
                }
                Some(SettingsAction::Cancel) => self.settings = None,
                None => {}
            }
        }
        self.reconnect_dialog(&ctx);
        self.local_dialogs(&ctx);
        self.change_password_dialog(&ctx);
        self.own_password_dialog(&ctx);
        self.related_sign_in(&ctx);
        // The next file the host disconnected is alerted about once no other
        // alert or script dialog is up; a file closed meanwhile is passed.
        while self.forced_alert.is_none() && self.error.is_none() && self.script.prompt.is_none() {
            let Some((file, text)) = self.forced_disconnects.pop_front() else {
                break;
            };
            if self.docs().any(|doc| doc.file_id == file) {
                self.forced_alert = Some((file, text));
            }
        }
        if self.forced_alert.is_none() && self.error.is_none() && self.script.prompt.is_none() {
            self.error = self.waiting_alerts.front().cloned();
        }
        self.alert(&ctx, actions);
        self.host_message(&ctx, actions);
        self.prompt(&ctx);
    }

    /// Show the platform's file panel for File > Open or Create New
    /// (`launch`), beside the window. `false` where there is none to show:
    /// the caller shows its own chooser.
    fn show_file_panel(
        &mut self,
        ctx: &egui::Context,
        launch: Launch,
        request: &crate::file_panel::Request,
    ) -> bool {
        let Some(parent) = self.panel_parent else {
            return false;
        };
        // Shift or Option held as Open is chosen asks for an account too:
        // the window sees these keys on every platform, where the panel's
        // own may not be seen (a Wayland session). They were read as the
        // command was chosen, before any close of the front file.
        let asking = matches!(launch, Launch::OpenFile { asking: true })
            || crate::file_panel::asks_for_account(ctx);
        let wake = ctx.clone();
        let shown =
            crate::file_panel::FilePanel::show(request, parent, move || wake.request_repaint());
        match shown {
            Some(panel) => {
                self.file_panel = Some((launch, asking, panel));
                true
            }
            None => false,
        }
    }

    /// The answer of File > Open's or Create New's panel: the file chosen
    /// opens, or is made, as from OpenMaker's own chooser; where no panel
    /// could be shown, that chooser asks. A panel is modeless: when a file
    /// opened, or began to, while it was up, its answer is dropped.
    fn file_panel_answered(&mut self, ctx: &egui::Context) {
        use crate::file_panel::Answer;
        let Some(answer) = self
            .file_panel
            .as_ref()
            .and_then(|(_, _, panel)| panel.answer())
        else {
            return;
        };
        let Some((launch, held, _)) = self.file_panel.take() else {
            return;
        };
        if self.status != ConnectStatus::Idle || self.w.session.is_some() {
            return;
        }
        match (launch, answer) {
            (Launch::OpenFile { .. }, Answer::Chosen { path, asking }) => {
                self.open_chosen(ctx, path, held || asking);
            }
            (Launch::OpenFile { .. }, Answer::Unavailable) => {
                self.open_file = Some(crate::open_file::OpenFileDialog::new());
                self.open_file_asking = held;
            }
            (Launch::CreateNew, Answer::Chosen { path, .. }) => self.create_file(ctx, &path),
            (Launch::CreateNew, Answer::Unavailable) => {
                self.create_new = Some(crate::create_new::CreateNewDialog::saving());
            }
            _ => {}
        }
    }

    /// Open the local file chosen at `path` when no file is open or
    /// opening. Shift (or Option/Alt) held, here or in the panel that chose
    /// it (`asking`), asks for an account even when File Options sign in
    /// without asking, as FileMaker Pro does (local-files.md 3.1).
    fn open_chosen(&mut self, ctx: &egui::Context, path: std::path::PathBuf, asking: bool) {
        self.open_file = None;
        if self.status == ConnectStatus::Idle && self.w.session.is_none() {
            let ask = asking || crate::file_panel::asks_for_account(ctx);
            self.open_local_with(
                ctx,
                om_data::LocalFile {
                    path,
                    credentials: None,
                },
                ask,
            );
        }
    }

    /// The create_file operation at `path`, then the new file opens as its
    /// Admin with no password, as FileMaker Pro opens it. A refusal shows
    /// in Create New's own dialog when it is up, otherwise in an alert.
    fn create_file(&mut self, ctx: &egui::Context, path: &std::path::Path) {
        match om_data::new_file::create(path) {
            Ok(created) => {
                self.create_new = None;
                self.database_after_open = Some(created.path.clone());
                let file = om_data::LocalFile {
                    path: created.path,
                    credentials: Some((
                        created.account.to_owned(),
                        zeroize::Zeroizing::new(String::new()),
                    )),
                };
                self.open_local(ctx, file);
            }
            Err(e) => match &mut self.create_new {
                Some(dialog) => dialog.error = Some(e.to_string()),
                None => self.error = Some(e.to_string()),
            },
        }
    }

    /// File > Open's chooser and a local file's account dialog.
    fn local_dialogs(&mut self, ctx: &egui::Context) {
        use crate::open_file::{ChooserAction, LoginAction};
        self.file_panel_answered(ctx);
        let mut chosen = None;
        if let Some(dialog) = &mut self.open_file {
            match dialog.show(ctx) {
                Some(ChooserAction::Open(path)) => chosen = Some(path),
                Some(ChooserAction::Cancel) => {
                    self.open_file = None;
                    self.open_file_asking = false;
                }
                None => {}
            }
        }
        // The keys held as File > Open was chosen go with the file chosen.
        if let Some(path) = chosen {
            let asking = std::mem::take(&mut self.open_file_asking);
            self.open_chosen(ctx, path, asking);
        }
        if let Some(dialog) = &mut self.create_new {
            use crate::create_new::CreateAction;
            match dialog.show(ctx) {
                // Create in the Create an App sheet: the system's save
                // panel names the file where there is one, else the
                // dialog's own.
                Some(CreateAction::ChooseLocation) => {
                    let request = crate::create_new::CreateNewDialog::panel_request();
                    if self.show_file_panel(ctx, Launch::CreateNew, &request) {
                        self.create_new = None;
                    } else if let Some(dialog) = &mut self.create_new {
                        dialog.choose_location();
                    }
                }
                Some(CreateAction::Create(path)) => self.create_file(ctx, &path),
                Some(CreateAction::Cancel) => self.create_new = None,
                None => {}
            }
        }
        if let Some(dialog) = &mut self.host_dialog {
            match dialog.show(ctx) {
                Some(connect::HostAction::Save { replacing, host }) => {
                    self.host_dialog = None;
                    let server = host.server();
                    self.edit_file_history(crate::file_history::Change::SaveHost {
                        replacing,
                        host,
                    });
                    self.home.show_host(server);
                }
                Some(connect::HostAction::Cancel) => self.host_dialog = None,
                None => {}
            }
        }
        if let Some(mut dialog) = self.network.take_if(|dialog| dialog.is_closable()) {
            let action = dialog.show(ctx, self.network_view());
            self.network = Some(dialog);
            if let Some(action) = action {
                self.network_action(ctx, action);
            }
        }
        let Some(dialog) = &mut self.local_login else {
            return;
        };
        match dialog.show(ctx) {
            Some(LoginAction::Open) if !dialog.pending => {
                dialog.pending = true;
                dialog.error = None;
                let file = om_data::LocalFile {
                    path: dialog.path.clone(),
                    credentials: Some((
                        dialog.account.trim().to_owned(),
                        zeroize::Zeroizing::new(dialog.password.to_string()),
                    )),
                };
                use zeroize::Zeroize;
                dialog.password.zeroize();
                self.open_local(ctx, file);
            }
            Some(LoginAction::Cancel) => {
                // The file waits in the provider for an account: it closes.
                self.local_login = None;
                if self.status == ConnectStatus::Connecting {
                    self.close_file(ctx);
                } else {
                    self.epoch += 1;
                    let window = self.w.id;
                    if let Err(err) = self.worker.send(ctx, self.epoch, window, Request::Close) {
                        self.fail(&err);
                    }
                }
            }
            _ => {}
        }
    }

    /// Ask for an account for a related file that refused this window's
    /// file's account (#214) once the window's layout needs it: a field or
    /// portal of an occurrence of the file's tables. FileMaker Pro asks
    /// then, not at open (reported by a FileMaker Pro 26 run on a local
    /// pair); one dialog at a time, each file once a session.
    fn raise_related_sign_in(&mut self) {
        if let Some(login) = &self.related_login {
            let window = login.window;
            if self.w.id == window || self.windows.iter().any(|d| d.id == window) {
                return;
            }
            // Its window closed: the file stays unavailable.
            self.related_login = None;
        }
        let file = self.w.file_id;
        let Some(pending) = self.related_sign_ins.get_mut(&file) else {
            return;
        };
        let Some(crate::session::RenderState::Loaded(render)) =
            self.w.session.as_ref().map(|s| &s.render)
        else {
            return;
        };
        let used: std::collections::BTreeSet<u64> = render
            .layout
            .objects
            .objects
            .iter()
            .filter_map(|object| {
                object
                    .field_spec()
                    .map(|spec| spec.table_key)
                    .or_else(|| object.portal.as_ref().map(|p| p.table_alias_key))
            })
            .filter_map(om_layout::occurrence_id)
            .collect();
        let Some(index) = pending
            .iter()
            .position(|s| !s.occurrences.is_disjoint(&used))
        else {
            return;
        };
        let sign_in = pending.remove(index);
        self.related_asked.insert((file, sign_in.file.clone()));
        // FileMaker Pro fills the user's name first (#214's FileMaker Pro run).
        let account = om_data::host::machine::user_name();
        self.related_login = Some(RelatedLogin {
            window: self.w.id,
            dialog: crate::open_file::LoginDialog::related(&sign_in.file, account),
            file: sign_in.file,
        });
    }

    /// A related file's account dialog (`raise_related_sign_in`): Sign in
    /// sends one Login with the account typed; Cancel leaves the file
    /// unavailable for the session.
    fn related_sign_in(&mut self, ctx: &egui::Context) {
        use crate::open_file::LoginAction;
        self.raise_related_sign_in();
        let window = self.w.id;
        let Some(RelatedLogin { file, dialog, .. }) =
            self.related_login.as_mut().filter(|l| l.window == window)
        else {
            return;
        };
        match dialog.show(ctx) {
            Some(LoginAction::Open) if !dialog.pending => {
                dialog.pending = true;
                dialog.error = None;
                let job = worker::SignInJob {
                    file: file.clone(),
                    account: dialog.account.trim().to_owned(),
                    password: zeroize::Zeroizing::new(dialog.password.to_string()),
                };
                use zeroize::Zeroize;
                dialog.password.zeroize();
                self.request(ctx, Request::SignInRelated(Box::new(job)));
            }
            Some(LoginAction::Cancel) => self.related_login = None,
            _ => {}
        }
    }

    /// The change-password dialog (#157): OK sends the new password once it
    /// and its confirmation match; Cancel closes the waiting file, as the
    /// sign-in dialog's Cancel does.
    fn change_password_dialog(&mut self, ctx: &egui::Context) {
        use crate::open_file::ChangeAction;
        let Some(dialog) = &mut self.change_password else {
            return;
        };
        match dialog.show(ctx) {
            Some(ChangeAction::Change) if !dialog.pending => {
                if *dialog.new != *dialog.confirm {
                    dialog.error =
                        Some("The new password and its confirmation do not match.".into());
                    return;
                }
                dialog.pending = true;
                dialog.error = None;
                let new = std::mem::take(&mut dialog.new);
                use zeroize::Zeroize;
                dialog.confirm.zeroize();
                let path = dialog.path.clone();
                self.error = None;
                self.epoch += 1;
                self.status = ConnectStatus::Connecting;
                self.opening = Some(Opening::local(path));
                self.request(
                    ctx,
                    Request::ChangeDuePassword(Box::new(worker::NewPassword(new))),
                );
            }
            Some(ChangeAction::Cancel) => {
                // The file waits in the provider for an account: it closes,
                // as after the sign-in dialog's Cancel.
                self.change_password = None;
                if self.status == ConnectStatus::Connecting {
                    self.close_file(ctx);
                } else {
                    self.epoch += 1;
                    let window = self.w.id;
                    if let Err(err) = self.worker.send(ctx, self.epoch, window, Request::Close) {
                        self.fail(&err);
                    }
                }
            }
            _ => {}
        }
    }

    /// File > Change Password…'s dialog (#830): OK sends the old and new
    /// passwords once the new one and its confirmation match; a refusal
    /// keeps the dialog up with its reason.
    fn own_password_dialog(&mut self, ctx: &egui::Context) {
        use crate::open_file::ChangeAction;
        let Some((window, file, _)) = &self.own_password else {
            return;
        };
        let (window, file) = (*window, *file);
        // Its window closed, or shows another file now: the change is not
        // sent to another file.
        let alive = |d: &windows::Doc| d.id == window && d.file_id == file && d.session.is_some();
        if !(alive(&self.w) || self.windows.iter().any(alive)) {
            self.own_password = None;
            return;
        }
        if self.w.id != window {
            return;
        }
        let Some((_, _, dialog)) = &mut self.own_password else {
            return;
        };
        match dialog.show(ctx) {
            Some(ChangeAction::Change) if !dialog.pending => {
                if *dialog.new != *dialog.confirm {
                    dialog.error =
                        Some("The new password and its confirmation do not match.".into());
                    return;
                }
                dialog.pending = true;
                dialog.error = None;
                let pair = worker::PasswordPair {
                    old: dialog.old.take().unwrap_or_default(),
                    new: std::mem::take(&mut dialog.new),
                };
                dialog.old = Some(Default::default());
                use zeroize::Zeroize;
                dialog.confirm.zeroize();
                self.request(ctx, Request::ChangePassword(Box::new(pair)));
            }
            Some(ChangeAction::Cancel) => self.own_password = None,
            _ => {}
        }
    }

    /// What Open Network File or a sign-in shows this frame.
    fn network_view(&self) -> connect::NetworkView<'_> {
        connect::NetworkView {
            client_license: self.client_license,
            connecting: self.status == ConnectStatus::Connecting,
            saved: self.launcher.has_home().then(|| self.file_history.hosts()),
            covered: self.error.is_some() || self.host_message_shown(),
        }
    }

    /// Open Network File's or a sign-in's Open opens its file, which the
    /// dialog waits for; its Cancel stops the file opening, and closes it
    /// when it is not the window's launcher.
    fn network_action(&mut self, ctx: &egui::Context, action: connect::NetworkAction) {
        match action {
            connect::NetworkAction::Open {
                connection,
                save_host,
            } => {
                if let Some(dialog) = &self.network {
                    self.use_saved_license = dialog.use_saved_license;
                }
                use zeroize::Zeroize;
                self.form.password.zeroize();
                self.form = ConnectForm::from(connection);
                self.apply(ctx, Action::Connect);
                // Saved once the file opens (`file_opened`); a failed open
                // drops it, and the dialog, still ticked, asks again.
                if let Some(opening) = &mut self.opening {
                    opening.save_host = save_host;
                }
            }
            connect::NetworkAction::Cancel => {
                if self.status == ConnectStatus::Connecting {
                    self.apply(ctx, Action::CancelConnect);
                }
                if self
                    .network
                    .as_ref()
                    .is_some_and(|dialog| dialog.is_closable())
                {
                    self.network = None;
                }
            }
        }
    }

    /// Open `file`, a file on this computer, in this window.
    fn open_local(&mut self, ctx: &egui::Context, file: om_data::LocalFile) {
        self.open_local_with(ctx, file, false);
    }

    /// Whether a launch command (Home's and the File menu's file commands)
    /// can start, as the File menu's rows for them show. Create New's
    /// sheet and chooser and File > Open's chooser are modal, as FileMaker
    /// Pro's sheet and Open dialog are (not measured in detail): no launch
    /// starts over them, the other one included, so two are never up
    /// together ([#837](https://github.com/OpenMaker-Dev/openmaker/issues/837)).
    fn can_launch(&self) -> bool {
        self.status == ConnectStatus::Idle
            && self.file_panel.is_none()
            && self.create_new.is_none()
            && self.open_file.is_none()
            && self.local_login.is_none()
            && self.change_password.is_none()
            && self.closing.is_none()
    }

    /// A File > Close (or, with `quit`, a Quit) of the front file.
    fn closing_front(&mut self, quit: bool) -> Closing {
        self.closing_of(self.w.file_id, quit)
    }

    /// A File > Close (or, with `quit`, a Quit) of `file`, with the windows
    /// it has now.
    fn closing_of(&mut self, file: u64, quit: bool) -> Closing {
        let id = self.next_close_id;
        self.next_close_id = id.wrapping_add(1);
        Closing {
            id,
            file,
            windows: self
                .docs()
                .filter(|doc| doc.file_id == file)
                .map(|doc| doc.id)
                .collect(),
            quit,
            quiet: false,
        }
    }

    /// Check every window the close can discard. A continued close checks
    /// again because another window can acquire a draft while it waits.
    fn layout_close_refusal(&self, action: &Action) -> Option<&'static str> {
        let file = match action {
            Action::Quit => None,
            Action::CloseFile => Some(self.w.file_id),
            Action::CloseWindow => match self.closing.as_ref().filter(|c| c.file == self.w.file_id)
            {
                Some(closing) if closing.quit => None,
                Some(closing) => Some(closing.file),
                None => return self.w.layout_close_refusal(),
            },
            _ => return None,
        };
        self.unsaved_layout_message(file)
    }

    fn unsaved_layout_message(&self, file: Option<u64>) -> Option<&'static str> {
        self.docs()
            .filter(|doc| doc.session.is_some() && file.is_none_or(|file| doc.file_id == file))
            .find_map(windows::Doc::layout_close_refusal)
    }

    fn close_is_current(&self, id: u64) -> bool {
        self.closing.as_ref().is_some_and(|close| close.id == id)
    }

    fn commit_is_for_close(&self, id: u64) -> bool {
        self.w.deferred_action.as_ref().and_then(Action::close_id) == Some(id)
    }

    fn cancel_close(&mut self, id: Option<u64>) {
        if id.is_some_and(|id| self.close_is_current(id)) {
            self.closing = None;
        }
    }

    /// Keep a file close's scope when this window waits on a trigger or a
    /// record save. If the close stops or another file close replaces it,
    /// the saved action cannot go on as a standalone window close.
    fn scoped_close_action(&self, action: Action) -> Action {
        match (&action, self.closing.as_ref()) {
            (Action::CloseWindow, Some(close)) if close.file == self.w.file_id => {
                Action::ContinueCloseWindow(close.id)
            }
            (Action::CommitRecord, _) => self
                .w
                .deferred_action
                .as_ref()
                .and_then(Action::close_id)
                .map_or(action, Action::ContinueCloseCommit),
            _ => action,
        }
    }

    /// The window File > Close or Quit closes next: the first of the
    /// closing file's windows still open.
    fn next_to_close(&self) -> Option<u32> {
        let closing = self.closing.as_ref()?;
        closing.windows.iter().copied().find(|id| {
            self.docs()
                .any(|doc| doc.id == *id && doc.file_id == closing.file)
        })
    }

    /// Window `closed` of the file File > Close or Quit is closing has
    /// gone, not the file's last: the close goes on with the next of the
    /// windows it began with, not whichever is in front now (a close
    /// trigger may have brought another file forward). Past those, or
    /// after a window it did not begin with, it stops (`Closing`).
    fn close_next(&mut self, ctx: &egui::Context, closed: u32) {
        let next = self
            .closing
            .as_ref()
            .filter(|closing| closing.windows.contains(&closed))
            .and_then(|_| self.next_to_close());
        match next {
            Some(next) => {
                self.with_window(next, |app| app.close_window(ctx));
            }
            None => self.closing = None,
        }
    }

    /// Close the window as the close under way closes it: with its close
    /// triggers, or without them in a close a trigger took over
    /// (`Closing::quiet`).
    fn close_window(&mut self, ctx: &egui::Context) {
        let file = self.w.file_id;
        let quiet = self
            .closing
            .as_ref()
            .is_some_and(|closing| closing.file == file && closing.quiet);
        self.script.bypass = quiet;
        self.apply(ctx, Action::CloseWindow);
        self.script.bypass = false;
    }

    /// Quit closes the next open file as File > Close does, a hidden one
    /// (a close trigger may have opened it) too, and quits once none is
    /// left.
    fn quit_next(&mut self, ctx: &egui::Context) {
        let next = self
            .docs()
            .find(|doc| doc.session.is_some())
            .map(|doc| doc.id);
        match next {
            Some(next) => {
                self.with_window(next, |app| {
                    app.closing = Some(app.closing_front(true));
                    app.apply(ctx, Action::CloseWindow);
                });
            }
            None => self.quit_after_closes(ctx),
        }
    }

    fn history_path(&self) -> Option<&std::path::Path> {
        self.settings_path
            .as_deref()
            .filter(|_| self.launcher.has_home() && !self.sample_data)
    }

    /// Change Recent or Favorites and save them. One the user asked for
    /// that cannot be saved is an alert; one that follows from opening a
    /// file or switching tabs is noted on Home instead, once, so a settings
    /// file that cannot be written does not alert on every open. Either way
    /// the change shows until the app quits.
    fn edit_file_history(&mut self, change: crate::file_history::Change) {
        let path = self.history_path().map(std::path::Path::to_path_buf);
        let requested = change.requested();
        // Saved as its file opens, a host's failure waits for any alert
        // the opening file raises, and is not lost to it.
        let waits = matches!(change, crate::file_history::Change::AddHost(_));
        match self.file_history.change(path.as_deref(), change) {
            Ok(()) => self.history_error = None,
            Err(error) if waits => self.waiting_alerts.push_back(error.message),
            Err(error) if requested => self.error = Some(error.message),
            Err(error) => self.history_error = Some(error.message),
        }
    }

    /// Run a launch command once no file is open: the front file closes
    /// first, through its usual commit path and close triggers, and a veto
    /// or refused save drops the command. Nothing closes while another file
    /// is open, hidden ones included, or while a window of the front file
    /// has unsaved layout changes: an alert says which.
    fn launch(&mut self, ctx: &egui::Context, launch: Launch) {
        use crate::file_history::{Change, SavedFile};
        if !self.can_launch() {
            return;
        }
        let front = self.w.session.is_some().then_some(self.w.file_id);
        let open = || self.docs().filter(|doc| doc.session.is_some());
        // A file left open behind Home, such as a hidden one a close
        // trigger opened, refuses every command that would open a file:
        // the provider would close it under its windows. Switching Home's
        // tab opens nothing.
        let others = open().any(|doc| Some(doc.file_id) != front);
        if others && (front.is_some() || !matches!(launch, Launch::Home(_))) {
            self.error = Some(OTHER_FILES_OPEN.into());
            return;
        }
        // Without Home (an embedding with Open Network File alone) there
        // is no list to show, and nothing closes for one.
        if matches!(launch, Launch::Home(_) | Launch::Hosts) && !self.launcher.has_home() {
            return;
        }
        if front.is_some() {
            if let Some(message) = self.unsaved_layout_message(None) {
                self.error = Some(message.into());
                return;
            }
            // Offline the close cannot save, and would drop what the
            // windows hold: a command that only closes the file on its way
            // leaves that choice to the user.
            let lost_edits = open().any(|doc| {
                doc.connection_lost.is_some()
                    && (doc.document.unsaved() > 0 || doc.uncommitted.is_some())
            });
            if lost_edits {
                self.error = Some(LOST_EDITS.into());
                return;
            }
            self.launch_after_close = Some((launch, self.w.file_id));
            self.apply(ctx, Action::CloseFile);
            return;
        }
        // One dialog opens a file at a time: the command's takes the place
        // of Open Network File or a sign-in.
        if self.network.take().is_some() {
            connect::forget_password(ctx);
        }
        self.host_dialog = None;
        let license = self.use_saved_license;
        match launch {
            Launch::CreateNew => {
                self.create_new = Some(crate::create_new::CreateNewDialog::new());
            }
            Launch::OpenFile { asking } => {
                let request = crate::open_file::OpenFileDialog::panel_request();
                if !self.show_file_panel(ctx, Launch::OpenFile { asking }, &request) {
                    self.open_file = Some(crate::open_file::OpenFileDialog::new());
                    self.open_file_asking = asking;
                }
            }
            Launch::Home(tab) => {
                self.home.show_files();
                if self.file_history.tab() != tab {
                    self.home.forget_selection();
                    self.edit_file_history(Change::Select(tab));
                }
            }
            Launch::Hosts => self.home.show_hosts(self.file_history.hosts()),
            Launch::NetworkFile(path) => {
                self.network = Some(
                    connect::NetworkDialog::path(path, license).closable(self.launcher.has_home()),
                );
            }
            Launch::Saved(SavedFile::Local { path }) => {
                self.apply(ctx, Action::OpenLocal(path));
            }
            Launch::Saved(SavedFile::Hosted { host, port, file }) => {
                self.network = Some(connect::NetworkDialog::sign_in(host, port, file, license));
            }
        }
    }

    /// [`Self::open_local`]; with `ask` and no credentials, asking for an
    /// account whatever File Options say.
    fn open_local_with(&mut self, ctx: &egui::Context, file: om_data::LocalFile, ask: bool) {
        self.error = None;
        self.epoch += 1;
        self.status = ConnectStatus::Connecting;
        self.opening = Some(Opening::local(file.path.clone()));
        if ask && file.credentials.is_none() {
            self.request(ctx, Request::OpenLocalAsking(file.path));
        } else {
            self.request(ctx, Request::OpenLocal(file));
        }
    }

    /// The window's mode as `Get ( WindowMode )` reports it.
    fn window_mode(&self) -> om_data::host::WindowMode {
        match self.w.mode {
            Mode::Browse => om_data::host::WindowMode::Browse,
            Mode::Find => om_data::host::WindowMode::Find,
            Mode::Preview => om_data::host::WindowMode::Preview,
            Mode::Layout => om_data::host::WindowMode::Layout,
        }
    }

    /// A dialog or alert over the document has the keyboard.
    fn dialog_over_document(&self) -> bool {
        self.dialog_open() || self.host_message_shown()
    }

    /// A text editor in the canvas, sidebar or Inspector keeps its keys.
    fn layout_selection_session(&self, ctx: &egui::Context) -> Option<&Session> {
        self.w.session.as_ref().filter(|session| {
            self.w.mode == Mode::Layout
                && matches!(session.geometry, crate::session::Geometry::Loaded(_))
                && self.w.connection_lost.is_none()
                && self.design_allowed()
                && self.full_menus()
                && !self.w.layout_workspace.edits_held()
                && !self.dialog_over_document()
                && !self.script.busy()
                && self.script.prompt.is_none()
                && !ctx.text_edit_focused()
        })
    }

    fn can_select_all_layout_objects(&self, ctx: &egui::Context) -> bool {
        self.w.tool.select_all_filter().is_some() && self.layout_selection_session(ctx).is_some()
    }

    /// Select Same works from the Selection tool's selection ("with the
    /// arrow pointer, click an object"), when a selected object has a kind
    /// to match.
    fn can_select_same_layout_objects(&self, ctx: &egui::Context) -> bool {
        self.w.tool == LayoutTool::Selection
            && self
                .layout_selection_session(ctx)
                .is_some_and(|session| !self.w.layout_workspace.same_kinds(session).is_empty())
    }

    /// A dialog, alert or confirmation of the app's is open: the host's
    /// message waits for it ([`Self::host_message_shown`]).
    fn dialog_open(&self) -> bool {
        self.error.is_some() || self.dialog_open_besides_error()
    }

    /// A dialog of the app's other than its error alert (a failure, such as
    /// a save the host refused) is open.
    fn dialog_open_besides_error(&self) -> bool {
        self.file_panel.is_some()
            || self.manage_layouts.is_some()
            || self.layout_setup.is_some()
            || self.part_setup.is_some()
            || self.w.layout_workspace.setting_up_button()
            || self.new_layout.is_some()
            || self.database.is_some()
            || self.security.is_some()
            || self.value_lists.is_some()
            || self.workspace.is_some()
            || self.license_dialog.is_some()
            || self.settings.is_some()
            || self.reconnect.is_some()
            || self.open_file.is_some()
            || self.create_new.is_some()
            || self.local_login.is_some()
            || self.host_dialog.is_some()
            // Not the launcher without Home, which leaves the window's
            // commands working.
            || self.network.as_ref().is_some_and(|dialog| dialog.is_closable())
            || self.change_password.is_some()
            || self.own_password.is_some()
            || self
                .related_login
                .as_ref()
                .is_some_and(|login| login.window == self.w.id)
            || self.w.delete_record.is_some()
            || self.w.delete_layout.is_some()
            || self.w.delete_portal_row.is_some()
            || self.forced_alert.is_some()
            || self.script.prompt.is_some()
            || self.w.document.other_dialog_open()
            || self.value_list_edit.is_some()
    }

    /// The cells of the current record's later repetitions (2 and up,
    /// `F * 256 + n`) that scripts set and no commit has kept, with the
    /// record's base table and id: the record's own related draft shows
    /// them (`DocumentState::related_drafts`). First repetitions are drafts
    /// by name, which the record's fields show already.
    fn scripted_repetitions(
        &self,
        open: &crate::scripting::window::Uncommitted,
    ) -> Option<(u64, u64, crate::scripting::Cells)> {
        let session = self.w.session.as_ref()?;
        let schema = self.w.calcs.schema()?;
        let table = crate::calc::layout_occurrence(session).and_then(|o| schema.table_of(o))?;
        let record = u64::try_from(session.current_record()?.1.id).ok()?;
        let cells: crate::scripting::Cells = open
            .cells
            .iter()
            .filter(|(cell, _)| {
                !table.fields.contains_key(cell) && table.fields.contains_key(&(**cell >> 8))
            })
            .map(|(cell, value)| (*cell, value.clone()))
            .collect();
        (!cells.is_empty()).then_some((table.id, record, cells))
    }

    /// The field object of the active field, whose "Go to next object
    /// using" says where the keypad's Enter goes
    /// (`FieldObject::next_object_on_enter`; layout-model.md 5.4.1). That
    /// FileMaker Pro then goes on, rather than committing, is inferred from
    /// the option, not measured.
    fn active_field_object(&self) -> Option<&om_layout::FieldObject> {
        let (Some(_), Some(object), Some(session)) = (
            &self.w.document.active,
            self.w.document.active_object,
            &self.w.session,
        ) else {
            return None;
        };
        let crate::session::RenderState::Loaded(layout) = &session.render else {
            return None;
        };
        layout
            .layout
            .objects
            .get(object)
            .and_then(|object| object.field_obj.as_ref())
    }

    fn field_traversal(&self, enter_keys: bool) -> FieldTraversal {
        let field = self.active_field_object();
        FieldTraversal {
            enter: enter_keys && field.is_some_and(om_layout::FieldObject::next_object_on_enter),
            return_key: field.is_some_and(om_layout::FieldObject::next_object_on_return),
        }
    }

    fn insert_shortcuts_enabled(&self) -> bool {
        self.text_field_entered()
            && self.menu_commands() != om_data::host::privilege_set::MenuCommands::Minimum
    }

    fn shortcuts(&self, ui: &Ui, actions: &mut Vec<Action>) {
        let open = self.w.session.is_some();
        // Document shortcuts must not act through dialogs or while searching
        // their contents (e.g. Cmd+L must not change mode behind a modal).
        if self.dialog_over_document() {
            return;
        }
        let browse = self.w.mode == Mode::Browse;
        // Delete and Backspace go to a text field that has the keyboard.
        let typing = ui.ctx().egui_wants_keyboard_input();
        let draft_history = self.layout_history_has_focus(ui.ctx());
        let shown_layout = self.w.session.as_ref().and_then(|session| session.layout);
        let object_selected = self.w.mode == Mode::Layout
            && self
                .w
                .session
                .as_ref()
                .is_some_and(|session| self.w.layout_workspace.selection_count(session) > 0);
        let layout_keys = !egui::Popup::is_any_open(ui.ctx())
            && self.layout_selection_session(ui.ctx()).is_some();
        let mut commit = false;
        let mut record_move = Vec::new();
        // Insert's shortcuts, into the field entered (the menu's own
        // availability: Editing only keeps them too).
        let inserts = self.insert_shortcuts_enabled();
        // Copy with no field entered or other widget typing: the record's
        // (Edit > Copy's availability).
        let record_copy = browse
            && !typing
            && self.w.document.active.is_none()
            && self.w.connection_lost.is_none()
            && self.menu_commands() != om_data::host::privilege_set::MenuCommands::Minimum
            && self.current_layout_record().is_some()
            && !self
                .w
                .session
                .as_ref()
                .is_some_and(|session| self.w.document.selected_container(session).is_some());
        // The keypad's Enter, unlike Return, commits the record or goes to
        // the next object (`keypad`) from a field of the record or with no
        // editor focused. In an open menu or list, or in a box of the
        // toolbar (Quick Find, the record number), it acts as Return, and
        // Return keeps its own use there too.
        let enter_keys = browse
            && !egui::Popup::is_any_open(ui.ctx())
            && (self.w.document.active.is_some() || !typing);
        let traversal = self.field_traversal(enter_keys);
        let enter_goes_next = traversal.enter;
        let traverses_fields = |event: &egui::Event| traversal.matches(event);
        // A commit or record key after typing in the same frame waited for
        // this one: the editor has applied the typing (below). It goes back
        // only in the next frame, and only to the file, mode, layout, record
        // and field it was typed in. Otherwise (a script ran or moved, a
        // dialog came up) it is dropped rather than commit what the window
        // shows by then.
        let held_id = egui::Id::unique("held_commit_keys").with(ui.ctx().viewport_id());
        let frame = ui.ctx().cumulative_frame_nr();
        let typed_in = self.held_keys_owner();
        let field_target = (inserts || record_copy).then(|| self.field_menu_target(ui.ctx()));
        let held: Option<(u64, HeldKeysOwner, Vec<egui::Event>)> =
            ui.ctx().data_mut(|data| data.remove_temp(held_id));
        let mut hold = None;
        ui.input_mut(|input| {
            if let Some((_, _, held)) =
                held.filter(|(at, owner, _)| at + 1 == frame && *owner == typed_in)
            {
                input.events.splice(0..0, held);
            }
            if input.consume_shortcut(&shortcuts::QUIT) {
                actions.push(Action::Quit);
            }
            if input.consume_shortcut(&shortcuts::SETTINGS) {
                actions.push(Action::ShowSettings);
            }
            if input.consume_shortcut(&shortcuts::OPEN) {
                actions.push(Action::ShowOpenFile);
            }
            if input.consume_shortcut(&shortcuts::MINIMIZE) {
                actions.push(Action::Minimize);
            }
            if !open {
                return;
            }
            if input.consume_shortcut(&shortcuts::CLOSE) {
                actions.push(Action::CloseFile);
            }
            if input.consume_shortcut(&shortcuts::PRINT)
                && matches!(self.w.mode, Mode::Browse | Mode::Preview)
                && self.prints()
            {
                actions.push(Action::Step(43, 0));
            }
            let design = self.can_manage_design();
            for mode in Mode::ALL {
                if input.consume_shortcut(&mode.shortcut())
                    && mode != self.w.mode
                    && (mode != Mode::Layout || design)
                {
                    actions.push(Action::SetMode(mode));
                }
            }
            if input.consume_shortcut(&shortcuts::REFRESH) {
                actions.push(Action::Refresh);
            }
            if input.consume_shortcut(&KeyboardShortcut::new(
                Modifiers::COMMAND.plus(Modifiers::SHIFT),
                Key::D,
            )) && design
            {
                actions.push(Action::ManageDatabase);
            }
            if input.consume_shortcut(&KeyboardShortcut::new(
                Modifiers::COMMAND.plus(Modifiers::SHIFT),
                Key::S,
            )) && design
            {
                actions.push(Action::ScriptWorkspace);
            }
            if self.w.mode == Mode::Layout && design {
                if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::N)) {
                    actions.push(Action::NewLayout);
                }
                if let Some(layout) = shown_layout {
                    if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::E)) {
                        actions.push(Action::DeleteLayout(layout));
                    }
                }
            }
            if self.w.mode == Mode::Layout {
                use crate::layout_canvas::DraftEdit;

                // Keys can share a frame. Route draft commands in input order
                // so a nudge sees a preceding selection, Undo sees preceding
                // edits, and Save sees the result.
                let mut has_selection = object_selected;
                input.events.retain(|event| {
                    let egui::Event::Key {
                        key,
                        modifiers,
                        pressed: true,
                        ..
                    } = event
                    else {
                        return true;
                    };
                    let action = match key {
                        Key::S
                            if self.w.connection_lost.is_none()
                                && modifiers.matches_exact(Modifiers::COMMAND) =>
                        {
                            Action::SaveLayout
                        }
                        _ if layout_keys
                            && self.w.tool.select_all_filter().is_some()
                            && *key == shortcuts::SELECT_ALL.logical_key
                            && modifiers.matches_exact(shortcuts::SELECT_ALL.modifiers) =>
                        {
                            has_selection = true;
                            Action::SelectAllLayoutObjects
                        }
                        _ if layout_keys
                            && has_selection
                            && self.w.tool == LayoutTool::Selection
                            && *key == shortcuts::SELECT_SAME.logical_key
                            && modifiers.matches_exact(shortcuts::SELECT_SAME.modifiers) =>
                        {
                            Action::SelectSameLayoutObjects
                        }
                        Key::Delete | Key::Backspace
                            if has_selection && !typing && modifiers.is_none() =>
                        {
                            Action::DeleteLayoutObject
                        }
                        Key::Z
                            if draft_history
                                && modifiers.matches_exact(shortcuts::REDO.modifiers) =>
                        {
                            Action::EditLayoutDraft(DraftEdit::Redo)
                        }
                        Key::Z
                            if draft_history
                                && modifiers.matches_exact(shortcuts::UNDO.modifiers) =>
                        {
                            Action::EditLayoutDraft(DraftEdit::Undo)
                        }
                        Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown
                            if layout_keys && has_selection =>
                        {
                            let step = match *modifiers {
                                Modifiers::NONE => NudgeStep::OnePoint,
                                Modifiers::SHIFT => NudgeStep::TenPoints,
                                #[cfg(target_os = "macos")]
                                Modifiers::ALT => NudgeStep::OnePoint,
                                _ => return true,
                            };
                            let direction = match key {
                                Key::ArrowLeft => NudgeDirection::Left,
                                Key::ArrowRight => NudgeDirection::Right,
                                Key::ArrowUp => NudgeDirection::Up,
                                Key::ArrowDown => NudgeDirection::Down,
                                _ => return true,
                            };
                            Action::NudgeLayoutObjects(direction.delta(step))
                        }
                        _ => return true,
                    };
                    actions.push(action);
                    false
                });
            }
            if let Some(target) = field_target.as_ref().filter(|_| inserts) {
                // The document may move focus in a later pass (including
                // when a keystroke trigger still has to decide the key).
                // Refuse the insert on either side of that key in this
                // batch, but still consume its shortcut before Zoom Out.
                let traversing = self.w.document.tab_in_progress()
                    || input.events.iter().any(traverses_fields)
                    || self.has_pending_keystroke(traverses_fields);
                // Before New Record: egui's match of Command-N ignores Shift.
                input.events.retain(|event| {
                    let Some(step) = insert_shortcut(event) else {
                        return true;
                    };
                    if !traversing {
                        actions.push(Action::FieldMenuStep(step, 0, Box::new(target.clone())));
                    }
                    false
                });
            }
            // With no field entered, Copy copies the record, as Edit > Copy
            // does then (`menubar::edit_menu`).
            if let Some(target) = field_target.as_ref().filter(|_| {
                record_copy
                    && !input.events.iter().any(|event| {
                        matches!(event, egui::Event::PointerButton { pressed: true, .. })
                    })
            }) {
                let copies = input.events.len();
                input
                    .events
                    .retain(|event| !matches!(event, egui::Event::Copy));
                if input.events.len() != copies {
                    actions.push(Action::FieldMenuStep(
                        steps::COPY_RECORD,
                        0,
                        Box::new(target.clone()),
                    ));
                }
            }
            if self.w.mode == Mode::Browse {
                // The editor applies typing when it draws. A commit or
                // record move takes focus before then, so defer it and
                // the following keys if there is still typing to apply.
                let exit_key = |event: &egui::Event| match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        (*key == Key::Enter && (modifiers.command || modifiers.mac_cmd))
                            || (enter_keys
                                && !enter_goes_next
                                && crate::keypad::is_enter_press(event))
                            || [shortcuts::PREVIOUS, shortcuts::NEXT]
                                .iter()
                                .any(|shortcut| {
                                    *key == shortcut.logical_key
                                        && modifiers.matches_logically(shortcut.modifiers)
                                })
                    }
                    _ => false,
                };
                if let Some(at) = input.events.iter().position(exit_key) {
                    if typing && input.events[..at].iter().any(edits_text) {
                        hold = Some(input.events.split_off(at));
                    }
                }
                if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::N)) {
                    actions.push(Action::NewRecord);
                }
                if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::D)) {
                    actions.push(Action::DuplicateRecord);
                }
                if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::E))
                    && self.browse_commands().allows(steps::DELETE_RECORD)
                {
                    actions.push(Action::DeleteRecord);
                }
                if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Enter)) {
                    actions.push(Action::CommitRecord);
                    commit = true;
                }
                let at = input.events.iter().position(crate::keypad::is_enter_press);
                if let Some(at) = at.filter(|_| enter_keys) {
                    if enter_goes_next {
                        // As a Tab: the document moves the focus.
                        input.events[at] = egui::Event::Key {
                            key: Key::Tab,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: Modifiers::NONE,
                        };
                    } else {
                        input
                            .events
                            .retain(|event| !crate::keypad::is_enter_press(event));
                        if !commit {
                            actions.push(Action::CommitRecord);
                            commit = true;
                        }
                    }
                }
            }
            if input.consume_shortcut(&shortcuts::STATUS_TOOLBAR) && self.toolbar_toggle_available()
            {
                actions.push(Action::ToggleToolbar);
            }
            if self.zooms() {
                if input.consume_shortcut(&shortcuts::ZOOM_IN)
                    || input.consume_shortcut(&shortcuts::ZOOM_IN_ALTERNATE)
                {
                    actions.push(Action::ZoomIn);
                }
                if input.consume_shortcut(&shortcuts::ZOOM_OUT) {
                    actions.push(Action::ZoomOut);
                }
            }
            // The Records menu's availability: a disabled Show All does
            // nothing, so it commits no edit either.
            let available = |step| {
                menubar::records_command(self.browse_commands(), self.w.session.as_ref(), step)
            };
            if browse
                && input.consume_shortcut(&KeyboardShortcut::new(
                    Modifiers::COMMAND.plus(Modifiers::SHIFT),
                    Key::T,
                ))
                && available(steps::OMIT_MULTIPLE)
            {
                actions.push(Action::Step(steps::OMIT_MULTIPLE, 0));
            }
            if browse && !input.modifiers.alt && !input.modifiers.shift {
                for (key, step) in [
                    (Key::J, steps::SHOW_ALL),
                    (Key::T, steps::OMIT_RECORD),
                    (Key::R, steps::MODIFY_LAST_FIND),
                    (Key::S, steps::SORT_RECORDS),
                ] {
                    if input.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, key))
                        && available(step)
                    {
                        actions.push(Action::Step(step, 0));
                    }
                }
            }
            // Going to the previous or next record is Records > Go to
            // Record, which Editing only and Minimum keep (#137's and
            // #651's readings).
            let previous = input.consume_shortcut(&shortcuts::PREVIOUS);
            let next = input.consume_shortcut(&shortcuts::NEXT);
            if self.w.mode == Mode::Find {
                if input.consume_shortcut(&shortcuts::NEW_REQUEST) {
                    actions.push(Action::NewRequest);
                }
                if input.consume_shortcut(&shortcuts::DELETE_REQUEST) {
                    actions.push(Action::DeleteRequest);
                }
                let current = self.w.find.current_index();
                if previous && current > 0 {
                    actions.push(Action::GoToRequest(current - 1));
                }
                if next {
                    actions.push(Action::GoToRequest(current + 1));
                }
            } else if self.w.mode == Mode::Preview {
                if let Some((current, count)) =
                    self.w.session.as_ref().and_then(Session::preview_position)
                {
                    if previous && current > 0 {
                        actions.push(Action::GoToPage(current - 1));
                    }
                    if next && current + 1 < count {
                        actions.push(Action::GoToPage(current + 1));
                    }
                }
            } else if let Some(session) = &self.w.session {
                if previous && session.current > 0 {
                    record_move.push(Action::GoToRecord(session.current - 1));
                } else if next
                    && session
                        .total()
                        .is_some_and(|total| session.current + 1 < total)
                {
                    record_move.push(Action::GoToRecord(session.current + 1));
                }
            }
        });
        // Surrender focus outside the input lock, exactly as for the
        // Records menu. A veto must drop the move along with the exit.
        if browse {
            self.w.document.menu_leaves_field(ui, &mut record_move);
        }
        actions.extend(record_move);
        if let Some(hold) = hold {
            ui.ctx()
                .data_mut(|data| data.insert_temp(held_id, (frame, typed_in, hold)));
            ui.ctx().request_repaint();
        }
        // Keyboard Commit leaves the field (script-runtime.md 7.1):
        // surrender its editor before drawing so the existing focus-change
        // path holds Commit for Validate/Save/Exit, as for a background
        // click. A veto restores that field; the held record/window guards
        // prevent committing a different record after a trigger navigates.
        if commit && self.w.document.active.is_some() {
            ui.memory_mut(|memory| {
                if let Some(editor) = memory.focused() {
                    memory.surrender_focus(editor);
                }
            });
        }
    }

    /// The Script Workspace's actions once a save it waited for came back,
    /// in whichever window asked: they wait for the front window's next
    /// frame (`workspace_followups`).
    fn workspace_after_save(
        &mut self,
        ctx: &egui::Context,
        workspace_actions: Vec<crate::script_workspace::ScriptWorkspaceAction>,
    ) {
        let mut actions = Vec::new();
        self.workspace_actions(ctx, workspace_actions, &mut actions);
        self.workspace_followups.append(&mut actions);
    }

    /// Carry out what the Script Workspace asked for.
    fn workspace_actions(
        &mut self,
        ctx: &egui::Context,
        workspace_actions: Vec<crate::script_workspace::ScriptWorkspaceAction>,
        actions: &mut Vec<Action>,
    ) {
        use crate::script_workspace::ScriptWorkspaceAction;
        for action in workspace_actions {
            match action {
                ScriptWorkspaceAction::Close => actions.push(Action::DismissScriptWorkspace),
                ScriptWorkspaceAction::Save(script) => self
                    .request_workspace(ctx, |workspace| Request::SaveScript { workspace, script }),
                ScriptWorkspaceAction::SaveCatalog(catalog) => {
                    self.request_workspace(ctx, |workspace| Request::SaveScriptCatalog {
                        workspace,
                        catalog,
                    })
                }
                ScriptWorkspaceAction::Run(id) => actions.push(Action::RunScript(id)),
            }
        }
    }

    /// FileMaker titles a document window `file (host)`; Set Window Title
    /// replaces it.
    fn window_title(&self) -> String {
        self.doc_title(&self.w)
    }

    /// Window `doc`'s title ([`Self::window_title`]), whether or not the
    /// app works on it.
    pub(super) fn doc_title(&self, doc: &windows::Doc) -> String {
        if let (Some(title), Some(_)) = (&doc.title, &doc.session) {
            return title.clone();
        }
        match &doc.session {
            Some(session) => {
                let file = &session.target.file;
                let stem = om_data::file_refs::file_stem(file);
                if self.sample_data {
                    format!("{stem} - Sample Data")
                } else if session.target.local.is_some() {
                    // A file on this computer has no host to name.
                    stem.to_owned()
                } else {
                    format!("{stem} ({})", session.target.host)
                }
            }
            None => APP_TITLE.to_owned(),
        }
    }

    /// A FileMaker-style alert for errors: the app glyph, a bold message
    /// and a blue OK button.
    fn alert(&self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        // One alert at a time: the host's disconnect of a file, with its own
        // OK, before any other, which waits for it.
        let (message, dismiss) = match (&self.forced_alert, &self.error) {
            (Some((file, text)), _) => (text.clone(), Action::CloseDisconnectedFile(*file)),
            (None, Some(error)) => (error.clone(), Action::DismissAlert),
            (None, None) => return,
        };
        let offer = self
            .script
            .discard_offer
            .as_ref()
            .filter(|(_, text)| self.forced_alert.is_none() && *text == message)
            .map(|(target, _)| *target);
        let frame = egui::Frame::new()
            .fill(theme::DIALOG_BG)
            .stroke(egui::Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(12))
            .shadow(ctx.global_style().visuals.window_shadow)
            .inner_margin(egui::Margin::same(16));
        egui::Modal::new(Id::unique("alert"))
            .frame(frame)
            .backdrop_color(theme::SCRIM)
            .show(ctx, |ui| {
                ui.set_width(if offer.is_some() { 300.0 } else { 260.0 });
                ui.vertical_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(52.0, 52.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(12), theme::DEFAULT_BUTTON);
                    icons::paint(
                        ui.painter(),
                        rect.shrink(12.0),
                        Icon::Data,
                        theme::ON_ACCENT,
                        theme::DEFAULT_BUTTON,
                    );
                    ui.add_space(10.0);
                    // A message taller than the window scrolls, so the
                    // alert and its OK stay on screen (#981): the icon,
                    // the spacing, OK and the margins take 130 points,
                    // and 45 more stay free above and below.
                    let height = (ctx.content_rect().height() - 220.0).max(60.0);
                    // Its scroll state is the message's: another alert
                    // starts at its top.
                    egui::ScrollArea::vertical()
                        .id_salt(("alert message", &message))
                        .max_height(height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.vertical_centered(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&message)
                                            .font(egui::FontId::new(theme::BODY, theme::semibold()))
                                            .color(theme::TEXT),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    ui.add_space(14.0);
                    // Return and Escape always keep the edit. Only a new press: the
                    // repeats of a key held since an earlier alert do not
                    // dismiss the next one too (#859).
                    let key = ui.input(|input| {
                        input.events.iter().any(|event| {
                            matches!(
                                event,
                                egui::Event::Key {
                                    key: Key::Enter | Key::Escape,
                                    pressed: true,
                                    repeat: false,
                                    ..
                                }
                            )
                        })
                    });
                    if let Some(target) = offer {
                        ui.horizontal(|ui| {
                            let discard = widgets::dialog_button(
                                ui,
                                "Discard Changes",
                                false,
                                !self.script.running,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let keep =
                                        widgets::dialog_button(ui, "Keep Changes", true, true);
                                    if key || keep.clicked() {
                                        actions.push(dismiss.clone());
                                    } else if discard.clicked()
                                        && !ui.input(|i| i.key_pressed(Key::Enter))
                                    {
                                        actions.push(Action::DiscardHiddenEdit(target));
                                    }
                                },
                            );
                        });
                    } else if widgets::dialog_button(ui, "OK", true, true).clicked() || key {
                        actions.push(dismiss.clone());
                    }
                });
            });
    }

    /// The host disconnected window `window`'s file (`0x0870`: an
    /// administrator's close or disconnect ran out of time;
    /// network-protocol.md 6.5). The session routes the notice to the
    /// handles holding the file, and its connection let go of the file at
    /// once (`om_session`), so the window's provider took it for its own
    /// file. FileMaker Pro signs out of the file and disconnects, then
    /// alerts "File has been forcefully disconnected by the host. All
    /// affected windows will be closed.", with the administrator's text, and
    /// OK. Here the file's windows lose the connection at once, so nothing
    /// more is saved or asked of the host, and the alert's OK closes them
    /// ([`Action::CloseDisconnectedFile`]).
    pub(super) fn disconnected_by_host(&mut self, window: u32, message: &om_data::HostMessage) {
        let Some(file) = self.with_window(window, |app| app.w.file_id) else {
            return;
        };
        let queued = self
            .forced_disconnects
            .iter()
            .map(|(queued, _)| *queued)
            .chain(self.forced_alert.as_ref().map(|(alerted, _)| *alerted))
            .any(|queued| queued == file);
        if queued {
            return;
        }
        // Only the file's own windows and what is the file's: the other
        // files' windows, a close of them under way and their script go on.
        let lost = om_data::DataError::connection_lost(HOST_DISCONNECTED);
        if self.with_window(window, |app| app.mark_file_lost(&lost)) == Some(true) {
            if self
                .closing
                .as_ref()
                .is_some_and(|closing| closing.file == file)
            {
                self.closing = None;
            }
            if self.script.owner_file == Some(file) {
                self.stop_scripts();
            }
        }
        let mut alert = String::from(HOST_DISCONNECTED);
        if !message.text.is_empty() {
            alert.push_str(&format!("\n\n[From Administrator: “{}”]", message.text));
        }
        self.forced_disconnects.push_back((file, alert));
    }

    /// The host's alert that a file was disconnected shows now.
    pub(super) fn forced_alert_shown(&self) -> bool {
        self.forced_alert.is_some()
    }

    /// Whether the host administrator's message shows now: one waits, and
    /// no other dialog, alert or confirmation is open, whose keys it would
    /// share (Return, Escape). It waits for them, its countdown not started
    /// [I: FileMaker Pro shows it over them; OpenMaker's choice].
    pub(super) fn host_message_shown(&self) -> bool {
        !self.host_messages.is_empty() && !self.dialog_open()
    }

    /// The host administrator's message (Send Message), as FileMaker Pro
    /// shows it: "Message from “<server name>”", the text, and Close, with
    /// "(This dialog will be dismissed in N seconds.)"; it closes itself
    /// after [`HOST_MESSAGE_SECONDS`] (network-protocol.md 6.5,
    /// admin-console.md 9). Messages that came meanwhile follow, one at a
    /// time.
    fn host_message(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.host_message_shown() {
            return;
        }
        let Some(message) = self.host_messages.front().cloned() else {
            return;
        };
        let now = ctx.input(|input| input.time);
        let since = *self.host_message_since.get_or_insert(now);
        let left = HOST_MESSAGE_SECONDS - (now - since);
        if left <= 0.0 {
            actions.push(Action::DismissHostMessage);
            return;
        }
        // The countdown shows whole seconds: the next one comes then.
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(left.fract().max(0.05)));
        let frame = egui::Frame::new()
            .fill(theme::DIALOG_BG)
            .stroke(egui::Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(12))
            .shadow(ctx.global_style().visuals.window_shadow)
            .inner_margin(egui::Margin::same(16));
        egui::Modal::new(Id::unique("host message"))
            .frame(frame)
            .backdrop_color(theme::SCRIM)
            .show(ctx, |ui| {
                ui.set_width(320.0);
                ui.label(
                    RichText::new(format!("Message from “{}”", message.server_name))
                        .font(egui::FontId::new(theme::BODY, theme::semibold()))
                        .color(theme::TEXT),
                );
                ui.add_space(8.0);
                ui.add(egui::Label::new(RichText::new(&message.text).color(theme::TEXT)).wrap());
                ui.add_space(12.0);
                ui.label(
                    RichText::new(format!(
                        "(This dialog will be dismissed in {} seconds.)",
                        left.ceil() as u64
                    ))
                    .color(theme::CAPTION),
                );
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let close = widgets::dialog_button(ui, "Close", true, true);
                    // No other dialog is open (`host_message_shown`):
                    // Return and Escape, with any modifier, are its own.
                    let keys = ui.input_mut(|input| {
                        let before = input.events.len();
                        input.events.retain(|event| {
                            !matches!(
                                event,
                                egui::Event::Key {
                                    key: Key::Enter | Key::Escape,
                                    pressed: true,
                                    ..
                                }
                            )
                        });
                        input.events.len() != before
                    });
                    if close.clicked() || keys {
                        actions.push(Action::DismissHostMessage);
                    }
                });
            });
    }

    /// Whether View's Zoom In, Zoom Out and Actual Size change the window's
    /// zoom: the drawn layout in Browse, Find, Preview or Layout mode, and
    /// Browse's Table grid. Set Zoom Level can lock the window's zoom.
    /// Generic views keep their normal scale (#36).
    fn zooms(&self) -> bool {
        if self.w.zoom_locked {
            return false;
        }
        let Some(session) = self.w.session.as_ref() else {
            return false;
        };
        let drawn = matches!(session.render, crate::session::RenderState::Loaded(_));
        match self.w.mode {
            Mode::Browse => drawn || self.w.view == ViewMode::Table,
            Mode::Find => drawn && self.w.view != ViewMode::Table,
            Mode::Preview => drawn,
            Mode::Layout => matches!(session.geometry, crate::session::Geometry::Loaded(_)),
        }
    }

    fn can_export_records(&self) -> bool {
        self.w.session.as_ref().is_some_and(|s| s.layout.is_some())
            && matches!(self.w.mode, Mode::Browse | Mode::Preview)
            && self.w.connection_lost.is_none()
            && !self.w.document.pending
    }

    /// Whether File > Import Records can run here: as Export Records, in
    /// Browse mode, for an account that may change some record. FileMaker
    /// Pro disables Import's source items under [Read-Only Access] and keeps
    /// them under [Data Entry Only] (#156's reading).
    fn can_import_records(&self) -> bool {
        self.can_export_records()
            && self.w.mode == Mode::Browse
            && self
                .w
                .calcs
                .schema()
                .and_then(|schema| schema.authenticated_account.set_access.as_ref())
                .is_none_or(om_data::host::security::SetAccess::edits_any_record)
    }

    /// The account's privilege set as the host enforces it.
    fn set_access(&self) -> Option<&om_data::host::security::SetAccess> {
        self.w
            .calcs
            .schema()
            .and_then(|schema| schema.authenticated_account.set_access.as_ref())
    }

    /// Whether the account may print (session-identity.md 2.3).
    fn prints(&self) -> bool {
        self.set_access()
            .is_none_or(om_data::host::security::SetAccess::prints)
    }

    /// The menu commands the account's set makes available
    /// (session-identity.md 2.3).
    fn menu_commands(&self) -> om_data::host::privilege_set::MenuCommands {
        self.set_access().map_or(
            om_data::host::privilege_set::MenuCommands::All,
            om_data::host::security::SetAccess::menus,
        )
    }

    fn delete_target(&self) -> Option<(u32, i64)> {
        self.w.session.as_ref()?.delete_target()
    }

    fn browse_commands(&self) -> om_data::scripts::BrowseCommands {
        om_data::scripts::BrowseCommands {
            paused: self.script_paused(),
            create: self.w.record_capabilities.create && !self.w.document.pending,
            delete: self.delete_enabled(),
            current_record: self.delete_target().is_some(),
            partial: self.w.found_set.map(|set| set.partial),
            sorted: self.w.found_set.map(|set| set.sorted),
        }
    }

    fn full_menus(&self) -> bool {
        self.menu_commands() == om_data::host::privilege_set::MenuCommands::All
    }

    fn toolbar_toggle_available(&self) -> bool {
        !self.w.toolbar_locked && !self.is_card(self.w.id)
    }

    /// The status toolbar and the layout bar: usable under Editing only
    /// (FileMaker Pro 26.0.3, #137's reading), disabled under Minimum.
    /// Pro's menus keep layout and record navigation under Minimum, but of
    /// its toolbar only New, Delete Record, Find and Sort were read there
    /// (#651), so OpenMaker leaves both bars out [I].
    fn bars_usable(&self) -> bool {
        self.menu_commands() != om_data::host::privilege_set::MenuCommands::Minimum
    }

    /// The actions that are menu commands only (a menu item, its shortcut
    /// or a toolbar or layout bar button), which Editing only and Minimum
    /// menus leave out (FileMaker Pro Help, "Editing other privileges").
    /// Opening, closing and switching windows and files, running scripts,
    /// and what a layout object, a field or a dialog does stay; so do
    /// going to a record and committing it, which clicks on the layout do
    /// too, and performing a find, which Return in a request's field does
    /// (their toolbar, menu and shortcut are disabled instead).
    fn menu_command(menus: om_data::host::privilege_set::MenuCommands, action: &Action) -> bool {
        // Both keep layout navigation, the status toolbar and formatting
        // bar, zoom and Minimize Window (FileMaker Pro 26.0.3, #651's
        // reading).
        if matches!(
            action,
            Action::SelectLayout(_)
                | Action::ToggleToolbar
                | Action::ToggleFormattingBar
                | Action::ZoomIn
                | Action::ZoomOut
                | Action::ActualSize
                | Action::Minimize
        ) {
            return false;
        }
        // Editing only also keeps Show All, Show Omitted Only and Refresh
        // Window (#137's reading lists what Pro disables) and Export Field
        // Contents (#651's), and going back to Browse from a mode a script
        // entered (Cancel Find, Exit Preview), which grants nothing. Its
        // Edit and Insert menus keep Copy (the record's, with no field
        // entered) and the Insert commands into the field entered, as its
        // menus offer them [I: inferred, as Edit's own commands are].
        let editing = matches!(
            action,
            Action::Refresh
                | Action::Step(
                    steps::SHOW_ALL
                        | steps::SHOW_OMITTED
                        | steps::EXPORT_FIELD_CONTENTS
                        | steps::COPY_RECORD
                        | steps::INSERT_CURRENT_DATE
                        | steps::INSERT_CURRENT_TIME
                        | steps::INSERT_CURRENT_USER_NAME
                        | steps::INSERT_FROM_INDEX
                        | steps::INSERT_FROM_LAST_VISITED,
                    _
                )
                | Action::SetMode(Mode::Browse)
        );
        if editing && menus == om_data::host::privilege_set::MenuCommands::EditingOnly {
            return false;
        }
        matches!(
            action,
            Action::NewRecord
                | Action::DuplicateRecord
                | Action::DeleteRecord
                | Action::ExportRecords
                | Action::SaveRecordsAs(_)
                | Action::ImportRecords
                | Action::Step(..)
                | Action::QuickFind(_)
                | Action::SetView(_)
                | Action::SetMode(_)
                | Action::NewRequest
                | Action::DuplicateRequest
                | Action::DeleteRequest
                | Action::Refresh
                | Action::ChangePassword
        ) || Self::changes_design(action)
    }

    /// Whether the account may export records (session-identity.md 2.3).
    fn exports(&self) -> bool {
        self.set_access()
            .is_none_or(om_data::host::security::SetAccess::exports)
    }

    /// Whether Save Records as `format` can run here: the command's own
    /// check, the account's privileges (PDF is printing, Excel exporting:
    /// FileMaker Pro Help, "Editing other privileges") and the window
    /// connected with no save in flight.
    fn can_save_records(&self, format: SaveFormat) -> bool {
        let allowed = if format == SaveFormat::Pdf {
            self.prints()
        } else {
            self.exports()
        };
        if !allowed {
            return false;
        }
        let layout = self.w.session.as_ref().is_some_and(|s| s.layout.is_some());
        SaveRecords::interactive(format)
            .check(self.w.mode.runtime(), layout)
            .is_ok()
            && self.w.connection_lost.is_none()
            && !self.w.document.pending
    }

    /// The Save Records as commands the menus and toolbars offer: those
    /// that can run, while the window takes `input` and no script or dialog
    /// is in the way. A paused script leaves PDF alone (script-runtime.md
    /// 6.2).
    fn save_records_enabled(&self, input: bool) -> Vec<SaveFormat> {
        if !input || self.script.busy() || self.script.prompt.is_some() {
            return Vec::new();
        }
        let commands = self.browse_commands();
        SaveFormat::ALL
            .into_iter()
            .filter(|format| commands.allows(format.step_id()) && self.can_save_records(*format))
            .collect()
    }

    /// Whether `action` saves the window's record first (a navigation,
    /// closing, a replaced found set), and whether the record has changes
    /// to save.
    fn saves_first(&self, action: &Action) -> (bool, bool) {
        let navigate = matches!(
            *action,
            Action::SelectLayout(_)
                | Action::OpenNewLayout(_)
                | Action::GoToRecord(_)
                | Action::GoToRecordInField(..)
                | Action::NewRecord
                | Action::DuplicateRecord
                | Action::RunButton { .. }
                | Action::ExportRecords
                | Action::SaveRecordsAs(_)
                | Action::ImportRecords
                | Action::Refresh
                | Action::CloseWindow
                // Quick Find replaces the found set: the record is saved
                // first, its OnRecordCommit able to keep it open.
                | Action::QuickFind(_)
                // The record's edits are kept by layout: deleting the
                // layout they were made on would strand them, so they are
                // saved before Delete Layout asks (OpenMaker's choice;
                // FileMaker Pro's is not measured).
                | Action::DeleteLayout(_)
                // FileMaker Pro 26.0.3 commits the record when Edit… is
                // chosen, before Edit Value List opens (#869): it opens
                // only once the save is done, never on a refused one.
                | Action::EditValueList(_)
        ) || matches!(*action, Action::SetMode(mode) if mode != self.w.mode && self.w.mode == Mode::Browse);
        // A button's script starts from what scripts left on the record
        // (it is no commit); the user's own typing is saved first.
        let modified = match action {
            Action::RunButton { .. } => self
                .w
                .session
                .as_ref()
                .is_some_and(|session| !self.w.document.changes(session).is_empty()),
            _ => self.record_modified(),
        };
        (navigate, modified)
    }

    fn apply(&mut self, ctx: &egui::Context, action: Action) {
        let action = match action {
            Action::ContinueCloseCommit(id) => {
                if !self.close_is_current(id) || !self.commit_is_for_close(id) {
                    return;
                }
                Action::CommitRecord
            }
            Action::ContinueCloseWindow(id) => {
                if !self.close_is_current(id) {
                    return;
                }
                Action::CloseWindow
            }
            Action::FieldMenuStep(step, flags, target) => {
                if self.dialog_over_document() || self.field_menu_target(ctx) != *target {
                    return;
                }
                Action::Step(step, flags)
            }
            action => action,
        };
        // A deferred menu command may already have run field-exit triggers.
        // Stop it or a shortcut before a save or its commit triggers. A
        // transfer the user chose before the pause, resuming after its save
        // (`bypass`, as when an OnWindowTransaction script paused during
        // that save), still runs: only one chosen during the pause stops.
        if self.w.mode == Mode::Browse && self.script_paused() {
            let transfer = !self.script.bypass;
            let step = match &action {
                Action::NewRecord => Some(steps::NEW_RECORD),
                Action::DuplicateRecord => Some(steps::DUPLICATE_RECORD),
                Action::DeleteRecord => Some(steps::DELETE_RECORD),
                Action::ImportRecords if transfer => Some(steps::IMPORT_RECORDS),
                Action::ExportRecords if transfer => Some(steps::EXPORT_RECORDS),
                Action::SaveRecordsAs(format) if transfer => Some(format.step_id()),
                Action::Step(id, _) => Some(*id),
                _ => None,
            };
            if step.is_some_and(|id| !self.browse_commands().allows(id)) {
                return;
            }
        }
        if let Some(message) = self.layout_close_refusal(&action) {
            self.error = Some(message.into());
            // A new close request must not turn an earlier deferred file
            // close into a standalone window close. Keep the closing scope
            // until its saved or trigger-approved action reaches this check.
            if matches!(action, Action::CloseFile | Action::CloseWindow)
                && (self.script.bypass || !self.close_waits())
            {
                self.closing = self.closing.take().filter(|c| c.file != self.w.file_id);
            }
            return;
        }
        // A window's card closes before it (Claris: closing a card's
        // parent first closes the card); closing the file or quitting
        // goes on to the parent once the card has closed.
        if action == Action::CloseWindow && self.w.session.is_some() {
            if let Some(card) = self.card_of(self.w.id) {
                let closing = self
                    .closing
                    .as_ref()
                    .filter(|closing| closing.file == self.w.file_id);
                // The parent's close triggers let the parent go, not the
                // card: the card's own run, and may stop its close, unless
                // the close runs none (`Closing::quiet`).
                if !closing.is_some_and(|closing| closing.quiet) {
                    self.script.bypass = false;
                }
                // A card a close trigger opened stops File > Close and
                // Quit, as any window opened since they began does
                // (`Closing`).
                let opened_since = closing.is_some_and(|closing| !closing.windows.contains(&card));
                if opened_since {
                    self.closing = None;
                } else {
                    self.with_window(card, |app| app.apply(ctx, Action::CloseWindow));
                }
                return;
            }
        }
        if self.w.connection_lost.is_some() && !action.works_offline() {
            return;
        }
        if action == Action::ExportRecords && !(self.can_export_records() && self.exports()) {
            return;
        }
        // Keep a canvas drag (including a layout width or part handle)
        // intact rather than interleave it with a separate draft edit.
        if matches!(
            action,
            Action::NudgeLayoutObjects(_)
                | Action::DeleteLayoutObject
                | Action::Arrange(_)
                | Action::EditLayoutDraft(_)
        ) && ctx.dragged_id().is_some()
        {
            return;
        }
        // Printing the account's set denies does nothing either.
        if matches!(action, Action::Step(42 | 43, _)) && !self.prints() {
            return;
        }
        if let Action::SaveRecordsAs(format) = action {
            if !self.can_save_records(format) {
                return;
            }
        }
        if action == Action::ImportRecords && !self.can_import_records() {
            return;
        }
        // A disabled design command reached by its shortcut does nothing.
        if Self::changes_design(&action) && !self.design_allowed() {
            return;
        }
        // Nor does a menu command the account's Editing only or Minimum
        // menus leave out, reached by its shortcut or a toolbar.
        if !self.full_menus() && Self::menu_command(self.menu_commands(), &action) {
            return;
        }
        // Nor does a layout the account may not see (the menu leaves it out).
        if let Action::SelectLayout(id) = action {
            if self.w.session.as_ref().is_some_and(|s| !s.shows_layout(id)) {
                return;
            }
        }
        // Another layout, or another mode, would drop the layout's unsaved
        // changes: the user saves or reverts them first (OpenMaker's
        // choice; FileMaker Pro asks whether to save).
        let leaves_layout = match &action {
            Action::SelectLayout(id) => self.w.session.as_ref().and_then(|s| s.layout) != Some(*id),
            Action::SetMode(mode) => *mode != Mode::Layout,
            _ => false,
        };
        if leaves_layout && self.w.mode == Mode::Layout && self.w.layout_workspace.has_changes() {
            self.error = Some(LAYOUT_UNSAVED.into());
            return;
        }
        // Before any trigger: nothing may save or script the held edits.
        if !action.works_while_held() && self.recovery_holds() {
            self.error = Some(recovery::HELD.into());
            self.closing = None;
            return;
        }
        // A window whose save may be partly applied saves nothing until it
        // is settled, its bar says how (#1006): a save asked for does
        // nothing, and an action that saves the record first is refused
        // with the bar's reason, before any trigger.
        if (self.w.unsettled.is_some() || self.w.unrecreated.is_some())
            && self.w.connection_lost.is_none()
        {
            if action == Action::CommitRecord {
                return;
            }
            if let (true, true) = self.saves_first(&action) {
                self.error = Some(
                    if self.w.unrecreated.is_some() {
                        recovery::UNRECREATED
                    } else {
                        recovery::UNSETTLED
                    }
                    .into(),
                );
                self.closing = None;
                return;
            }
        }
        // The action's pre-event triggers already let it go on.
        let approved = self.script.bypass;
        // A manual save leaves the portal after the field exit succeeds,
        // before OnRecordCommit (script-runtime.md 13.24). A navigation
        // saving first or a resumed trigger can have its own row.
        if action == Action::CommitRecord
            && !approved
            && self.w.deferred_action.is_none()
            && !self.w.document.pending
        {
            self.w.portal = None;
            self.w.document.portal_focus = None;
        }
        if self.hold_for_trigger(ctx, &action) {
            return;
        }
        let (navigate, modified) = self.saves_first(&action);
        // On a lost connection the edits cannot be saved; the banner says
        // closing discards them.
        if navigate && modified && self.w.connection_lost.is_none() {
            // A move without its own triggers (such as Refresh) must not
            // attach itself to another command's pending save or revert.
            if self.w.after_layout.is_some() {
                // A trigger can take over a close and bypass its triggers.
                if action.is_close_window() {
                    self.cancel_close(self.scoped_close_action(action).close_id());
                }
                return;
            }
            // A navigation's OnRecordCommit ran with its other pre-event
            // triggers: the save it leads to does not run it again.
            self.script.bypass = approved && Self::commits_first(&action);
            // A portal click finds its row again after the save.
            self.w.deferred_action = Some(self.scoped_close_action(action.held()));
            self.apply(ctx, Action::CommitRecord);
            self.script.bypass = false;
            return;
        }
        match action {
            Action::MenuFieldExit(_)
            | Action::FieldMenuStep(..)
            | Action::ContinueCloseWindow(_)
            | Action::ContinueCloseCommit(_) => {
                unreachable!("resolved before dispatch")
            }
            #[cfg(target_os = "macos")]
            Action::NativeEditField(..) => unreachable!("delivered before drawing the field"),
            Action::ShowSettings => {
                if self.settings.is_none() {
                    self.settings = Some(crate::settings::SettingsDialog::new());
                }
            }
            Action::ManageLicense => {
                if self.client_license
                    && self.status == ConnectStatus::Idle
                    && self.license_dialog.is_none()
                {
                    self.license_dialog = Some(LicenseDialog::default());
                    self.license_request(ctx, LicenseOperation::Status);
                }
            }
            Action::NewRecord | Action::DuplicateRecord => {
                if self.w.document.pending || !self.w.record_capabilities.create {
                    return;
                }
                if self.w.session.as_ref().and_then(|s| s.layout).is_none() {
                    return;
                }
                // The New Record and Duplicate Record steps' operation: the
                // record is held in the window's record session until it is
                // committed, and Revert releases it (#892).
                let step = match action {
                    Action::DuplicateRecord => steps::DUPLICATE_RECORD,
                    _ => steps::NEW_RECORD,
                };
                self.run_new_record_step(ctx, step);
            }
            Action::CommitRecord => {
                if self.w.document.pending {
                    return;
                }
                self.sync_related_edits();
                if self.script_edits().is_some() {
                    // Scripts left changes on the record, or the user
                    // edited its related records: they are committed with
                    // the user's own changes, together.
                    self.save_on_worker(ctx, Start::Commit);
                    return;
                }
                // Nothing left to save (an approving OnRecordCommit
                // reverted it, say): what the save was for goes on, a
                // close too.
                let nothing = self
                    .w
                    .session
                    .as_ref()
                    .is_none_or(|session| self.w.document.changes(session).is_empty());
                if nothing {
                    if let Some(action) = self.w.deferred_action.take() {
                        self.resume_saved_action(ctx, action);
                    }
                    return;
                }
                if !self.w.record_capabilities.update {
                    return;
                }
                let Some(session) = &self.w.session else {
                    return;
                };
                let values = self.w.document.changes(session);
                if values.is_empty() {
                    return;
                }
                let Some((_, record)) = session.current_record() else {
                    return;
                };
                let (layout_id, record_id) = (session.layout.unwrap_or_default(), record.id);
                self.w.globals_only = self.only_globals(&values);
                self.w.document.pending = true;
                self.w.in_flight = Some(recovery::Write::Update {
                    layout: layout_id,
                    record: record_id,
                });
                self.request(
                    ctx,
                    Request::UpdateRecord {
                        layout_id,
                        record_id,
                        values,
                    },
                );
            }
            Action::RevertRecord => {
                if self.w.document.pending {
                    return;
                }
                if let Some(session) = &self.w.session {
                    self.w.document.revert(session);
                }
                self.release_current_record(ctx);
                self.w.deferred_action = None;
                self.w.document.cancel_pending_focus();
                if self.script_edits().is_some() {
                    // What scripts left on the record goes too.
                    self.save_on_worker(ctx, Start::Revert);
                    return;
                }
                let key = self.w.session.as_mut().and_then(Session::refresh);
                self.request_page(ctx, key);
            }
            Action::DeleteRecord => {
                let Some(target) = self.delete_target() else {
                    return;
                };
                if !self.delete_enabled() {
                    return;
                }
                // With a portal row selected, Delete Record deletes its
                // record, when the portal allows it (layout-model.md 5.3.2).
                if let Some(row) = self.selected_portal_row() {
                    self.w.delete_portal_row = Some(row);
                } else {
                    self.w.delete_record = Some(target);
                }
            }
            Action::CancelDeletePortalRow => self.w.delete_portal_row = None,
            Action::ConfirmDeletePortalRow => {
                if let Some(row) = self.w.delete_portal_row.take() {
                    self.delete_portal_row(row);
                }
            }
            Action::CancelDeleteRecord => self.w.delete_record = None,
            Action::ConfirmDeleteRecord => {
                let asked = self.w.delete_record.take();
                if self.w.document.pending || !self.w.record_capabilities.delete {
                    return;
                }
                let Some((layout_id, record_id)) = self.delete_target() else {
                    return;
                };
                // Another record (or layout) than the alert asked about is
                // current now (a command that ran meanwhile): delete nothing.
                if asked != Some((layout_id, record_id)) {
                    return;
                }
                // A new record the window's record session holds is not on
                // the host: the window's own Delete Record releases it
                // (#892). An existing record whose editing took its lock is
                // deleted by the same step, which lets the lock go first.
                if self.uncommitted().is_some_and(|open| open.session) {
                    self.run_step(
                        ctx,
                        steps::DELETE_RECORD,
                        om_data::scripts::flag::NO_INTERACT,
                    );
                    return;
                }
                self.w.document.pending = true;
                self.w.in_flight = Some(recovery::Write::Delete {
                    layout: layout_id,
                    record: record_id,
                });
                self.request(
                    ctx,
                    Request::DeleteRecord {
                        layout_id,
                        record_id,
                    },
                );
            }
            Action::RunButton {
                object_id,
                record_index,
                portal: None,
            } => {
                self.run_button(ctx, object_id, record_index, None);
            }
            Action::RunButton {
                object_id,
                record_index,
                portal: Some(click),
            } => self.portal_button(ctx, object_id, record_index, click),
            Action::ActivatePortalRow {
                object_id,
                record_index,
                click,
            } => self.activate_portal_row(ctx, object_id, record_index, click),
            Action::RunScript(id) => self.start_script(ctx, Start::Script { id }),
            Action::ExportRecords => self.run_step(ctx, steps::EXPORT_RECORDS, 0),
            Action::SaveRecordsAs(format) => {
                self.run_command(ctx, SaveRecords::interactive(format).step())
            }
            Action::ImportRecords => self.run_step(ctx, steps::IMPORT_RECORDS, 0),
            Action::Step(id, flags) => self.run_step(ctx, id, flags),
            Action::EditField(command) => self.edit_field(ctx, command),
            Action::QuickFind(text) => self.quick_find(ctx, text),
            Action::ScriptWorkspace => {
                let file = self.w.file_id;
                if self.w.session.is_some()
                    && !self.workspace.as_ref().is_some_and(|w| w.owns(file))
                {
                    // Another file's workspace goes: one shows at a time.
                    self.workspace_followups.clear();
                    self.workspace = Some(
                        crate::script_workspace::ScriptWorkspace::new(self.window_title())
                            .owned_by(file),
                    );
                    self.request_workspace(ctx, |workspace| Request::Scripts {
                        workspace: Some(workspace),
                    });
                }
            }
            Action::DismissScriptWorkspace => self.workspace = None,
            Action::ReadScripts => {
                if self.w.session.is_some() && self.w.scripts_read == windows::ScriptsRead::Unread {
                    self.w.scripts_read = windows::ScriptsRead::Asked;
                    self.request(ctx, Request::Scripts { workspace: None });
                }
            }
            Action::ListFiles((host, port)) => {
                self.listing.forget();
                self.listings += 1;
                let canceled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                self.listing = connect::Listing::Pending {
                    token: self.listings,
                    server: (host.clone(), port),
                    canceled: canceled.clone(),
                };
                // Apart from the open file, if any, and its requests.
                let sent = self.worker.list_files(
                    ctx,
                    self.epoch,
                    self.w.id,
                    self.listings,
                    host.clone(),
                    port,
                    canceled,
                );
                // The page says why, and asks again only when told to.
                if let Err(err) = sent {
                    self.listing = connect::Listing::Listed {
                        server: (host, port),
                        result: Err(om_data::ListingError::new(
                            om_data::ListingFailure::Other,
                            err.message,
                        )),
                    };
                }
            }
            Action::Connect => {
                if self.status != ConnectStatus::Idle || self.w.session.is_some() {
                    return;
                }
                match self.form.connection() {
                    Ok(connection) => {
                        self.error = None;
                        self.epoch += 1;
                        self.status = ConnectStatus::Connecting;
                        self.opening = Some(Opening {
                            target: Target {
                                host: connection.host.clone(),
                                file: connection.file.clone(),
                                local: None,
                            },
                            destination: crate::file_history::SavedFile::Hosted {
                                host: connection.host.clone(),
                                port: connection.port,
                                file: connection.file.clone(),
                            },
                            save_host: None,
                        });
                        self.request(
                            ctx,
                            Request::Open {
                                connection,
                                use_saved_license: self.use_saved_license,
                            },
                        );
                    }
                    Err(message) => self.error = Some(message),
                }
            }
            Action::CloseFile if self.w.session.is_some() => {
                // A Quit under way (a close trigger's Close File, say)
                // stays one.
                let quit = self.closing.as_ref().is_some_and(|closing| closing.quit);
                self.closing = Some(self.closing_front(quit));
                self.apply(ctx, Action::CloseWindow);
            }
            Action::CancelConnect | Action::CloseFile => self.close_file(ctx),
            Action::Reconnect => self.open_reconnect(),
            Action::KeepRecoveredEdits => self.keep_recovered_edits(),
            Action::CheckRecoveredEdits => self.check_recovered_edits(ctx),
            Action::DiscardRecoveredEdits => self.discard_recovered_edits(ctx),
            Action::DismissRecovery => self.dismiss_recovery(),
            Action::CheckUnsettledSave => self.settle_save(ctx, worker::Settle::Check),
            Action::ResumeUnsettledSave => self.settle_save(ctx, worker::Settle::Resume),
            Action::DiscardUnsettledSave => self.settle_save(ctx, worker::Settle::Discard),
            Action::RecreateRecord => self.recreate(ctx, true),
            Action::DiscardNewRecord => self.recreate(ctx, false),
            Action::ShowCreateNew => self.launch(ctx, Launch::CreateNew),
            Action::ShowOpenFile => {
                // Read now: a close of the front file comes first, and the
                // keys may be let go meanwhile.
                let asking = crate::file_panel::asks_for_account(ctx);
                self.launch(ctx, Launch::OpenFile { asking });
            }
            Action::ShowHome(tab) => self.launch(ctx, Launch::Home(tab)),
            Action::ShowHosts => self.launch(ctx, Launch::Hosts),
            Action::OpenNetworkFile(path) => self.launch(ctx, Launch::NetworkFile(path)),
            Action::EditHost(host) => {
                if self.launcher.has_home() && self.can_launch() {
                    self.host_dialog = Some(match host {
                        None => connect::HostDialog::add(),
                        Some(host) => connect::HostDialog::edit(&host),
                    });
                }
            }
            Action::OpenSaved(file) => self.launch(ctx, Launch::Saved(file)),
            Action::EditHistory(change) => self.edit_file_history(change),
            Action::OpenLocal(path) => self.open_chosen(ctx, path, false),
            Action::CloseWindow => {
                if self.w.session.is_none() {
                    self.closing = None;
                } else if !self.windows.iter().any(|d| d.file_id == self.w.file_id) {
                    // The file's last window: the file closes. Another
                    // file's close under way goes on.
                    let file = self.w.file_id;
                    let closing = self.closing.take();
                    let quit = closing
                        .as_ref()
                        .is_some_and(|closing| closing.file == file && closing.quit);
                    self.close_file(ctx);
                    self.closing = closing.filter(|closing| closing.file != file);
                    if quit {
                        self.quit_next(ctx);
                    }
                } else {
                    let (id, file) = (self.w.id, self.w.file_id);
                    let returns = self.w.style.parent().is_some();
                    if let Some((window, request)) = self.w.found_set_to_keep() {
                        if let Err(err) = self.worker.send(ctx, self.epoch, window, request) {
                            self.fail(&err);
                        }
                    }
                    self.remove_window(self.w.id);
                    if returns {
                        // A card or dialog returns to its parent or opener.
                        let viewport = self.viewport_of(self.w.id);
                        ctx.send_viewport_cmd_to(viewport, ViewportCommand::Focus);
                    }
                    if self
                        .closing
                        .as_ref()
                        .is_some_and(|closing| closing.file == file)
                    {
                        self.close_next(ctx, id);
                    }
                }
            }
            Action::SelectLayout(layout_id) => {
                self.w.document.cancel_pending_focus();
                if self.w.session.as_ref().and_then(|session| session.layout) != Some(layout_id) {
                    self.w.layout_workspace.clear_history();
                }
                // The layout gone to shows the view it last had in this
                // window, at once, or the one its definition stores once it
                // loads (#805). The layout left already has its entry, if
                // it was ever shown: until then the window's view is the
                // previous layout's and is not recorded for it.
                let schema = self.w.calcs.schema().map(AsRef::as_ref);
                // Another table's found set is unknown until its page
                // tells it, not the table left's (Show All, Unsort).
                if self.w.session.as_ref().is_some_and(|session| {
                    session.layout != Some(layout_id) && !session.shares_table(layout_id, schema)
                }) {
                    self.w.found_set = None;
                }
                let key = self
                    .w
                    .session
                    .as_mut()
                    .map(|session| session.select_layout_with_schema(layout_id, schema));
                if let Some(view) = self.w.views.get(&layout_id) {
                    self.w.view = *view;
                }
                self.request_layout(ctx, key);
                self.after_action(ctx, &action);
            }
            Action::GoToPage(index) => {
                if self.w.mode == Mode::Preview {
                    if let Some(session) = &mut self.w.session {
                        session.go_to_preview(index);
                    }
                    ctx.request_repaint();
                }
            }
            Action::GoToRecord(index) | Action::GoToRecordInField(index, _) => {
                let moved = self.w.session.as_ref().is_some_and(|s| s.current != index);
                let key = self
                    .w
                    .session
                    .as_mut()
                    .and_then(|session| session.go_to(index));
                self.request_page(ctx, key);
                if moved {
                    if let Action::GoToRecordInField(_, field) = &action {
                        self.w.document.focus = Some(field.clone());
                    }
                    self.after_action(ctx, &action);
                }
            }
            Action::LoadRecordRange(index) => {
                if self.error.is_some() {
                    return;
                }
                let key = self
                    .w
                    .session
                    .as_mut()
                    .and_then(|session| session.request_range(index));
                self.request_page(ctx, key);
            }
            Action::Refresh => {
                let key = self.w.session.as_mut().and_then(Session::refresh);
                self.request_page(ctx, key);
            }
            Action::SetView(view) => {
                if self
                    .w
                    .session
                    .as_ref()
                    .is_some_and(|session| session.view_enabled(view))
                    && view != self.w.view
                {
                    self.w.view = view;
                    self.w.remember_view();
                    self.after_action(ctx, &action);
                }
            }
            Action::ZoomIn | Action::ZoomOut | Action::ActualSize => {
                if self.zooms() {
                    match action {
                        Action::ZoomIn => self.w.document.zoom.zoom_in(),
                        Action::ZoomOut => self.w.document.zoom.zoom_out(),
                        Action::ActualSize => self.w.document.zoom.actual_size(),
                        _ => unreachable!(),
                    }
                    ctx.request_repaint();
                }
            }
            Action::SetMode(mode) => {
                if self.w.session.is_some() && mode != self.w.mode {
                    self.w.layout_workspace.clear_history();
                    if self.w.mode == Mode::Layout {
                        self.w.layout_workspace.dismiss_deselected_popovers();
                    }
                    self.w.document.cancel_pending_focus();
                    if mode == Mode::Preview {
                        if let Some(session) = &mut self.w.session {
                            session.preview_page = 0;
                        }
                    }
                    if self.w.mode == Mode::Find {
                        // Get ( RequestCount ) keeps the requests.
                        self.w.requests = self.w.find.requests.len() as u64;
                    }
                    if mode == Mode::Find {
                        // Find mode starts from one blank request.
                        self.w.find = FindState::default();
                    }
                    self.w.mode = mode;
                    // Get ( WindowMode ) changed.
                    self.w.calcs.forget_results();
                    self.after_action(ctx, &action);
                }
            }
            Action::NewRequest => self.w.find.add(FindRequest::default()),
            Action::DuplicateRequest => self.w.find.add(self.w.find.current().clone()),
            Action::DeleteRequest => self.w.find.delete(),
            Action::GoToRequest(index) => self.w.find.go_to(index),
            Action::SetOmit(omit) => self.w.find.set_omit(omit),
            Action::InsertOperator(operator) => self.w.find.insert_operator(operator),
            Action::PerformFind => self.run_step(ctx, steps::PERFORM_FIND, 0),
            Action::SelectTool(tool) => {
                self.w.layout_workspace.clear_selection();
                self.w.tool = tool;
                self.w.layout_workspace.field_tool_locked = false;
            }
            Action::LockFieldTool => {
                self.w.layout_workspace.clear_selection();
                self.w.tool = LayoutTool::Field;
                self.w.layout_workspace.field_tool_locked = true;
            }
            Action::ToggleInspector => self.w.inspector = !self.w.inspector,
            Action::ToggleObjects => self.w.objects = !self.w.objects,
            Action::ManageLayouts => {
                if self.w.session.is_some() {
                    self.manage_layouts = Some(ManageLayouts::default());
                }
            }
            Action::DismissManageLayouts => self.manage_layouts = None,

            // Setup would use the layout as it was before the save.
            Action::LayoutSetup | Action::PartSetup | Action::InsertPart(_)
                if self.w.layout_workspace.edits_held() =>
            {
                self.error = Some(
                    "This layout's last change is still being saved; try again when it is.".into(),
                );
            }
            // A field drawn with the Field tool and not saved would be
            // dropped when the new layout opens: the user saves or reverts
            // it first (OpenMaker's choice; FileMaker Pro asks whether to
            // save the layout).
            // As for New Layout/Report: the copy opens, which would drop the
            // layout's unsaved changes.
            Action::NewLayout
            | Action::DuplicateLayout(_)
            | Action::DeleteLayout(_)
            | Action::LayoutSetup
            | Action::PartSetup
            | Action::InsertPart(_)
                if self.w.layout_workspace.has_changes() =>
            {
                self.error = Some(LAYOUT_UNSAVED.into());
            }
            Action::NewLayout => {
                if let Some(session) = &self.w.session {
                    self.new_layout = Some(NewLayout::new(
                        self.w.file_id,
                        crate::calc::layout_occurrence(session),
                        session.layout,
                    ));
                }
            }
            Action::OpenNewLayout(id) => {
                self.w.layout_mode_for = Some(id);
                self.apply(ctx, Action::SelectLayout(id));
            }
            Action::CreateLayout(request) => self.request(ctx, Request::CreateLayout(request)),
            Action::DuplicateLayout(layout) => self.request(ctx, Request::DuplicateLayout(layout)),
            Action::DeleteLayout(layout) => match self.delete_layout_refusal(layout) {
                Some(refusal) => self.error = Some(refusal),
                None => self.w.delete_layout = Some(layout),
            },
            Action::CancelDeleteLayout => self.w.delete_layout = None,
            Action::LayoutSetup => self.open_layout_setup(),
            Action::PartSetup => self.open_part_setup(),
            Action::InsertField => {
                if self.can_insert_field() {
                    if let Some(session) = &self.w.session {
                        self.w.layout_workspace.insert_field(session);
                    }
                }
            }
            Action::InsertPart(at) => {
                // Not over a Part Setup already open, whose request may be
                // with the host.
                if self.w.mode != Mode::Layout
                    || !self.design_allowed()
                    || self.part_setup.is_some()
                {
                    return;
                }
                self.open_part_setup();
                if let Some(dialog) = self.part_setup.take() {
                    match dialog.creating_alone(at) {
                        Ok(dialog) => self.part_setup = Some(dialog),
                        Err(refusal) => self.error = Some(refusal.into()),
                    }
                }
            }
            Action::SetPartOptions(change) => self.send_parts(ctx, PartsSent::Options(change)),
            Action::SetUpLayout(change) => self.request(ctx, Request::LayoutSetup(change)),
            Action::ConfirmDeleteLayout => {
                if let Some(layout) = self.w.delete_layout.take() {
                    // Another window may have been edited while the alert
                    // was open.
                    if let Some(refusal) = self.delete_layout_refusal(layout) {
                        self.error = Some(refusal);
                        return;
                    }
                    // The window then shows the layout after it in the
                    // list (the one before, for the last), as FileMaker Pro
                    // shows Contact Details after deleting Contact List.
                    self.w.after_delete = self.w.session.as_ref().and_then(|session| {
                        let ids: Vec<u32> = session
                            .layouts
                            .iter()
                            .map(|l| l.id)
                            .filter(|id| session.shows_layout(*id))
                            .collect();
                        let at = ids.iter().position(|id| *id == layout)?;
                        ids.get(at + 1)
                            .or_else(|| at.checked_sub(1).and_then(|before| ids.get(before)))
                            .copied()
                    });
                    self.request(ctx, Request::DeleteLayout(layout));
                }
            }
            Action::SaveLayout => {
                if !self.w.layout_workspace.edits_held() && self.w.layout_workspace.has_changes() {
                    self.save_layout(ctx);
                }
            }
            Action::EditLayoutDraft(edit) => {
                if self.layout_history_has_focus(ctx)
                    && self.w.session.as_ref().is_some_and(|session| {
                        self.w.layout_workspace.edit_draft(ctx, session, edit)
                    })
                {
                    ctx.request_repaint();
                }
            }
            // The field Save Layout sent stays until the host answers.
            Action::RevertLayout if !self.w.layout_workspace.edits_held() => {
                self.w.layout_workspace.revert();
            }
            Action::RevertLayout => {}
            Action::SelectAllLayoutObjects => {
                if let Some(filter) = self
                    .w
                    .tool
                    .select_all_filter()
                    .filter(|_| self.can_select_all_layout_objects(ctx))
                {
                    let session = self.w.session.as_ref().expect("checked layout");
                    self.w.layout_workspace.select_all(session, filter);
                    self.w.tool = LayoutTool::Selection;
                    self.w.layout_workspace.field_tool_locked = false;
                    ctx.request_repaint();
                }
            }
            Action::SelectSameLayoutObjects => {
                if self.can_select_same_layout_objects(ctx) {
                    let session = self.w.session.as_ref().expect("checked layout");
                    self.w.layout_workspace.select_same(session);
                    ctx.request_repaint();
                }
            }
            Action::NudgeLayoutObjects(delta) => {
                if self.layout_selection_session(ctx).is_some() {
                    let session = self.w.session.as_ref().expect("checked layout");
                    self.w.layout_workspace.nudge_selection(session, delta);
                    ctx.request_repaint();
                }
            }
            Action::DeleteLayoutObject if self.w.mode == Mode::Layout => {
                let Some(session) = &self.w.session else {
                    return;
                };
                let workspace = &mut self.w.layout_workspace;
                if !workspace.edits_held()
                    && !workspace.delete_selected(session)
                    && workspace.selection_count(session) > 0
                {
                    self.error = Some(
                        "OpenMaker cannot delete every selected object. Nothing was deleted. It deletes fields showing \
                         one repetition, text, shapes, lines and buttons (not popover buttons) that hold no other \
                         objects, are not inside one, show no image from the file's library \
                         and are not a field's label."
                            .into(),
                    );
                }
            }
            Action::DeleteLayoutObject => {}
            Action::Arrange(arrangement) => {
                if self.w.mode == Mode::Layout
                    && self.design_allowed()
                    && !self.w.layout_workspace.edits_held()
                {
                    let Some(session) = self.w.session.as_ref() else {
                        return;
                    };
                    if let Err(refusal) = self.w.layout_workspace.arrange(session, arrangement) {
                        self.error = Some(refusal.to_string());
                    }
                }
            }
            Action::ChangePassword => {
                let local = self
                    .w
                    .session
                    .as_ref()
                    .and_then(|session| session.target.local.clone());
                if let Some(path) = local {
                    self.own_password = Some((
                        self.w.id,
                        self.w.file_id,
                        crate::open_file::ChangePasswordDialog::own(
                            path,
                            self.w.calcs.account.clone(),
                        ),
                    ));
                }
            }
            Action::ManageDatabase => {
                if let Some(session) = &self.w.session {
                    self.database = Some(crate::database::ManageDatabase::new(
                        session.target.file.clone(),
                    ));
                    self.request(ctx, Request::BeginSchemaEdit);
                }
            }
            Action::DismissDatabase => self.database = None,
            Action::ManageSecurity => {
                if let Some(session) = &self.w.session {
                    self.security = Some(crate::security::ManageSecurity::new(
                        self.w.file_id,
                        session.target.file.clone(),
                    ));
                    self.request_security_catalog(ctx);
                }
            }
            Action::DismissSecurity => self.security = None,
            Action::ManageValueLists => {
                if let Some(session) = &self.w.session {
                    self.value_lists = Some(crate::value_lists::ManageValueLists::new(
                        self.w.file_id,
                        session.target.file.clone(),
                    ));
                    self.request_value_lists(ctx);
                }
            }
            Action::DismissValueLists => self.value_lists = None,
            Action::ToggleToolbar => {
                if self.toolbar_toggle_available() {
                    let was_shown = self.w.show_toolbar;
                    self.w.show_toolbar = !was_shown;
                    if self.w.style == crate::scripting::WindowStyle::Document
                        && self.w.mode == Mode::Browse
                        && self.mobile.is_none()
                        && !self.w.hidden
                    {
                        if let Some(command) = self.w.placement.as_mut().and_then(|placement| {
                            placement.resize_for_toolbar(was_shown, self.w.show_toolbar)
                        }) {
                            self.w.fit = None;
                            ctx.send_viewport_cmd_to(self.viewport_of(self.w.id), command);
                        }
                    }
                }
            }
            Action::ToggleFormattingBar => {
                if self.w.formatting_allowed {
                    self.w.show_formatting = !self.w.show_formatting;
                }
            }
            Action::RefuseTyping(refusal) => {
                self.error = Some(refusal.message().into());
                let record =
                    self.w.session.as_ref().and_then(|session| {
                        Some((session.layout?, session.current_record()?.1.id))
                    });
                self.w.document.hold_focus(record);
            }
            Action::ClickEmptyField(layout) => {
                if self.w.mode == Mode::Browse
                    && self.w.view == ViewMode::Form
                    && self.w.connection_lost.is_none()
                {
                    if let Some(message) = self
                        .w
                        .session
                        .as_ref()
                        .filter(|session| session.layout.map(u64::from) == Some(layout))
                        .and_then(Session::empty_field_alert)
                    {
                        self.error = Some(message.into());
                    }
                }
            }
            Action::RefuseChoice(error) => self.error = Some(error.message()),
            Action::EditValueList(list) => self.request(ctx, Request::CustomValueList(list)),
            Action::SetValueListValues(change) => {
                self.request(ctx, Request::SetValueListValues(change));
            }
            Action::DiscardEntryCandidates => {
                self.w.document.discard_failed_edits();
                self.error = None;
                self.w.document.release_focus();
                // Entry is refused for a record another client changed since
                // the window read it (306) or holds (301): the page is read
                // again, so that a new entry starts from the host's copy.
                // Without a connection the reconnect reads it.
                if self.w.connection_lost.is_none() {
                    let key = self.w.session.as_mut().and_then(Session::refresh);
                    self.request_page(ctx, key);
                }
            }
            Action::DiscardHiddenEdit(target) => self.discard_hidden_edit(ctx, target),
            Action::DismissAlert => {
                self.script.discard_offer = None;
                if self.waiting_alerts.front() == self.error.as_ref() {
                    self.waiting_alerts.pop_front();
                }
                self.error = None;
                self.w.document.release_focus();
            }
            Action::CloseDisconnectedFile(file) => {
                self.forced_alert = None;
                // Every window of the file at once, wherever it is: the
                // other files' windows, the front one included, stay.
                let window = self
                    .docs()
                    .find(|doc| doc.file_id == file)
                    .map(|doc| doc.id);
                if let Some(window) = window {
                    // `close_file` resets the close and the open under
                    // way: another file's close stays, wherever its file
                    // is, and so does an open while this file was not in
                    // front.
                    let front = self.front_doc().file_id;
                    let (closing, opening, status) =
                        (self.closing.clone(), self.opening.clone(), self.status);
                    self.with_window(window, |app| app.close_file(ctx));
                    self.closing = closing.filter(|closing| closing.file != file);
                    if front != file {
                        (self.opening, self.status) = (opening, status);
                    }
                }
            }
            Action::DismissHostMessage => {
                self.host_messages.pop_front();
                self.host_message_since = None;
            }
            Action::SelectWindow(id) => {
                // A window behind an open dialog cannot come forward; a
                // window with a card comes forward with its card in front.
                if let Some(dialog) = self.blocking_dialog(id) {
                    ctx.send_viewport_cmd_to(self.viewport_of(dialog), ViewportCommand::Focus);
                    return;
                }
                if self.script.busy() || self.presentation.is_some() {
                    self.presentation = Some(windows::Presentation::User);
                }
                let id = *self.card_chain(id).last().expect("one window");
                // Another file's window waits while the front file's modal
                // Manage dialog is open (`switch_blocked`): the front
                // window, which shows it, keeps the focus.
                let id = if self.show_window(ctx, id) {
                    id
                } else {
                    self.front_doc().id
                };
                ctx.send_viewport_cmd_to(self.viewport_of(id), ViewportCommand::Focus);
            }
            Action::Minimize => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
            Action::Quit => {
                self.launch_after_close = None;
                let waits = self.close_waits();
                if let Some(closing) = self.closing.as_mut().filter(|_| waits) {
                    // A close waiting on its triggers or a save becomes a
                    // Quit: a veto or refused save still stops it. One left
                    // with nothing to wait for is over, and Quit begins.
                    closing.quit = true;
                } else if self.quit_after_script_close() {
                    // A script's Close File closes first, when the script
                    // has ended.
                } else if !self.script.busy() {
                    self.quit_next(ctx);
                }
                // A running script owns the windows: Quit waits for it,
                // as the root close box does (Esc or Cmd-period stops it).
            }
        }
    }

    /// Quit once the provider has handled the files' Closes: at most
    /// [`QUIT_WAIT`] after asking, so a stalled provider does not keep the
    /// app open.
    fn quit_after_closes(&mut self, ctx: &egui::Context) {
        self.quit_waiting
            .get_or_insert_with(std::time::Instant::now);
        self.quit_after_closes_done(ctx);
    }

    fn quit_after_closes_done(&mut self, ctx: &egui::Context) {
        let Some(since) = self.quit_waiting else {
            return;
        };
        if self.worker.closes_pending() && since.elapsed() < QUIT_WAIT {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            return;
        }
        self.quit_waiting = None;
        self.quit_ready = true;
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, ViewportCommand::Close);
    }

    /// The file closes (or the connection attempt stops): its windows
    /// go, and the next file starts from a fresh window (its title, bars,
    /// zoom, view and `Get ( WindowUUID )` included).
    fn close_file(&mut self, ctx: &egui::Context) {
        let was_busy = self.w.session.is_some() || self.status == ConnectStatus::Connecting;
        let file = self.w.file_id;
        let closes_front = self.front_doc().file_id == file;
        self.parked_workspaces.remove(&file);
        // Each of the file's windows keeps its found set in a local file,
        // the front one last (file-metadata.md 11), before it closes.
        let others: Vec<&windows::Doc> =
            self.windows.iter().filter(|d| d.file_id == file).collect();
        let keeps: Vec<_> = others
            .into_iter()
            .chain(std::iter::once(&self.w))
            .filter_map(windows::Doc::found_set_to_keep)
            .collect();
        for (window, request) in keeps {
            if let Err(err) = self.worker.send(ctx, self.epoch, window, request) {
                self.fail(&err);
            }
        }
        // Their calculation reads stop with them (#987).
        self.w.calcs.cancel_reads();
        for doc in self.windows.iter().filter(|d| d.file_id == file) {
            doc.calcs.cancel_reads();
        }
        let preserve_script =
            self.script.running && self.script.owner_file.is_some_and(|owner| owner != file);
        let window = self.w.id;
        self.forget_reconnect(file);
        self.closed_windows.insert(window);
        self.closed_windows.extend(
            self.windows
                .iter()
                .filter(|d| d.file_id == file)
                .map(|d| d.id),
        );
        // Quit can close a hidden file behind Home. Drop the placeholder
        // too so the last close leaves a fresh first window for a new file.
        self.windows
            .retain(|d| d.file_id != file && d.id != windows::HOME);
        let remaining = self
            .front_before_swap
            .and_then(|id| self.windows.iter().position(|d| d.id == id))
            .or_else(|| self.windows.iter().rposition(|d| !d.hidden));
        self.w = if let Some(i) = remaining {
            self.windows.remove(i)
        } else if self.windows.is_empty() {
            windows::Doc::new(windows::FIRST)
        } else {
            // The first file (0) and its first window (1) can both be
            // hidden. Home must neither answer Show Window for them nor
            // count as another window of that file when Quit closes it.
            let mut home = windows::Doc::new(windows::HOME);
            home.file_id = u64::MAX;
            home
        };
        self.opening = None;
        self.status = ConnectStatus::Idle;
        if self.w.session.is_none() {
            self.local_read_only = None;
        }
        if closes_front {
            self.manage_layouts = None;
            self.new_layout = None;
            self.layout_setup = None;
            self.value_list_edit = None;
            self.part_setup = None;
            self.database = None;
            self.security = None;
            self.value_lists = None;
            self.workspace = None;
            self.workspace_followups.clear();
            self.unpark_workspace();
        }
        if !preserve_script {
            self.script = scripts::ScriptUi::default();
        }
        self.closing = None;
        if was_busy {
            if self.w.session.is_none() && self.windows.is_empty() {
                self.epoch += 1;
            }
            if let Err(err) = self.worker.send(ctx, self.epoch, window, Request::Close) {
                self.fail(&err);
            }
        }
    }

    /// Ask for the value-list catalog for the open dialog, as a new
    /// request: a reply to any earlier one no longer reaches it.
    fn request_value_lists(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.value_lists.as_mut().filter(|d| d.owns(self.w.file_id)) else {
            return;
        };
        self.value_list_requests += 1;
        let token = self.value_list_requests;
        dialog.requested(token);
        self.request(ctx, Request::ValueLists { token });
    }

    fn request_security_catalog(&mut self, ctx: &egui::Context) {
        let Some(security) = self.security.as_mut().filter(|s| s.owns(self.w.file_id)) else {
            return;
        };
        self.security_requests += 1;
        let token = self.security_requests;
        security.requested(token);
        self.request(ctx, Request::SecurityCatalog { token });
    }

    /// Send the front window's Script Workspace's request, under a token
    /// of its own that the reply names (`ScriptWorkspace::takes`). Nothing
    /// is sent for a workspace of another file.
    fn request_workspace(&mut self, ctx: &egui::Context, request: impl FnOnce(u64) -> Request) {
        let file = self.w.file_id;
        let Some(workspace) = self.workspace.as_mut().filter(|w| w.owns(file)) else {
            return;
        };
        self.workspace_requests += 1;
        let token = self.workspace_requests;
        workspace.requested(token);
        self.request(ctx, request(token));
    }

    /// The Script Workspace whose request `token` this reply, in the front
    /// window's file, answers (`ScriptWorkspace::takes`).
    fn workspace_reply(
        &mut self,
        token: u64,
    ) -> Option<&mut crate::script_workspace::ScriptWorkspace> {
        let file = self.w.file_id;
        let workspace = self.workspace.as_mut()?;
        workspace.takes(file, token).then_some(workspace)
    }

    /// Send an app-wide store operation even when the window's host is gone.
    fn license_request(&mut self, ctx: &egui::Context, operation: LicenseOperation) {
        let Some(dialog) = self
            .license_dialog
            .as_mut()
            .filter(|dialog| !dialog.pending())
        else {
            return;
        };
        self.license_requests += 1;
        let id = self.license_requests;
        let writing = !matches!(operation, LicenseOperation::Status);
        let request = Request::License { id, operation };
        match self.worker.send(ctx, self.epoch, self.w.id, request) {
            Ok(()) => dialog.wait_for(id, writing),
            Err(err) => dialog.error = Some(err.to_string()),
        }
    }

    /// A License dialog answer. The dialog is the app's, not a window's: it
    /// takes the answer whichever window asked, also after that window or
    /// its file closed.
    pub(super) fn license_reply(&mut self, id: u64, result: Result<bool, DataError>) {
        if let Some(dialog) = &mut self.license_dialog {
            dialog.accept(id, result);
        }
    }

    fn request(&mut self, ctx: &egui::Context, request: Request) {
        self.enqueue_request(ctx, request);
    }

    /// Whether the worker accepted the request into its queue.
    fn enqueue_request(&mut self, ctx: &egui::Context, request: Request) -> bool {
        // Nothing more goes to a host whose connection is gone.
        if self.w.connection_lost.is_some() && !matches!(request, Request::Close) {
            return false;
        }
        match self.worker.send(ctx, self.epoch, self.w.id, request) {
            Ok(()) => true,
            Err(err) => {
                self.fail(&err);
                false
            }
        }
    }

    /// Load a newly selected layout: its geometry, then the page `key`.
    /// Requests run in order, so the geometry is in by the time the records
    /// are and Form view does not flash the generic field list first.
    fn request_layout(&mut self, ctx: &egui::Context, key: Option<PageKey>) {
        self.request_layout_with_origin(ctx, key, false);
    }

    /// Returns whether the worker accepted a geometry request.
    fn request_layout_with_origin(
        &mut self,
        ctx: &egui::Context,
        key: Option<PageKey>,
        scripted: bool,
    ) -> bool {
        // Even a reread can change triggers. RenderLayout replies carry
        // only the layout id, so the earlier reply could arrive first.
        if key.is_some() {
            self.resume_after_layout(ctx, None);
        }
        // A layout the account may not see draws `<No Access>` (or the
        // blank opening page) and offers no record commands; it reads its
        // found set's ids and count only, which the toolbar shows, as
        // FileMaker Pro 26.0.3 counts the records Go to Related Record
        // found there (#696).
        let hidden = key.is_some_and(|key| {
            self.w
                .session
                .as_ref()
                .is_some_and(|s| !s.shows_layout(key.layout_id))
        });
        if hidden {
            self.w.record_capabilities = Default::default();
            self.request_page(ctx, key);
            ctx.request_repaint();
            return false;
        }
        if let Some(key) = key {
            // First, so the window is on the record a local file was closed
            // on before the layout's triggers run.
            self.request(
                ctx,
                Request::SavedPosition {
                    layout_id: key.layout_id,
                },
            );
            let shown = std::mem::take(&mut self.w.record_capabilities);
            self.w.shown_capabilities.get_or_insert(shown);
            self.request(
                ctx,
                Request::RecordCapabilities {
                    layout_id: key.layout_id,
                    scripted,
                },
            );
            self.request(
                ctx,
                Request::RenderLayout {
                    layout_id: key.layout_id,
                    scripted,
                },
            );
            let queued = self.enqueue_request(
                ctx,
                Request::LayoutGeometry {
                    layout_id: key.layout_id,
                    refresh: Some(key.revision),
                },
            );
            self.request_page(ctx, Some(key));
            return queued;
        }
        false
    }

    fn request_page(&mut self, ctx: &egui::Context, key: Option<PageKey>) {
        // Through a layout the account may not see, the provider gives the
        // found set's ids and count, no value (#696).
        if let Some(key) = key {
            self.request(ctx, Request::Records(key));
        }
    }

    /// The provider opened `target`'s file as `account`: the window
    /// starts on it, asking first for its calculation schema, then its
    /// layouts. Its script catalog is read when the Scripts menu first
    /// shows it (`windows::ScriptsRead`, #1053).
    fn file_opened(
        &mut self,
        ctx: &egui::Context,
        opening: Opening,
        opened: crate::worker::Opened,
        account: String,
    ) {
        let Opening {
            target,
            destination,
            save_host,
        } = opening;
        if !self.sample_data {
            self.edit_file_history(crate::file_history::Change::Opened(destination.clone()));
        }
        if let Some(host) = save_host {
            self.edit_file_history(crate::file_history::Change::AddHost(host));
        }
        self.home.reset();
        self.closed_windows.clear();
        self.window_files = std::collections::HashMap::from([(windows::FIRST, 0)]);
        self.presentation = None;
        // A new session: its related files are asked about anew (#214).
        self.related_sign_ins.clear();
        self.related_asked.clear();
        self.related_login = None;
        let mut session = Session::new(target, DEFAULT_PAGE_SIZE);
        session.destination = Some(destination);
        self.w.session = Some(session);
        self.w.calcs.reset();
        self.w.calcs.account = account;
        self.w.calcs.host_version = opened.host_version.unwrap_or_default();
        self.w.calcs.privileges = opened.privileges;
        self.script.window_opened = true;
        // The schema first: its document preferences name the layout the
        // window opens on and the file triggers due when it has.
        self.w.scripts = Default::default();
        self.w.scripts_read = windows::ScriptsRead::Unread;
        self.request(ctx, Request::CalcSchema);
        self.request(ctx, Request::Layouts);
    }

    /// The file's calculation schema, first built or built again (its
    /// windows' calculation data starts over), or `grown` as related files
    /// opened on demand (what they read stays: no id changed), with what it
    /// says about the file's related files.
    pub(crate) fn accept_calc_schema(
        &mut self,
        result: Result<Option<std::sync::Arc<om_data::host::CalcSchema>>, DataError>,
        warnings: Vec<String>,
        sign_ins: Vec<om_data::RelatedSignIn>,
        grown: bool,
    ) {
        match result {
            Ok(schema) => {
                // The related files that refused the account wait for
                // a layout that needs them (`raise_related_sign_in`),
                // with no alert: FileMaker Pro asks for an account then
                // and shows `<File Missing>` after Cancel, no warning.
                let file = self.w.file_id;
                let warnings: Vec<String> = warnings
                    .into_iter()
                    .filter(|warning| {
                        !sign_ins
                            .iter()
                            .any(|s| warning.starts_with(&format!("Related file “{}” ", s.file)))
                    })
                    .collect();
                let pending = sign_ins
                    .into_iter()
                    .filter(|s| !self.related_asked.contains(&(file, s.file.clone())))
                    .collect();
                self.related_sign_ins.insert(file, pending);
                // The page setup the file stores (`[2, 87]`), when its
                // common format reads: the file session's paper until one
                // is accepted in it, as the script worker reads it too.
                let stored = crate::page_setup::Settings::stored_paper(schema.as_deref());
                // No schema at all: this file's windows have no
                // calculations, rather than waiting for them.
                for doc in std::iter::once(&mut self.w)
                    .chain(self.windows.iter_mut())
                    .filter(|d| d.file_id == file)
                {
                    match &schema {
                        Some(_) if grown => doc.calcs.grow_schema(schema.clone()),
                        Some(_) => doc.calcs.set_schema(schema.clone()),
                        None => doc.calcs.schema_unavailable(),
                    }
                    if let (Some(stored), Some(session)) = (&stored, doc.session.as_mut()) {
                        if session.paper.is_none() {
                            session.set_paper(stored.clone());
                        }
                    }
                }
                if let Some(report) = self.w.calcs.report_related_files(warnings) {
                    self.error = Some(report);
                }
            }
            Err(error) => {
                let file = self.w.file_id;
                for doc in std::iter::once(&mut self.w)
                    .chain(self.windows.iter_mut())
                    .filter(|d| d.file_id == file)
                {
                    doc.calcs.schema_unavailable();
                }
                if !error.lost {
                    self.error = Some(format!(
                        "Calculations are unavailable for this file: {error}"
                    ));
                }
            }
        }
    }

    /// A draft remains undoable until Save Layout queues its first write.
    fn request_layout_save(&mut self, ctx: &egui::Context, request: Request) {
        if self.enqueue_request(ctx, request) {
            self.w.layout_workspace.clear_history();
            self.w.layout_workspace.saving = true;
        }
    }

    /// Layouts > Save Layout: store the layout's changes with the shared
    /// operations, which plan them as the host does and have the host save
    /// them: the width (`DataProvider::set_layout_width`), moved objects
    /// (`set_layout_object_frames`), deleted ones (`delete_layout_objects`),
    /// field objects' controls, one at a time (`set_field_control`), then
    /// the Field tool's new field (`place_layout_field`, then its control)
    /// or the Button tool's new button (`place_layout_button`), each on the
    /// layout the one before made. Each change stays on the canvas until the
    /// host answers.
    fn save_layout(&mut self, ctx: &egui::Context) {
        if self.w.layout_workspace.saving {
            return;
        }
        // A text being typed is saved with the rest, as Return would keep it.
        self.w.layout_workspace.finish_retyping();
        // The layout's width goes first; moved and resized objects next, in
        // one request; deletions and a new field follow on the layout they
        // made (`objects_framed`).
        if let Some(width) = self.w.layout_workspace.new_width() {
            let (Some(expected), Some(layout)) = (
                width.revision,
                self.w.session.as_ref().and_then(|s| s.layout),
            ) else {
                self.error = Some(
                    "This layout cannot be saved here: the window does not know which version \
                     of it is shown."
                        .into(),
                );
                return;
            };
            self.request_layout_save(
                ctx,
                Request::SetLayoutWidth(om_data::layout_placement::LayoutWidthChange {
                    layout,
                    expected,
                    width: width.width,
                }),
            );
            return;
        }
        let moved = self.w.layout_workspace.moved().clone();
        if !moved.frames.is_empty() {
            let Some(expected) = moved.revision else {
                self.error = Some(
                    "This layout cannot be saved here: the window does not know which version \
                     of it is shown."
                        .into(),
                );
                return;
            };
            let Some(layout) = self.w.session.as_ref().and_then(|s| s.layout) else {
                self.error =
                    Some("The layout has not loaded yet; save it again when it has.".into());
                return;
            };
            self.request_layout_save(
                ctx,
                Request::SetObjectFrames(om_data::layout_objects::LayoutObjectFrames {
                    layout,
                    frames: moved
                        .frames
                        .iter()
                        .map(|(&object, f)| om_data::layout_objects::ObjectFrame {
                            object,
                            frame: om_layout::Rect {
                                top: f.top,
                                left: f.left,
                                bottom: f.bottom,
                                right: f.right,
                                ..om_layout::Rect::default()
                            },
                        })
                        .collect(),
                    expected,
                }),
            );
            return;
        }
        let deleted = self.w.layout_workspace.deleted().clone();
        if !deleted.keys.is_empty() {
            let Some(expected) = deleted.revision else {
                self.error = Some(
                    "This layout cannot be saved here: the window does not know which version \
                     of it is shown."
                        .into(),
                );
                return;
            };
            let Some(layout) = self.w.session.as_ref().and_then(|s| s.layout) else {
                self.error =
                    Some("The layout has not loaded yet; save it again when it has.".into());
                return;
            };
            self.request_layout_save(
                ctx,
                Request::DeleteObjects(om_data::layout_objects::LayoutObjectDeletion {
                    layout,
                    objects: deleted.keys.iter().copied().collect(),
                    expected,
                }),
            );
            return;
        }
        let controls = self.w.layout_workspace.controls().clone();
        if let Some((&object, &(control, value_list))) = controls.objects.iter().next() {
            self.save_layout_control(ctx, (object, control, value_list), controls.revision);
            return;
        }
        let words = self.w.layout_workspace.words().clone();
        if let Some((&object, text)) = words.objects.iter().next() {
            let (Some(expected), Some(layout)) = (
                words.revision,
                self.w.session.as_ref().and_then(|s| s.layout),
            ) else {
                self.error = Some(
                    "This layout cannot be saved here: the window does not know which version \
                     of it is shown."
                        .into(),
                );
                return;
            };
            self.request_layout_save(
                ctx,
                Request::SetLayoutText(om_data::layout_placement::TextChange {
                    layout,
                    expected,
                    object,
                    text: text.clone(),
                }),
            );
            return;
        }
        if let Some(new_button) = self.w.layout_workspace.new_button().cloned() {
            self.save_layout_button(ctx, new_button);
            return;
        }
        if let Some(new_portal) = self.w.layout_workspace.new_portal().cloned() {
            self.save_layout_portal(ctx, new_portal);
            return;
        }
        if let Some(viewer) = self.w.layout_workspace.new_web_viewer().cloned() {
            self.save_layout_web_viewer(ctx, viewer);
            return;
        }
        if let Some(new_text) = self.w.layout_workspace.new_text().cloned() {
            self.save_layout_text(ctx, new_text);
            return;
        }
        let Some(new_field) = self.w.layout_workspace.new_field().cloned() else {
            return;
        };
        let Some(choice) = new_field.field.clone() else {
            self.error =
                Some("Choose the field to place in the Inspector, then save the layout.".into());
            return;
        };
        if (1..=4).contains(&new_field.control) && new_field.value_list.is_none() {
            self.error = Some(format!(
                "Choose the value list {} shows in the Inspector's Values from, then save the \
                 layout.",
                choice.name
            ));
            return;
        }
        // Only a layout whose revision the window read can be edited: the
        // host refuses the placement if the layout changed since.
        let Some(expected) = new_field.revision else {
            self.error = Some(
                "This layout cannot be saved here: the window does not know which version of \
                 it is shown."
                    .into(),
            );
            return;
        };
        let Some((layout, occurrence)) =
            self.w.session.as_ref().and_then(|session| {
                Some((session.layout?, crate::calc::layout_occurrence(session)?))
            })
        else {
            self.error = Some("The layout has not loaded yet; save it again when it has.".into());
            return;
        };
        self.request_layout_save(
            ctx,
            Request::PlaceLayoutField(om_data::layout_placement::LayoutFieldPlacement {
                layout,
                table: choice.table,
                placement: om_data::layout_placement::Placement {
                    occurrence,
                    field: choice.field,
                    frame: new_field.frame(),
                    // Create label: the field's name, left of the field.
                    label: new_field
                        .label
                        .then(|| new_field.label_frame())
                        .flatten()
                        .map(|frame| om_data::layout_placement::Label {
                            text: choice.name.clone(),
                            frame,
                        }),
                },
                expected,
            }),
        );
    }

    /// Save Layout with field object `object`'s new control and value list
    /// (`None`: as stored), at `revision`, the layout's the change was made
    /// on (`DataProvider::set_field_control`). A list control needs a list:
    /// without one nothing is sent.
    fn save_layout_control(
        &mut self,
        ctx: &egui::Context,
        (object, control, value_list): (u64, u32, Option<u64>),
        revision: Option<om_data::layout_placement::Revision>,
    ) {
        let Some(expected) = revision else {
            self.error = Some(
                "This layout cannot be saved here: the window does not know which version of \
                 it is shown."
                    .into(),
            );
            return;
        };
        let Some(session) = self.w.session.as_ref() else {
            return;
        };
        let Some(layout) = session.layout else {
            self.error = Some("The layout has not loaded yet; save it again when it has.".into());
            return;
        };
        // A field just placed by this save is not on the canvas yet.
        // Only consult the stored field when we need its list.
        if (1..=4).contains(&control) && value_list.unwrap_or(0) == 0 {
            let crate::session::RenderState::Loaded(document) = &session.render else {
                self.error =
                    Some("OpenMaker cannot check the field until the layout loads.".into());
                return;
            };
            let Some(field) = document
                .layout
                .objects
                .get(object)
                .and_then(|o| o.field_obj.as_ref())
            else {
                self.error = Some(
                    "This field is no longer on the layout. Its control change cannot be saved. \
                     Revert Layout discards all unsaved layout changes."
                        .into(),
                );
                return;
            };
            if value_list.unwrap_or(field.value_list_key) == 0 {
                self.error = Some(
                    "Choose the value list the field shows in the Inspector's Values from, then \
                     save the layout."
                        .into(),
                );
                return;
            }
        }
        self.request_layout_save(
            ctx,
            Request::SetFieldControl(om_data::layout_objects::FieldControlChange {
                layout,
                expected,
                object,
                control,
                value_list,
            }),
        );
    }

    /// Save Layout with a new text, at the revision of the layout it was
    /// drawn on (`DataProvider::place_layout_text`).
    fn save_layout_text(&mut self, ctx: &egui::Context, text: crate::layout_canvas::NewText) {
        if text.text.trim().is_empty() {
            self.error = Some("Type the text on the layout, then save the layout.".into());
            return;
        }
        let Some(expected) = text.revision else {
            self.error = Some(
                "This layout cannot be saved here: the window does not know which version of \
                 it is shown."
                    .into(),
            );
            return;
        };
        let Some(layout) = self.w.session.as_ref().and_then(|session| session.layout) else {
            self.error = Some("The layout has not loaded yet; save it again when it has.".into());
            return;
        };
        self.request_layout_save(
            ctx,
            Request::PlaceLayoutText(om_data::layout_placement::LayoutTextPlacement {
                layout,
                text: om_data::layout_placement::Label {
                    text: text.text.clone(),
                    frame: text.frame(),
                },
                expected,
            }),
        );
    }

    /// Save Layout with a new button: its label and its action (Perform
    /// Script or a single step), at the revision of the layout it was drawn
    /// on.
    fn save_layout_button(&mut self, ctx: &egui::Context, button: crate::layout_canvas::NewButton) {
        let Some(step) = button.step.as_ref() else {
            self.error =
                Some("Give the button its action in Button Setup, then save the layout.".into());
            return;
        };
        let action = match crate::script_workspace::button_setup::button_action(step) {
            Ok(action) => action,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };
        let Some(expected) = button.revision else {
            self.error = Some(
                "This layout cannot be saved here: the window does not know which version of \
                 it is shown."
                    .into(),
            );
            return;
        };
        let Some(layout) = self.w.session.as_ref().and_then(|session| session.layout) else {
            self.error = Some("The layout has not loaded yet; save it again when it has.".into());
            return;
        };
        self.request_layout_save(
            ctx,
            Request::PlaceLayoutButton(om_data::layout_placement::LayoutButtonPlacement {
                layout,
                placement: om_data::layout_placement::ButtonPlacement {
                    frame: button.frame(),
                    label: button.label.clone(),
                    action,
                },
                expected,
            }),
        );
    }

    /// Save Layout with a new portal: the records, rows and fields Portal
    /// Setup and Add Fields to Portal set, at the revision of the layout it
    /// was drawn on.
    fn save_layout_web_viewer(
        &mut self,
        ctx: &egui::Context,
        viewer: crate::layout_canvas::NewWebViewer,
    ) {
        let Some(setup) = viewer.setup.as_ref() else {
            self.error = Some(
                "Set the web viewer's address in Web Viewer Setup, then save the layout.".into(),
            );
            return;
        };
        let Some(expected) = viewer.revision else {
            self.error = Some(
                "This layout cannot be saved here: the window does not know which version of \
                 it is shown."
                    .into(),
            );
            return;
        };
        let Some(layout) = self.w.session.as_ref().and_then(|session| session.layout) else {
            self.error = Some("The layout has not loaded yet; save it again when it has.".into());
            return;
        };
        self.request_layout_save(
            ctx,
            Request::PlaceLayoutWebViewer(om_data::layout_placement::LayoutWebViewerPlacement {
                layout,
                viewer: om_data::layout_placement::WebViewerPlacement {
                    frame: viewer.frame(),
                    flags: setup.flags,
                    formatted: setup.formatted.clone(),
                    polish: setup.polish.clone(),
                },
                expected,
            }),
        );
    }

    fn save_layout_portal(&mut self, ctx: &egui::Context, portal: crate::layout_canvas::NewPortal) {
        let Some(setup) = portal.setup.as_ref() else {
            self.error = Some(
                "Choose the portal's related records and fields in Portal Setup, then save the \
                 layout."
                    .into(),
            );
            return;
        };
        let Some(expected) = portal.revision else {
            self.error = Some(
                "This layout cannot be saved here: the window does not know which version of \
                 it is shown."
                    .into(),
            );
            return;
        };
        let Some(layout) = self.w.session.as_ref().and_then(|session| session.layout) else {
            self.error = Some("The layout has not loaded yet; save it again when it has.".into());
            return;
        };
        self.request_layout_save(
            ctx,
            Request::PlaceLayoutPortal(om_data::layout_placement::LayoutPortalPlacement {
                layout,
                table: setup.table,
                portal: om_data::layout_placement::PortalPlacement {
                    occurrence: setup.occurrence,
                    frame: portal.frame(),
                    rows: setup.rows,
                    fields: setup.fields.iter().map(|(id, _)| *id).collect(),
                },
                expected,
            }),
        );
    }

    /// A button, text, portal or web viewer stays on the canvas until
    /// the host confirms placement. A conflict means nothing was written.
    /// An uncertain answer must keep the original revision for the host
    /// to recognize a placement it may already have made.
    fn layout_object_placed(&mut self, ctx: &egui::Context, result: Result<(), DataError>) {
        self.w.layout_workspace.saving = false;
        match &result {
            Ok(()) => self.w.layout_workspace.drop_new_object(),
            Err(err) => {
                self.fail(err);
                if !err.lost && err.code == Some(om_data::layout_placement::CONFLICT) {
                    if let Some(layout) = self.w.session.as_ref().and_then(|s| s.layout) {
                        self.w.layout_workspace.placement_refused(layout);
                    }
                    self.error = Some(
                        "The layout changed. Your new object and its settings are kept. \
                         Review its position, then choose Save Layout to place it or Revert Layout \
                         to discard unsaved changes."
                            .into(),
                    );
                } else {
                    self.note_kept_drafts(err);
                }
            }
        }
        if layout_needs_refresh(&result) {
            self.reread_file_layouts(ctx);
        }
    }

    /// Only a successful reply consumes the moves and sends the next
    /// change. A refusal keeps even the deletions not yet sent.
    fn objects_framed(
        &mut self,
        ctx: &egui::Context,
        result: Result<om_data::layout_objects::FramedObjects, DataError>,
    ) {
        self.w.layout_workspace.saving = false;
        let sent = self.w.layout_workspace.moved().revision;
        let refresh = layout_needs_refresh(&result);
        match &result {
            Ok(_) => self.w.layout_workspace.drop_moves(),
            Err(err) => self.object_edit_refused(err, sent),
        }
        if refresh {
            self.reread_file_layouts(ctx);
        }
        if let Ok(framed) = result {
            self.save_next(ctx, framed.changed.then_some((sent, framed.revision)));
        }
    }

    /// The host's answer to Save Layout's width, as [`Self::objects_framed`]:
    /// saved, the moves and the rest follow; refused because the layout
    /// changed, the width is dropped; either way every window of the file
    /// reads the layout again.
    fn width_set(
        &mut self,
        ctx: &egui::Context,
        result: Result<om_data::layout_objects::FramedObjects, DataError>,
    ) {
        self.w.layout_workspace.saving = false;
        let sent = self.w.layout_workspace.new_width().and_then(|w| w.revision);
        let refresh = layout_needs_refresh(&result);
        if refresh {
            self.w.layout_workspace.drop_width();
        }
        if let Err(err) = &result {
            self.fail(err);
        }
        if refresh {
            self.reread_file_layouts(ctx);
        }
        if let Ok(set) = result {
            self.save_next(ctx, set.changed.then_some((sent, set.revision)));
        }
    }

    /// The host's answer to Save Layout's control for the first field object
    /// in [`crate::layout_canvas::ControlChanges`], as
    /// [`Self::objects_framed`]: saved, the next object's control (or the
    /// new object) is sent on the layout as now stored; refused, the control
    /// and text changes are kept (`note_kept_drafts`), and after a 306 every
    /// window of the file reads the layout again.
    fn control_set(
        &mut self,
        ctx: &egui::Context,
        result: Result<om_data::layout_objects::FramedObjects, DataError>,
    ) {
        self.w.layout_workspace.saving = false;
        let controls = self.w.layout_workspace.controls();
        let sent = controls.revision;
        let object = controls.objects.keys().next().copied();
        let refresh = layout_needs_refresh(&result);
        if let (Ok(_), Some(object)) = (&result, object) {
            self.w.layout_workspace.control_sent(object);
        }
        if let Err(err) = &result {
            self.fail(err);
            self.note_kept_drafts(err);
        }
        if refresh {
            self.reread_file_layouts(ctx);
        }
        if let Ok(set) = result {
            self.save_next(ctx, set.changed.then_some((sent, set.revision)));
        }
    }

    /// The host's answer to Save Layout's words for the first text object
    /// in [`crate::layout_canvas::WordChanges`], as [`Self::control_set`]:
    /// saved, the next text's words (or the new object) are sent on the
    /// layout as now stored; refused, the retyped texts are kept, as the
    /// controls are.
    fn words_set(
        &mut self,
        ctx: &egui::Context,
        result: Result<om_data::layout_objects::FramedObjects, DataError>,
    ) {
        self.w.layout_workspace.saving = false;
        let words = self.w.layout_workspace.words();
        let sent = words.revision;
        let object = words.objects.keys().next().copied();
        let refresh = layout_needs_refresh(&result);
        if let (Ok(_), Some(object)) = (&result, object) {
            self.w.layout_workspace.words_sent(object);
        }
        if let Err(err) = &result {
            self.fail(err);
            self.note_kept_drafts(err);
        }
        if refresh {
            self.reread_file_layouts(ctx);
        }
        if let Ok(set) = result {
            self.save_next(ctx, set.changed.then_some((sent, set.revision)));
        }
    }

    /// Deletions stay on the canvas until acknowledged, like moves.
    fn objects_deleted(
        &mut self,
        ctx: &egui::Context,
        result: Result<om_data::layout_objects::DeletedObjects, DataError>,
    ) {
        self.w.layout_workspace.saving = false;
        let sent = self.w.layout_workspace.deleted().revision;
        let refresh = layout_needs_refresh(&result);
        match &result {
            Ok(_) => self.w.layout_workspace.drop_deletions(),
            Err(err) => self.object_edit_refused(err, sent),
        }
        if refresh {
            self.reread_file_layouts(ctx);
        }
        if let Ok(deleted) = result {
            self.save_next(ctx, deleted.changed.then_some((sent, deleted.revision)));
        }
    }

    /// Save Layout's next change, after the host answered one. `applied`:
    /// the host applied it, taking the layout from the revision it was sent
    /// at to the one it reported; the changes still to send that were made
    /// on that first revision now go at the second
    /// (`LayoutWorkspace::rebase`). A change made on another revision (the
    /// layout read again since, after another client's change) keeps its
    /// own, so the host refuses it if the layout changed (306), and so do
    /// all of them when the answer was a repeat (`changed` false).
    fn save_next(
        &mut self,
        ctx: &egui::Context,
        applied: Option<(
            Option<om_data::layout_placement::Revision>,
            om_data::layout_placement::Revision,
        )>,
    ) {
        let workspace = &mut self.w.layout_workspace;
        if let Some((Some(from), to)) = applied {
            workspace.rebase(from, to);
        }
        if workspace.has_changes() {
            self.save_layout(ctx);
        }
    }

    /// Every window of the file reads its layout again. Only windows on
    /// the changed layout must wait to edit it. Track the read we actually
    /// queued, since the host can also return an unchanged revision.
    fn reread_file_layouts(&mut self, ctx: &egui::Context) {
        let file = self.w.file_id;
        let changed = self.w.session.as_ref().and_then(|s| s.layout);
        for id in self.window_ids() {
            self.with_window(id, |app| {
                if app.w.file_id != file {
                    return;
                }
                app.w.document.clear_layout_cache();
                app.w.calcs.data_changed();
                if let Some(key) = app.w.session.as_mut().and_then(Session::refresh) {
                    let queued = app.request_layout_with_origin(ctx, Some(key), false);
                    if queued && Some(key.layout_id) == changed {
                        app.w.layout_workspace.geometry_refresh = Some(key.revision);
                    }
                }
            });
        }
    }

    /// Layout Setup's dialog over the layout the window shows in Layout
    /// mode, with its name, menu inclusion, view flags and revision.
    fn open_layout_setup(&mut self) {
        let Some(session) = &self.w.session else {
            return;
        };
        let geometry = match &session.geometry {
            crate::session::Geometry::Loaded(geometry) => geometry.revision,
            _ => None,
        };
        let (Some(layout), Some(revision), Some(def)) =
            (session.layout, geometry, session.layout_def())
        else {
            self.error = Some("The layout has not loaded yet; try again when it has.".into());
            return;
        };
        let name = session
            .layouts
            .iter()
            .find(|l| l.id == layout)
            .map(|l| l.name.clone())
            .unwrap_or_default();
        let in_menus = session
            .layout_menu
            .iter()
            .find(|entry| entry.id == layout)
            .is_none_or(|entry| entry.flags & om_data::layout_catalog::MENU_HIDDEN == 0);
        let occurrence = crate::calc::layout_occurrence(session)
            .and_then(|id| {
                let schema = self.w.calcs.schema()?;
                Some(
                    schema
                        .occurrences_in_order()
                        .into_iter()
                        .find(|o| o.id == id)?
                        .name
                        .clone(),
                )
            })
            .unwrap_or_default();
        self.layout_setup = Some(LayoutSetup::new(
            self.w.id,
            (layout, revision),
            (name, occurrence),
            def,
            in_menus,
            &session.paper.clone().unwrap_or_default(),
        ));
    }

    /// Whether Insert > Part... can open Part Definition now: Layout mode
    /// with design access, the layout read with its revision, no unsaved
    /// change and nothing with the host, no Part Setup open, and a kind of
    /// part Part Definition adds that the layout lacks. `InsertPart` checks
    /// again when it runs.
    fn can_insert_part(&self) -> bool {
        let Some(session) = self.w.session.as_ref() else {
            return false;
        };
        let (
            crate::session::Geometry::Loaded(geometry),
            crate::session::RenderState::Loaded(document),
        ) = (&session.geometry, &session.render)
        else {
            return false;
        };
        self.w.mode == Mode::Layout
            && self.design_allowed()
            // As `apply` refuses it: no connection, edits held for a
            // reconnect, or a script running.
            && self.w.connection_lost.is_none()
            && !self.recovery_holds()
            && !self.script.busy()
            && session.layout.is_some()
            && geometry.revision.is_some()
            && !self.w.layout_workspace.edits_held()
            && !self.w.layout_workspace.has_changes()
            && self.part_setup.is_none()
            && om_data::layout_placement::ADDABLE_PARTS
                .iter()
                .any(|kind| !document.layout.parts.iter().any(|p| p.part_type == *kind))
    }

    /// Insert > Field... needs design access, a known layout revision and
    /// a canvas ready for a field. `InsertField` checks again when it runs.
    fn can_insert_field(&self) -> bool {
        let Some(session) = self.w.session.as_ref() else {
            return false;
        };
        let crate::session::Geometry::Loaded(geometry) = &session.geometry else {
            return false;
        };
        self.w.mode == Mode::Layout
            && self.design_allowed()
            && self.w.connection_lost.is_none()
            && !self.recovery_holds()
            && !self.script.busy()
            && session.layout.is_some()
            && geometry.revision.is_some()
            && !self.w.layout_workspace.edits_held()
            && self.w.layout_workspace.can_insert_field()
    }

    /// Part Setup over the layout the window shows in Layout mode: its
    /// parts as the window read them, and the fields of the layout's table a
    /// sub-summary may be sorted by.
    fn open_part_setup(&mut self) {
        let Some(session) = &self.w.session else {
            return;
        };
        let (Some(layout), crate::session::Geometry::Loaded(geometry)) =
            (session.layout, &session.geometry)
        else {
            self.error = Some("The layout has not loaded yet; try again when it has.".into());
            return;
        };
        let (Some(revision), crate::session::RenderState::Loaded(document)) =
            (geometry.revision, &session.render)
        else {
            self.error = Some("The layout has not loaded yet; try again when it has.".into());
            return;
        };
        let schema = self.w.calcs.schema();
        let occurrence = crate::calc::layout_occurrence(session).unwrap_or_default();
        let table = schema.and_then(|s| s.table_of(occurrence));
        let mut fields: Vec<(u64, String)> = table
            .map(|t| t.fields.values().map(|f| (f.id, f.name.clone())).collect())
            .unwrap_or_default();
        fields.sort_by_key(|(_, name)| name.to_lowercase());
        let field_name = |field: u64| {
            fields
                .iter()
                .find(|(id, _)| *id == field)
                .map_or_else(|| format!("field {field}"), |(_, name)| name.clone())
        };
        let parts = document
            .layout
            .parts
            .iter()
            .map(|part| PartRow {
                id: part.id,
                part_type: part.part_type,
                flags: part.flags,
                page_break_after: part.page_break_after,
                height: part.height,
                sorted_by: part
                    .break_field()
                    .ok()
                    .flatten()
                    .map(|f| (f.field, field_name(f.field))),
                objects: geometry
                    .objects
                    .iter()
                    .filter(|o| {
                        o.key != 0 && o.rect.top >= part.top && o.rect.top < part.top + part.height
                    })
                    .count(),
            })
            .collect();
        self.part_setup = Some(PartSetup::new(
            self.w.id,
            (layout, revision),
            (occurrence, table.map_or(0, |t| t.id)),
            fields,
            parts,
        ));
    }

    /// New, Duplicate and Delete Layout change the file's catalog. Even
    /// after a refusal the host may have a newer list. Include windows
    /// hidden by a script, which can be shown again without reopening.
    fn refresh_layout_catalog(&mut self, ctx: &egui::Context, error: Option<DataError>) {
        if let Some(err) = error {
            self.fail(&err);
            if err.lost {
                return;
            }
        }
        self.request(ctx, Request::CalcSchema);
        let windows: Vec<_> = self
            .docs()
            .filter(|doc| doc.file_id == self.w.file_id)
            .map(|doc| doc.id)
            .collect();
        for id in windows {
            self.with_window(id, |app| app.request(ctx, Request::Layouts));
        }
    }

    /// Why layout `layout` cannot be deleted now: a window of the file
    /// holds unsaved changes made on it (`Doc::unsaved_on_layout`), which
    /// the deletion would strand. This window's record was saved before
    /// the deletion was asked (`Action::DeleteLayout` navigates).
    fn delete_layout_refusal(&self, layout: u32) -> Option<String> {
        let file = self.w.file_id;
        std::iter::once(&self.w)
            .chain(&self.windows)
            .any(|w| w.file_id == file && w.unsaved_on_layout(layout))
            .then(|| {
                "A window of this file has unsaved changes on this layout. Save or revert \
                 them before deleting the layout."
                    .into()
            })
    }

    fn object_edit_refused(
        &mut self,
        err: &DataError,
        sent: Option<om_data::layout_placement::Revision>,
    ) {
        self.fail(err);
        if !err.lost && err.code == Some(om_data::layout_placement::CONFLICT) {
            self.w.layout_workspace.object_conflict = sent;
            self.error = Some(
                "The layout changed since it was shown. Your unsaved layout changes are kept. \
                 If the objects are unchanged, choose Save Layout again. Revert Layout discards \
                 unsaved changes."
                    .into(),
            );
        } else {
            self.note_kept_drafts(err);
        }
    }

    fn note_kept_drafts(&mut self, err: &DataError) {
        if !err.lost && self.w.layout_workspace.has_changes() {
            if let Some(error) = self.error.as_mut() {
                error.push_str(
                    " Your unsaved layout changes are kept. Revert Layout discards them.",
                );
            }
        }
    }

    /// Show an error and stop waiting on whatever the Hosts dialog was doing.
    /// A lost connection shows as the banner instead.
    fn fail(&mut self, err: &DataError) {
        if err.lost && self.w.session.is_some() {
            self.lose_connection(err);
            return;
        }
        self.error = Some(err.message.clone());
        self.failure = Some(err.clone());
        self.status = ConnectStatus::Idle;
        self.opening = None;
    }

    /// A listing of a host's files came back. One no longer waited for is
    /// dropped: nothing about Home, an opening file or a window changes for
    /// it. A failure shows on the host's page.
    fn on_listed(&mut self, listed: worker::Listed) {
        self.listing.accept(listed);
    }

    /// Stop a listing under way of a host whose page is not shown (`shown`
    /// is the one that is, if any). One that came back stays, for when its
    /// page shows again.
    fn forget_other_hosts(&mut self, shown: Option<&(String, u16)>) {
        if self.listing.pending() && self.listing.server() != shown {
            self.listing.forget();
        }
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        while let Some(listed) = self.worker.poll_listed() {
            self.on_listed(listed);
        }
        loop {
            match self.worker.poll() {
                // A License dialog answer is the app's, of any session; a
                // listing's is its token's, which a new session leaves
                // waited for.
                Ok(response)
                    if response.epoch == self.epoch
                        || matches!(response.reply, Reply::License { .. } | Reply::Files(_)) =>
                {
                    self.on_response(ctx, response)
                }
                Ok(_) => {}
                Err(PollError::Empty) => break,
                Err(PollError::Stopped) => {
                    if !self.worker_stopped {
                        self.worker_stopped = true;
                        self.stop_worker_scripts();
                        // No answer will come for what waits on one.
                        self.part_setup = None;
                        // Hidden windows too, which Quit counts.
                        let ids: Vec<u32> = self.docs().map(|d| d.id).collect();
                        for id in ids {
                            self.with_window(id, |app| {
                                app.w.layout_workspace.abandon_layout_reads()
                            });
                        }
                        self.fail(&worker::stopped_error());
                    }
                    break;
                }
            }
        }
    }

    /// The connection to the host is gone. Each window of the file puts
    /// back what it showed if a layout was still loading, stops waiting for
    /// replies, and keeps its unsaved edits on screen; closing the file
    /// stops waiting for the saves it needed.
    fn lose_connection(&mut self, err: &DataError) {
        if self.mark_file_lost(err) {
            self.closing = None;
            self.stop_scripts();
        }
    }

    /// [`Self::lose_connection`] for the window's file's own windows: each
    /// is lost, with what waited in it; `false` when it was lost already.
    /// The app's close continuation and scripts are left to the caller.
    fn mark_file_lost(&mut self, err: &DataError) -> bool {
        if self.w.connection_lost.is_some() || self.w.session.is_none() {
            return false;
        }
        self.w.connection_lost = Some(err.message.clone());
        let file = self.w.file_id;
        // Hidden ones too, which Window > Show Window can show.
        let ids: Vec<u32> = self
            .docs()
            .filter(|d| d.file_id == file)
            .map(|d| d.id)
            .collect();
        // Part Setup waits on an answer that will not come.
        if self
            .part_setup
            .as_ref()
            .is_some_and(|dialog| ids.contains(&dialog.window))
        {
            self.part_setup = None;
        }
        for id in ids {
            self.with_window(id, |app| {
                if app.w.file_id != file {
                    return;
                }
                app.w.connection_lost = Some(err.message.clone());
                // A pending layout read will no longer reach the window.
                app.w.layout_workspace.abandon_layout_reads();
                let doc = &mut app.w;
                let restored = doc
                    .session
                    .as_mut()
                    .is_some_and(crate::session::Session::connection_lost);
                if restored {
                    // The layout put back may share its id with the one replaced.
                    doc.document.clear_layout_cache();
                    // It shows in its own view again, not the one the
                    // layout given up was switched to.
                    let layout = doc.session.as_ref().and_then(|s| s.layout);
                    if let Some(view) = layout.and_then(|l| doc.views.get(&l)) {
                        doc.view = *view;
                    }
                }
                if let Some(shown) = doc.shown_capabilities.take().filter(|_| restored) {
                    // Its drafts stay editable, so they stay visible.
                    doc.record_capabilities = shown;
                }
                if doc.document.pending {
                    doc.unanswered = doc.in_flight.take().or(doc.unanswered);
                }
                // A later reconnect checks every edit again.
                doc.recovery = None;
                doc.reconnected = false;
                doc.document.pending = false;
                doc.deferred_action = None;
                doc.after_layout = None;
                doc.delete_record = None;
                doc.delete_portal_row = None;
            });
        }
        true
    }

    /// The window's notice of a lost connection, in place of the unsaved
    /// changes bar.
    fn lost_banner(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let unsaved = self.w.document.unsaved();
        // What scripts left on the record goes with the file too.
        let scripts_left = self.uncommitted().is_some();
        egui::Panel::top("connection_lost").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("The connection to the host was lost.").strong());
                let detail = match unsaved {
                    0 if !scripts_left => "This window shows the data last received; nothing \
                                           more can be read or saved until you reconnect."
                        .to_owned(),
                    0 => "This window shows the data last received; nothing more can be \
                          read or saved. The record's unsaved changes are kept in this window \
                          and will be lost when you close the file; copy what you need first."
                        .to_owned(),
                    n => format!(
                        "This window shows the data last received; nothing more can be \
                         read or saved. {n} unsaved field {} kept in this window: \
                         reconnecting checks them against the host before they can be saved, \
                         and closing the file loses them.",
                        if n == 1 { "change is" } else { "changes are" }
                    ),
                };
                ui.label(detail);
                let can_reconnect = !self.script.running && self.reconnect.is_none();
                if ui
                    .add_enabled(can_reconnect, egui::Button::new("Reconnect…"))
                    .clicked()
                {
                    actions.push(Action::Reconnect);
                }
                if ui.button("Close File").clicked() {
                    actions.push(Action::CloseFile);
                }
            });
        });
    }

    fn prepare_record_edits(&mut self, ctx: &egui::Context, existing: bool) {
        for (token, request) in self.w.document.prepare_candidates(existing) {
            if !self.refuse_conflicting_entry(token, &request) {
                self.request(ctx, Request::PrepareRecordEdit(token, request));
            }
        }
    }

    /// A window can hold only one record edit. Check before taking a lock
    /// and again on reply in case a script left an edit in the meantime.
    /// Keep refused input out of saves until the user discards it, which
    /// also releases any untouched preparation through retain_drafts.
    fn refuse_conflicting_entry(
        &mut self,
        token: u64,
        request: &om_data::RecordEditRequest,
    ) -> bool {
        let Some(&(layout, record, _)) = self.w.uncommitted.as_ref() else {
            return false;
        };
        if (layout, record) == (request.baseline.layout, request.baseline.record) {
            return false;
        }
        if self
            .w
            .document
            .accept_edit_preparation(token, request, false)
        {
            self.error = Some(self.unsaved_record_message(&self.w, layout.into(), record));
        }
        true
    }

    #[cfg(test)]
    fn on_reply(&mut self, ctx: &egui::Context, reply: Reply) {
        self.on_reply_from(ctx, self.w.id, reply);
    }

    fn on_reply_from(&mut self, ctx: &egui::Context, sender: u32, reply: Reply) {
        // A dismissed/reopened dialog or another file cannot consume this reply.
        if matches!(
            &reply,
            Reply::Security { token, .. }
                if !self.security.as_ref().is_some_and(|s| s.accepts(self.w.file_id, *token))
        ) {
            return;
        }
        if matches!(
            &reply,
            Reply::ValueLists { token, .. }
                if !self.value_lists.as_ref().is_some_and(|d| d.accepts(self.w.file_id, *token))
        ) {
            return;
        }
        if let Some(err) = reply.error().filter(|err| err.lost) {
            let err = err.clone();
            self.lose_connection(&err);
        }
        // Once the connection is lost the window keeps what it shows: the
        // replies still queued for layouts and pages (failures, mostly)
        // would replace the layout the loss put back.
        let presentation = matches!(
            reply,
            Reply::RenderLayout { .. }
                | Reply::LayoutGeometry { .. }
                | Reply::RecordCapabilities { .. }
                | Reply::Records { .. }
        );
        if presentation && self.w.connection_lost.is_some() {
            return;
        }
        match reply {
            // Taken above; a reconnect's answer is the app's (windows.rs).
            Reply::ConnectionLost(_)
            | Reply::HostMessages(_)
            | Reply::Reconnected(_)
            | Reply::WindowShown(_)
            | Reply::Released => {}
            // Unwrapped for the file's windows in `on_response`; here, this
            // window's file takes the schema before the answer.
            Reply::Grown { grown, then } => {
                self.accept_calc_schema(grown.result, grown.warnings, grown.sign_ins, true);
                self.on_reply_from(ctx, sender, *then);
            }
            Reply::RecordEditPrepared(token, request, result) => {
                let layout = request.baseline.layout;
                let record = request.baseline.record;
                // A save that left a record already took its session. A
                // release forgets its token, so a late answer cannot
                // approve or refuse a later entry on that record.
                let current = self
                    .w
                    .session
                    .as_ref()
                    .and_then(|s| Some((s.layout?, s.current_record()?.1.id)))
                    == Some((layout, record));
                if current && result.is_ok() && self.refuse_conflicting_entry(token, &request) {
                    ctx.request_repaint();
                    return;
                }
                if !self
                    .w
                    .document
                    .accept_edit_preparation(token, &request, result.is_ok())
                {
                    return;
                }
                match result {
                    Ok(om_data::EditPreparation::Prepared) => {
                        if current {
                            let (_, _, open) = self
                                .w
                                .uncommitted
                                .get_or_insert_with(|| (layout, record, Default::default()));
                            open.session = true;
                        }
                    }
                    Ok(om_data::EditPreparation::Unavailable) => {}
                    Err(error) => self.fail(&error),
                }
                ctx.request_repaint();
            }
            Reply::Rechecked { records, related } => self.rechecked(ctx, records, related),
            Reply::SaveSettled {
                settle,
                result,
                report,
            } => self.save_settled(ctx, settle, result, report),
            Reply::Recreated(result) => self.recreated(ctx, result),
            Reply::License { id, result } => self.license_reply(id, result),
            Reply::Files(listed) => self.on_listed(listed),
            Reply::Opened(result) => {
                let opening = self.opening.take();
                self.status = ConnectStatus::Idle;
                match (result, opening) {
                    (Ok(opened), Some(opening)) => {
                        self.network = None;
                        self.form.password.clear();
                        let account = self.form.account.clone();
                        self.file_opened(ctx, opening, opened, account);
                    }
                    (Ok(_), None) => {}
                    (Err(err), _) => self.fail(&err),
                }
            }
            Reply::Layouts(result) if self.w.reconnected => {
                // A reconnect's fresh layout list: every window of the
                // file takes it, or reloads what it had when it failed.
                self.reload_reconnected(ctx, result.as_ref().ok());
                if let Err(error) = result {
                    self.fail(&error);
                }
            }
            Reply::OpenedLocal(result) => {
                let opening = self.opening.take();
                // Only the open of the file Create New made opens Manage
                // Database.
                let created = self.database_after_open.take();
                self.status = ConnectStatus::Idle;
                match (result, opening) {
                    (Ok((LocalOpen::Opened { read_only }, opened)), Some(opening)) => {
                        self.local_login = None;
                        self.change_password = None;
                        self.local_read_only = read_only;
                        let account = opened.account.clone().unwrap_or_default();
                        let made = created.is_some() && created == opening.target.local;
                        self.file_opened(ctx, opening, opened, account);
                        if made {
                            self.apply(ctx, Action::ManageDatabase);
                        }
                    }
                    (Ok((LocalOpen::NeedsLogin { account }, _)), Some(opening)) => {
                        match &mut self.local_login {
                            Some(dialog) => dialog.pending = false,
                            None => {
                                let path = opening.target.local.unwrap_or_default();
                                self.local_login =
                                    Some(crate::open_file::LoginDialog::new(path, account));
                            }
                        }
                    }
                    (Ok(_), None) => {}
                    // The old password no longer admitted (212), or the
                    // account made inactive (210): the account waits no
                    // more, and the waiting file closes.
                    (Err(err), _)
                        if self.change_password.is_some()
                            && matches!(err.code, Some(212 | 210)) =>
                    {
                        self.change_password = None;
                        self.epoch += 1;
                        let window = self.w.id;
                        if let Err(close) =
                            self.worker.send(ctx, self.epoch, window, Request::Close)
                        {
                            self.fail(&close);
                        }
                        self.fail(&err);
                    }
                    // A new password refused (206, 208, 209, 11) or not
                    // saved: the change dialog asks again, the account
                    // still waiting in the provider.
                    (Err(err), _) if self.change_password.is_some() => {
                        if let Some(dialog) = &mut self.change_password {
                            dialog.pending = false;
                            dialog.error = Some(err.message);
                        }
                    }
                    // The password must be changed first: the change dialog
                    // takes the sign-in dialog's place, the file waiting.
                    (Err(err), _) if err.code == Some(211) && self.local_login.is_some() => {
                        if let Some(login) = self.local_login.take() {
                            self.change_password =
                                Some(crate::open_file::ChangePasswordDialog::new(
                                    login.path,
                                    login.account,
                                ));
                        }
                    }
                    (Err(err), _) => match &mut self.local_login {
                        // The account was refused (a wrong password, an
                        // inactive account or one whose password must be
                        // changed, or one OpenMaker does not admit yet):
                        // the dialog asks again, the file waiting in the
                        // provider.
                        Some(dialog) if matches!(err.code, Some(212 | 210 | 211 | 3 | 9)) => {
                            dialog.pending = false;
                            dialog.error = Some(err.message);
                        }
                        _ => {
                            self.local_login = None;
                            self.fail(&err);
                        }
                    },
                }
            }
            Reply::Layouts(result) => {
                // The shown layout, and whether the window holds unsaved
                // changes made on it: another client may have deleted it.
                let shown = self.w.session.as_ref().and_then(|session| {
                    let id = session.layout?;
                    let layout = session.layouts.iter().find(|l| l.id == id)?;
                    Some((id, layout.name.clone()))
                });
                let unsaved = shown
                    .as_ref()
                    .is_some_and(|(id, _)| self.w.unsaved_on_layout(*id));
                let Some(session) = self.w.session.as_mut() else {
                    return;
                };
                match result {
                    Ok((layouts, menu)) => {
                        session.layout_menu = menu;
                        let schema = self.w.calcs.schema().map(AsRef::as_ref);
                        // No layout yet: the file's first window.
                        let starting = session.layout.is_none();
                        let mut key = session.set_layouts_for(layouts, schema);
                        // Its changes cannot be saved without the layout; no
                        // lock kept another client from deleting it (#680):
                        // the user is told rather than left to find them gone.
                        if let Some((_, name)) = shown.filter(|(id, _)| {
                            unsaved && !session.layouts.iter().any(|l| l.id == *id)
                        }) {
                            self.error = Some(format!(
                                "The layout \"{name}\" was deleted by another user. This \
                                 window's unsaved changes on it could not be saved."
                            ));
                        }
                        // File Options "Switch to layout".
                        let default = schema
                            .and_then(|s| s.file_options.as_ref()?.default_layout())
                            .and_then(|id| u32::try_from(id).ok());
                        if starting {
                            // The first window opens on it, else on the
                            // first layout, also when the account may not
                            // see that one (#696).
                            if let Some(start) = session.open_on(default) {
                                key = Some(start);
                            }
                        } else if let (Some(_), Some(default)) = (
                            key,
                            default.filter(|id| {
                                session.shows_layout(*id)
                                    && session.layouts.iter().any(|l| l.id == *id)
                            }),
                        ) {
                            // The shown layout is gone: File Options'
                            // layout, when the account may see it.
                            key = Some(session.select_layout(default));
                        }
                        // The first window's layout: OnLayoutEnter once it
                        // has loaded. A hidden one is never entered: it
                        // reads nothing and runs no trigger [I].
                        self.w.pending_enter = key
                            .map(|k| k.layout_id)
                            .filter(|id| session.shows_layout(*id));
                        self.request_layout(ctx, key);
                        // A layout this window added opens in Layout mode.
                        if let Some(id) = self.w.new_layout.take().filter(|id| {
                            self.w
                                .session
                                .as_ref()
                                .is_some_and(|s| s.layouts.iter().any(|l| l.id == *id))
                        }) {
                            self.apply(ctx, Action::OpenNewLayout(id));
                        }
                    }
                    Err(err) => {
                        session.layouts_loading = false;
                        self.fail(&err);
                    }
                }
            }
            Reply::RenderLayout { layout_id, result } => {
                let loaded = result.is_ok();
                self.w.document.clear_layout_cache();
                if let Some(session) = self.w.session.as_mut() {
                    // The view the window last showed the layout in, also
                    // when the layout is drawn again, while the layout
                    // still offers it; else the one its definition stores.
                    if session.layout == Some(layout_id) {
                        let flags = match result.as_ref() {
                            Ok(Some(layout)) => {
                                Some(layout.layout.def.as_ref().map_or(0, |def| def.flags))
                            }
                            _ => None,
                        };
                        let kept = self.w.views.get(&layout_id).copied().filter(|view| {
                            flags.is_none_or(|f| crate::scripting::View::from(*view).enabled(f))
                        });
                        if let Some(view) = kept {
                            self.w.view = view;
                        } else if let Some(flags) = flags {
                            self.w.view = crate::scripting::View::stored(flags).into();
                            self.w.views.insert(layout_id, self.w.view);
                        }
                    }
                    if let Err(err) = session.accept_render_layout(layout_id, *result) {
                        self.fail(&err);
                    }
                }
                self.layout_entered(ctx, layout_id);
                let window = self.w.id;
                if self
                    .w
                    .session
                    .as_ref()
                    .is_some_and(|s| s.layout == Some(layout_id))
                {
                    self.resume_after_layout(ctx, loaded.then_some(layout_id));
                }
                // The resumed command may have closed this window.
                if self.w.id == window
                    && self.w.layout_mode_for == Some(layout_id)
                    && self
                        .w
                        .session
                        .as_ref()
                        .is_some_and(|s| s.layout == Some(layout_id))
                {
                    self.w.layout_mode_for = None;
                    self.apply(ctx, Action::SetMode(Mode::Layout));
                }
            }
            Reply::LayoutGeometry {
                layout_id,
                refresh,
                result,
            } => {
                if self.w.layout_workspace.geometry_refresh == refresh {
                    self.w.layout_workspace.geometry_refresh = None;
                }
                let Some(session) = self.w.session.as_mut() else {
                    return;
                };
                if session.layout == Some(layout_id) {
                    self.w.layout_workspace.objects_read(
                        layout_id,
                        &session.geometry,
                        result.as_ref().ok().and_then(Option::as_ref),
                    );
                }
                let read = session.accept_geometry(layout_id, result);
                let shows = session.layout;
                // The read a parts change's answer asked for has come.
                self.w.layout_workspace.layout_read(layout_id, shows);
                if let Err(err) = read {
                    self.fail(&err);
                }
            }
            Reply::RecordCapabilities { layout_id, result } => {
                if self
                    .w
                    .session
                    .as_ref()
                    .is_some_and(|session| session.layout == Some(layout_id))
                {
                    self.w.shown_capabilities = None;
                    match result {
                        Ok(capabilities) => self.w.record_capabilities = capabilities,
                        Err(error) => self.fail(&error),
                    }
                }
            }
            Reply::SavedPosition {
                layout_id,
                position,
            } => {
                let Some(session) = self.w.session.as_mut() else {
                    return;
                };
                // The record the file was closed on, unless the window has
                // moved since this layout opened.
                if let Some(index) =
                    position.filter(|_| session.layout == Some(layout_id) && session.current == 0)
                {
                    let next = session.go_to(index);
                    self.request_page(ctx, next);
                }
            }
            Reply::Records {
                key,
                result,
                found,
                no_access,
                generation,
            } => {
                let Some(session) = self.w.session.as_mut() else {
                    return;
                };
                if let Ok(page) = &result {
                    // Fresh values: calculations read the page's records
                    // again, and keep what else they read while the
                    // provider saw no change (#1042).
                    let table = (session.layout == Some(key.layout_id))
                        .then(|| crate::calc::layout_occurrence(session))
                        .flatten()
                        .and_then(|occurrence| self.w.calcs.schema()?.table_of(occurrence))
                        .map(|table| table.id);
                    let records: Vec<u64> = page
                        .records
                        .iter()
                        .filter_map(|record| u64::try_from(record.id).ok())
                        .collect();
                    self.w.calcs.page_read(generation, table, &records);
                }
                // A page the window waits for tells its found set, a list
                // row's range as well as the current record's: another
                // user's new or deleted record changes what it leaves out.
                let awaited = session.awaits(key);
                match session.accept_page_with(key, result, no_access) {
                    Ok(next) => {
                        if let Some(found) = found.filter(|_| awaited) {
                            self.w.found_set = Some(found);
                        }
                        self.request_page(ctx, next);
                    }
                    Err(err) => self.fail(&err),
                }
            }
            Reply::Updated {
                layout_id,
                record_id,
                result,
            } => {
                self.w.document.pending = false;
                self.w.in_flight = None;
                self.w.calcs.data_changed();
                match result {
                    Ok(record) => {
                        // Typed globals are the session's values: the record
                        // was not written.
                        let globals_only = std::mem::take(&mut self.w.globals_only);
                        let transaction = (!globals_only)
                            .then(|| self.window_transaction(layout_id, "Modified", &record))
                            .flatten();
                        // Until the page is read again it holds the record as
                        // it was before the save: the saved values of the
                        // edited fields go into it now, so an edited field
                        // does not show its earlier value meanwhile (#783).
                        if let Some(session) = self.w.session.as_mut() {
                            let edited = self.w.document.edited_fields(layout_id, record_id);
                            let globals = &self.w.record_capabilities.globals;
                            if edited.iter().any(|name| globals.contains(name))
                                && session.layout == Some(layout_id)
                                && session
                                    .current_record()
                                    .is_some_and(|(_, r)| r.id == record_id)
                            {
                                let changes = self.w.document.changes(session);
                                self.w
                                    .calcs
                                    .show_saved_globals(session, record_id, &changes, &[]);
                            }
                            if !globals_only {
                                session.show_saved(layout_id, &record, &edited);
                            }
                        }
                        self.w.document.clear_record(layout_id, record_id);
                        self.recovered_record_saved(ctx, layout_id, record_id);
                        self.refresh_other_windows(ctx);
                        if let Some(action) = self.w.deferred_action.take() {
                            // The successful-save refresh below also fulfills
                            // an explicitly deferred Refresh Window command.
                            if action != Action::Refresh {
                                self.resume_saved_action(ctx, action);
                            }
                        }
                        let key = self.w.session.as_mut().and_then(Session::refresh);
                        self.request_page(ctx, key);
                        self.start_transaction(ctx, transaction);
                    }
                    Err(err) => {
                        // The action the save held goes; closing the file
                        // stops with this window open.
                        let deferred = self.w.deferred_action.take();
                        self.w.document.cancel_pending_focus();
                        self.cancel_close(deferred.as_ref().and_then(Action::close_id));
                        if !self.recheck_refused_save(ctx, layout_id, record_id, &err) {
                            self.fail(&err);
                        }
                    }
                }
            }
            Reply::Deleted {
                layout_id,
                record_id,
                result,
            } => {
                self.w.document.pending = false;
                self.w.in_flight = None;
                self.w.calcs.data_changed();
                match result {
                    Ok(()) => {
                        // The page still holds the record's last values.
                        let shown = self.w.session.as_ref().and_then(|s| {
                            let page = s.page.as_ref()?;
                            let record = page.data.records.iter().find(|r| r.id == record_id)?;
                            Some(record.clone())
                        });
                        let transaction = shown.and_then(|record| {
                            self.window_transaction(layout_id, "Deleted", &record)
                        });
                        self.w.document.clear_record(layout_id, record_id);
                        // What the record held uncommitted (a new record's
                        // being new) goes with it: nothing commits or
                        // reverts a deleted record.
                        if self
                            .w
                            .uncommitted
                            .as_ref()
                            .is_some_and(|(l, r, _)| (*l, *r) == (layout_id, record_id))
                        {
                            self.w.uncommitted = None;
                        }
                        self.refresh_other_windows(ctx);
                        let key = self.w.session.as_mut().and_then(Session::refresh);
                        self.request_page(ctx, key);
                        self.after_action(ctx, &Action::GoToRecord(0));
                        self.start_transaction(ctx, transaction);
                    }
                    Err(err) => self.fail(&err),
                }
            }
            Reply::Script(event) => self.on_script_event(ctx, event),
            // The file's windows take the scripts as read or saved; the
            // Script Workspace takes only the replies to its own requests
            // (`ScriptWorkspace::takes`): never those of a workspace closed
            // or replaced since, of another file, or of the file's own
            // reads, which would put a stale catalog under its drafts.
            Reply::Scripts { workspace, result } => {
                let file = self.w.file_id;
                for doc in std::iter::once(&mut self.w).chain(&mut self.windows) {
                    if doc.file_id != file {
                        continue;
                    }
                    match &result {
                        Ok(catalog) => {
                            doc.scripts = catalog.clone();
                            doc.scripts_read = windows::ScriptsRead::Read;
                        }
                        // The Scripts menu asks again when next shown; the
                        // system menu bar's, when the window next comes to
                        // the front.
                        Err(_) if doc.scripts_read == windows::ScriptsRead::Asked => {
                            doc.scripts_read = windows::ScriptsRead::Unread;
                            #[cfg(target_os = "macos")]
                            if let Some(bar) = &mut self.system_menu {
                                bar.read_failed((self.epoch, doc.id));
                            }
                            if let Some(chrome) = &mut self.mobile {
                                chrome.scripts_failed = true;
                            }
                        }
                        Err(_) => {}
                    }
                }
                match workspace {
                    Some(token) => {
                        if let Some(workspace) = self.workspace_reply(token) {
                            workspace.accept_catalog(result);
                        }
                    }
                    None => {
                        if let Err(error) = result {
                            self.fail(&error);
                        }
                    }
                }
            }
            Reply::ScriptSaved {
                workspace: token,
                result,
            } => {
                if let Ok(script) = &result {
                    if let Some(existing) = self
                        .w
                        .scripts
                        .scripts
                        .iter_mut()
                        .find(|s| s.id == script.id)
                    {
                        *existing = script.clone();
                    } else {
                        self.w.scripts.scripts.push(script.clone());
                    }
                }
                if let Some(workspace) = self.workspace_reply(token) {
                    let workspace_actions = workspace.accept_saved(result);
                    self.workspace_after_save(ctx, workspace_actions);
                }
            }
            Reply::ScriptCatalogSaved {
                workspace: token,
                result,
            } => {
                if let Ok(catalog) = &result {
                    let file = self.w.file_id;
                    for doc in std::iter::once(&mut self.w).chain(&mut self.windows) {
                        if doc.file_id == file {
                            doc.scripts = catalog.clone();
                        }
                    }
                }
                if let Some(workspace) = self.workspace_reply(token) {
                    workspace.accept_catalog_saved(result);
                }
            }
            Reply::Schema { result, changed } => {
                // OK's answer: saved, the dialog closes; refused, it stays
                // with the reason and shows the edit as the provider has
                // it now.
                if changed {
                    match &result {
                        Ok(_) => self.database = None,
                        Err(error) => {
                            if let Some(database) = &mut self.database {
                                database.save_failed(error.clone());
                            }
                            self.request(ctx, Request::BeginSchemaEdit);
                        }
                    }
                }
                if changed && result.is_ok() {
                    // Every window of the file shows the changed schema.
                    let file = self.w.file_id;
                    for id in self.window_ids() {
                        self.with_window(id, |app| {
                            if app.w.file_id != file {
                                return;
                            }
                            app.w.document.clear_layout_cache();
                            app.w.calcs.data_changed();
                            let key = app.w.session.as_mut().and_then(Session::refresh);
                            app.request_layout(ctx, key);
                        });
                    }
                    // And its new tables and fields: the provider read the
                    // catalogs again on commit, but the windows keep the
                    // calculation schema they asked for until they ask
                    // again, and Layout mode's Field tool lists the fields
                    // of that schema (#726). Its reply sets it on every
                    // window of the file.
                    self.request(ctx, Request::CalcSchema);
                }
                // An edit that could not begin (another user has the
                // schema) is an alert, as in FileMaker Pro.
                match (&mut self.database, result) {
                    (_, _) if changed => {}
                    (Some(database), Err(error)) if !database.has_schema() => {
                        self.database = None;
                        self.error = Some(error.message);
                    }
                    (Some(database), result) => database.accept_schema(result),
                    (None, _) => {}
                }
            }
            Reply::Security { result, .. } => {
                if let Some(security) = &mut self.security {
                    security.accept(result);
                }
            }
            Reply::ValueLists { result, .. } => {
                if let Some(dialog) = &mut self.value_lists {
                    dialog.accept(result);
                }
            }
            Reply::PasswordChanged(result) => match result {
                Ok(()) => self.own_password = None,
                Err(error) => {
                    if let Some((_, _, dialog)) = &mut self.own_password {
                        dialog.pending = false;
                        dialog.error = Some(error.message);
                    }
                }
            },
            Reply::RelatedSignIn { file, result } => {
                let asked = self
                    .related_login
                    .as_mut()
                    .filter(|login| login.file == file)
                    .map(|login| &mut login.dialog);
                match (result, asked) {
                    // The schema is built again with the file's tables. A
                    // Reconnect keeps no password, so after one the file
                    // refuses again and is asked about again.
                    (Ok(()), _) => {
                        self.related_login = None;
                        self.related_asked.remove(&(self.w.file_id, file));
                        self.request(ctx, Request::CalcSchema);
                        // Layout mode names the related file's fields from
                        // the schema built again: the shown layout's
                        // geometry is read again after it.
                        let shown = self.w.session.as_ref().and_then(|s| {
                            matches!(s.geometry, crate::session::Geometry::Loaded(_))
                                .then_some(s.layout)
                                .flatten()
                        });
                        if let Some(layout_id) = shown {
                            self.request(
                                ctx,
                                Request::LayoutGeometry {
                                    layout_id,
                                    refresh: None,
                                },
                            );
                        }
                    }
                    // A refusal (one Login, noted for the session): the
                    // dialog stays, for another account or Cancel.
                    (Err(error), Some(dialog)) => {
                        dialog.pending = false;
                        dialog.error = Some(error.message);
                    }
                    (Err(_), None) => {}
                }
            }
            Reply::CalcSchema {
                result,
                warnings,
                sign_ins,
            } => self.accept_calc_schema(result, warnings, sign_ins, false),
            Reply::HostFieldValues {
                list,
                epoch,
                result,
            } => {
                self.w.calcs.accept_host_list(list, epoch, result);
                ctx.request_repaint();
            }
            Reply::ValueListBuilt {
                list,
                ticket,
                related,
                result,
                retry_after,
                generation,
            } => {
                let calcs = &mut self.w.calcs;
                // Read under data older than the window has seen (asked
                // before a change): its request goes, its answer is not
                // taken. Its reads took a change the window had not seen:
                // the window's data and lists go, as on a calculation reply
                // of that generation, and the request this answers with
                // them.
                let (result, retry_after) = match calcs.build_is_current(generation) {
                    true => (result, retry_after),
                    false => (None, None),
                };
                if calcs.observe_build_generation(generation) {
                    if let Some(session) = &self.w.session {
                        session.report_data_changed();
                    }
                }
                if related {
                    calcs.accept_related_list(ticket, result, retry_after);
                } else {
                    calcs.accept_built_list(list, ticket, result, retry_after);
                }
                ctx.request_repaint();
            }
            Reply::LinePreview(preview) => {
                // A later field save, script, commit or revert can overtake
                // the preview. Never put its edits back into the window.
                let preview = preview.filter(|p| self.line_parent().as_ref() == Some(&p.parent));
                if let (Some(preview), Some((_, _, open))) = (preview, &mut self.w.uncommitted) {
                    let preview = preview.draft;
                    if let Some(draft) = open.related.iter_mut().find(|d| {
                        d.key == preview.key
                            && d.can_preview_line()
                            && d.saved == preview.saved
                            && d.assigned_inputs == preview.assigned_inputs
                    }) {
                        draft.line_display = preview.line_display;
                    }
                }
            }
            Reply::CalcData { needs, result } => {
                // A lost connection has its own banner; its calculation
                // errors add nothing to it.
                let lost = matches!(result.as_ref(), Err(error) if error.lost);
                let generation = self.w.calcs.cache.borrow().generation;
                if let Some(report) = self.w.calcs.accept_data(&needs, *result) {
                    if !lost {
                        self.error = Some(report);
                    }
                }
                if self.w.calcs.cache.borrow().generation != generation {
                    if let Some(session) = &self.w.session {
                        session.report_data_changed();
                    }
                }
            }
            Reply::Closed => {}
            Reply::LayoutFieldPlaced(result) => {
                self.w.layout_workspace.saving = false;
                match result {
                    Ok(placed) => {
                        let field = self.w.layout_workspace.new_field().cloned();
                        self.w.layout_workspace.field_placed();
                        if let Some(field) = field {
                            if let Some(from) = field.revision.filter(|_| placed.changed) {
                                self.w.layout_workspace.rebase(from, placed.revision);
                            }
                            self.w.layout_workspace.set_placed_control(
                                placed.field_object,
                                (field.control, field.value_list),
                                // A repeated acknowledgement can include another
                                // client's changes. It cannot authorize new edits.
                                if placed.changed {
                                    placed.revision
                                } else {
                                    field.revision.unwrap_or(placed.revision)
                                },
                            );
                        }
                        self.reread_file_layouts(ctx);
                        self.save_next(ctx, None);
                    }
                    Err(error) => {
                        // No completion or refusal consumes an unsaved field.
                        // In particular, a changed table/revision cannot rebind it.
                        let reread = !error.lost;
                        self.fail(&error);
                        if reread {
                            self.reread_file_layouts(ctx);
                        }
                    }
                }
            }
            Reply::LayoutButtonPlaced(result) => self.layout_object_placed(ctx, result.map(|_| ())),
            Reply::LayoutPortalPlaced(result) => self.layout_object_placed(ctx, result.map(|_| ())),
            Reply::LayoutWebViewerPlaced(result) => {
                self.layout_object_placed(ctx, result.map(|_| ()))
            }
            Reply::LayoutTextPlaced(result) => self.layout_object_placed(ctx, result.map(|_| ())),
            Reply::ObjectsFramed(result) => self.objects_framed(ctx, result),
            Reply::LayoutWidthSet(result) => self.width_set(ctx, result),
            Reply::FieldControlSet(result) => self.control_set(ctx, result),
            Reply::LayoutTextSet(result) => self.words_set(ctx, result),
            Reply::ObjectsDeleted(result) => self.objects_deleted(ctx, result),
            // Only the window that asked opens the new layout or chooses
            // the neighbour of a deleted one. Another window may have its
            // own navigation waiting on the host.
            Reply::LayoutCreated(result) => {
                if self.w.id == sender {
                    if let Ok(created) = &result {
                        self.w.new_layout = Some(created.layout);
                    }
                }
                self.refresh_layout_catalog(ctx, result.err());
            }
            Reply::LayoutDeleted(result) => {
                if self.w.id == sender {
                    let next = self.w.after_delete.take();
                    if result.is_ok() {
                        self.w.new_layout = next;
                    }
                }
                self.refresh_layout_catalog(ctx, result.err());
            }
            Reply::PartOptionsSet(sent, result) => {
                // Part Setup shows the part as saved, at the layout's new
                // revision; every window of the file reads the layout again.
                // Only the dialog that sent the change takes its answer.
                let revision = result.as_ref().ok().map(|set| set.revision);
                self.w.layout_workspace.parts_answered(
                    &PartsSent::Options(sent),
                    layout_may_have_changed(&result),
                    revision,
                );
                let window = self.w.id;
                let answered = self
                    .part_setup
                    .as_mut()
                    .filter(|d| d.window == window)
                    .is_some_and(|dialog| dialog.answered(&sent, revision));
                self.part_change_answered(ctx, answered, result);
            }
            Reply::LayoutPartsSet(sent, result) => {
                // Part Setup shows the parts keyed again, at the layout's new
                // revision; every window of the file reads the layout again.
                let revision = result.as_ref().ok().map(|set| set.revision);
                self.w.layout_workspace.parts_answered(
                    &PartsSent::Parts(sent.clone()),
                    layout_may_have_changed(&result),
                    revision,
                );
                let window = self.w.id;
                let answered = self
                    .part_setup
                    .as_mut()
                    .filter(|d| d.window == window)
                    .is_some_and(|dialog| dialog.parts_answered(&sent, revision));
                self.part_change_answered(ctx, answered, result);
            }
            Reply::CustomValueList(list, result) => match result {
                Ok(custom) => {
                    let dialog = crate::document::value_dialogs::EditDialog::new(list, custom);
                    self.value_list_edit = Some((self.w.id, dialog));
                }
                Err(err) => self.fail(&err),
            },
            Reply::ValueListValuesSet(result) => {
                match &result {
                    Ok(_) => self.value_list_edit = None,
                    // The dialog stays with what was typed: a refusal (a
                    // stale revision, a lock, too long a text) alerts, and
                    // the user changes the text or cancels.
                    Err(err) => {
                        if let Some((_, dialog)) = &mut self.value_list_edit {
                            dialog.pending = false;
                        }
                        self.fail(err);
                    }
                }
                // The menus read the lists from the calculation schema.
                if !result.as_ref().is_err_and(|err| err.lost) {
                    self.request(ctx, Request::CalcSchema);
                }
            }
            Reply::LayoutSetUp(result) => {
                // Every window of the file reads its layouts again: the
                // name and menus in its list, the views in its layout.
                if let Err(err) = &result {
                    self.fail(err);
                }
                if !result.as_ref().is_err_and(|err| err.lost) {
                    let file = self.w.file_id;
                    for id in self.window_ids() {
                        self.with_window(id, |app| {
                            if app.w.file_id == file {
                                app.request(ctx, Request::Layouts);
                            }
                        });
                    }
                    self.reread_file_layouts(ctx);
                }
            }
        }
    }

    fn sync_title(&mut self, ctx: &egui::Context) {
        let title = self.window_title();
        if title != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
impl eframe::App for OpenMakerApp {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        self.native_parent = crate::web_viewer::NativeParent::of(frame);
        self.panel_parent = crate::file_panel::Parent::of(frame);
        #[cfg(target_os = "macos")]
        {
            if self.system_menu.is_none() {
                self.system_menu = crate::system_menu::SystemMenuBar::start(ui.ctx(), frame);
            }
            if let Some(bar) = &mut self.system_menu {
                bar.begin();
            }
        }
        self.show(ui);
        self.web.flush(frame);
    }
}

/// Whether the layout may have changed with a layout change's answer:
/// saved, or refused because it changed meanwhile (306). Any other refusal
/// wrote nothing (the host saves a change whole or not at all), so the
/// layout is read again at the same revision.
fn layout_may_have_changed<T>(result: &Result<T, DataError>) -> bool {
    match result {
        Ok(_) => true,
        Err(err) => !err.lost && err.code == Some(om_data::layout_placement::CONFLICT),
    }
}

/// Refresh on success, conflict or a missing status. Only an acknowledgement
/// confirms that a move or deletion was saved.
fn layout_needs_refresh<T>(result: &Result<T, DataError>) -> bool {
    match result {
        Ok(_) => true,
        Err(err) => {
            !err.lost
                && err
                    .code
                    .is_none_or(|code| code == om_data::layout_placement::CONFLICT)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Color32;

    struct NoLicense;
    impl crate::licensing::LicenseStore for NoLicense {
        fn load(&mut self) -> Result<Option<crate::licensing::LicenseKey>, DataError> {
            Ok(None)
        }
        fn save(&mut self, _: &crate::licensing::LicenseKey) -> Result<(), DataError> {
            Ok(())
        }
        fn remove(&mut self) -> Result<(), DataError> {
            Ok(())
        }
    }

    /// A parts change the host refuses without writing (no code, or a
    /// code other than 306) leaves the layout at the revision the window
    /// shows, so the canvas hold ends with the answer instead of waiting
    /// for a new revision that never comes (#1048's review); a change that
    /// may have changed it waits for the read its answer asks for.
    #[test]
    fn a_parts_change_refused_without_writing_ends_the_canvas_hold() {
        use om_data::layout_placement::{PartChange, PartsChange, CONFLICT};
        let sent = PartsSent::Parts(PartsChange {
            layout: 1,
            expected: [1; 32],
            added_top: None,
            change: PartChange::Add {
                part_type: 1,
                size: 110.0,
            },
        });
        for (result, holds) in [
            (Err(DataError::new("refused")), false),
            (Err(DataError::with_code(3, "refused")), false),
            (Err(DataError::connection_lost("gone")), false),
            (Err(DataError::with_code(CONFLICT, "changed")), true),
            (Ok(()), true),
        ] {
            let mut workspace = crate::content::LayoutWorkspace::default();
            workspace.hold_parts(sent.clone());
            let revision = result.as_ref().ok().map(|()| [2; 32]);
            workspace.parts_answered(&sent, layout_may_have_changed(&result), revision);
            assert_eq!(workspace.saving, holds, "{result:?}");
            // The read the answer asks for ends the hold, at whatever
            // revision: a 306 whose read could not reach the host's new
            // catalog shows the old one (#1048's second review).
            workspace.layout_read(1, Some(1));
            assert!(!workspace.saving, "{result:?}");
        }
        // A window that went to another layout before the answer reads
        // that one: its read ends the hold too, and another layout's read
        // while it still shows the changed one does not.
        let mut workspace = crate::content::LayoutWorkspace::default();
        workspace.hold_parts(sent.clone());
        workspace.parts_answered(&sent, true, None);
        workspace.layout_read(2, Some(1));
        assert!(workspace.saving);
        workspace.layout_read(2, Some(2));
        assert!(!workspace.saving);
    }

    #[test]
    fn view_zoom_commands_and_shortcuts_scale_the_document() {
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        let context = egui::Context::default();
        context
            .run_ui(egui::RawInput::default(), |ui| app.show(ui))
            .drop_without_applying_deltas();
        assert!(!context.options(|options| options.zoom_with_keyboard));
        app.w.session = Some(Session::new(
            Target {
                host: "test".into(),
                file: "Sample".into(),
                local: None,
            },
            DEFAULT_PAGE_SIZE,
        ));
        app.w.view = ViewMode::Form;
        app.apply(&context, Action::ZoomIn);
        assert_eq!(
            app.w.document.zoom.percent(),
            100,
            "loading layouts do not enable zoom"
        );
        app.w.session.as_mut().unwrap().render =
            crate::session::RenderState::Loaded(Box::new(om_data::RenderLayout {
                layout: om_layout::Layout::default(),
                field_bindings: Default::default(),
            }));
        app.apply(&context, Action::ZoomIn);
        assert_eq!(app.w.document.zoom.percent(), 150);
        app.apply(&context, Action::ZoomOut);
        assert_eq!(app.w.document.zoom.percent(), 100);
        app.apply(&context, Action::ZoomOut);
        app.apply(&context, Action::ActualSize);
        assert_eq!(app.w.document.zoom.percent(), 100);

        let mut actions = Vec::new();
        let input = egui::RawInput {
            events: vec![
                egui::Event::ModifiersChanged(Modifiers::COMMAND),
                egui::Event::Key {
                    key: Key::Equals,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                },
            ],
            ..Default::default()
        };
        context
            .run_ui(input, |ui| app.shortcuts(ui, &mut actions))
            .drop_without_applying_deltas();
        assert_eq!(actions, [Action::ZoomIn]);
        for action in actions {
            app.apply(&context, action);
        }
        assert_eq!(app.w.document.zoom.percent(), 150);
        assert_eq!(context.zoom_factor(), 1.0);

        app.w.mode = Mode::Layout;
        app.apply(&context, Action::ZoomIn);
        assert_eq!(
            app.w.document.zoom.percent(),
            150,
            "layout geometry is still loading"
        );
        app.w.session.as_mut().unwrap().geometry =
            crate::session::Geometry::Loaded(om_data::LayoutGeometry::default());
        app.apply(&context, Action::ZoomIn);
        assert_eq!(app.w.document.zoom.percent(), 200);

        app.w.zoom_locked = true;
        for action in [Action::ZoomIn, Action::ZoomOut, Action::ActualSize] {
            app.apply(&context, action);
            assert_eq!(app.w.document.zoom.percent(), 200);
        }
        app.w.zoom_locked = false;
        app.apply(&context, Action::ActualSize);
        assert_eq!(app.w.document.zoom.percent(), 100);
        app.apply(&context, Action::ZoomIn);
        assert_eq!(app.w.document.zoom.percent(), 150);
        app.w.mode = Mode::Browse;

        // List and Table view zoom too, and Find mode's layout.
        app.w.view = ViewMode::List;
        app.apply(&context, Action::ZoomIn);
        assert_eq!(app.w.document.zoom.percent(), 200);
        app.apply(&context, Action::ZoomOut);
        app.w.view = ViewMode::Form;
        app.w.mode = Mode::Find;
        app.apply(&context, Action::ZoomIn);
        assert_eq!(app.w.document.zoom.percent(), 200);
        app.apply(&context, Action::ZoomOut);
        app.w.mode = Mode::Browse;
        app.w.view = ViewMode::Table;
        app.w.session.as_mut().unwrap().render = crate::session::RenderState::Unavailable;
        app.apply(&context, Action::ZoomIn);
        assert_eq!(app.w.document.zoom.percent(), 200);
        app.w.view = ViewMode::Form;
        app.apply(&context, Action::ZoomIn);
        assert_eq!(
            app.w.document.zoom.percent(),
            200,
            "generic fallback keeps its existing scale"
        );
    }

    #[test]
    fn script_zoom_uses_the_renderers_current_percentage() {
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        let context = egui::Context::default();
        app.w.session = Some(Session::new(
            Target {
                host: "test".into(),
                file: "Sample".into(),
                local: None,
            },
            DEFAULT_PAGE_SIZE,
        ));
        app.w.document.zoom.zoom_in();
        let mut window = app.window_state();
        assert_eq!(window.zoom, 150);
        window.zoom = 200;
        window.zoom_locked = true;
        app.on_script_event(
            &context,
            crate::scripting::ScriptEvent::Window(Box::new(crate::scripting::WindowUpdate {
                file: 0,
                state: window,
                data_changed: false,
                refreshed: false,
                objects: Vec::new(),
                scroll: Vec::new(),
                fronted: Vec::new(),
                originals: Default::default(),
                found_set: None,
                background: false,
            })),
        );
        assert_eq!(app.w.document.zoom.percent(), 200);
        assert_eq!(app.window_state().zoom, 200);
        assert!(app.window_state().zoom_locked);
        app.apply(&context, Action::CloseFile);
        assert_eq!(app.w.document.zoom.percent(), 100);
        assert!(!app.window_state().zoom_locked);
    }

    /// Layout 1: object 1, a rectangle of `fill`, and object 2, a graphic
    /// of a `size` x `size` PNG. Every snapshot reuses these ids.
    fn card(fill: Color32, size: u32) -> om_data::RenderLayout {
        use om_layout::{style::ComponentStyle, Color, LayoutObject, ObjectStyle, StyleSet};
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(size, size)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let object = |id, object_type| LayoutObject {
            id,
            object_type,
            bounds: Some(om_layout::Rect {
                left: 10.0,
                top: 10.0 + 50.0 * id as f64,
                right: 50.0,
                bottom: 50.0 + 50.0 * id as f64,
                ..Default::default()
            }),
            ..Default::default()
        };
        let [red, green, blue, _] = fill.to_array().map(|c| f32::from(c) / 255.0);
        let rectangle = LayoutObject {
            style: Some(ObjectStyle {
                local_styles: Some(StyleSet {
                    components: vec![ComponentStyle {
                        component: 1,
                        state: 1,
                        properties: vec![om_layout::Property {
                            id: 7,
                            color: Some(Color {
                                red,
                                green,
                                blue,
                                alpha: 1.0,
                            }),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..object(1, 5)
        };
        let graphic = LayoutObject {
            graphic: Some(om_layout::GraphicObject {
                library_key: 9,
                ..Default::default()
            }),
            ..object(2, 3)
        };
        om_data::RenderLayout {
            layout: om_layout::Layout {
                id: 1,
                def: Some(om_layout::LayoutDef {
                    base_width: 200.0,
                    ..Default::default()
                }),
                parts: vec![om_layout::Part {
                    part_type: 4,
                    height: 200.0,
                    ..Default::default()
                }],
                objects: om_layout::ObjectStore {
                    root: vec![1, 2],
                    objects: vec![rectangle, graphic],
                    ..Default::default()
                },
                library_images: [(
                    9,
                    om_layout::LibraryImage {
                        format: om_layout::LibraryImageFormat::Png,
                        data: png.into_inner(),
                    },
                )]
                .into(),
                ..Default::default()
            },
            field_bindings: Default::default(),
        }
    }

    /// The rectangle fills and image sizes Browse paints for the loaded
    /// layout, once egui has decoded its images.
    fn shown(app: &mut OpenMakerApp, ctx: &egui::Context) -> (Vec<Color32>, Vec<[usize; 2]>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut decoded = false;
        loop {
            let session = app.w.session.as_ref().unwrap();
            let crate::session::RenderState::Loaded(layout) = &session.render else {
                panic!("no layout");
            };
            let document = &mut app.w.document;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                crate::document::show(
                    ui,
                    session,
                    layout,
                    document,
                    ViewMode::Form,
                    None,
                    &mut Vec::new(),
                );
            });
            let shapes = std::mem::take(&mut output.shapes);
            output.drop_without_applying_deltas();
            // A texture is made the frame after its decoding finishes.
            if decoded {
                let textures = ctx.tex_manager();
                let textures = textures.read();
                let mut shown = (Vec::new(), Vec::new());
                for shape in shapes {
                    if let egui::Shape::Rect(rect) = shape.shape {
                        match &rect.brush {
                            Some(brush) => shown
                                .1
                                .push(textures.meta(brush.fill_texture_id).unwrap().size),
                            // The rectangle, not the window's background.
                            None if rect.rect.size() == egui::vec2(40.0, 40.0) => {
                                shown.0.push(rect.fill);
                            }
                            None => {}
                        }
                    }
                }
                return shown;
            }
            decoded = !ctx.has_pending_images();
            assert!(std::time::Instant::now() < deadline, "images never loaded");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn every_accepted_layout_snapshot_clears_the_layout_cache() {
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let open = |file: &str| {
            let mut session = Session::new(
                Target {
                    host: "test".into(),
                    file: file.into(),
                    local: None,
                },
                DEFAULT_PAGE_SIZE,
            );
            let key = session
                .set_layouts(vec![om_data::LayoutInfo {
                    id: 1,
                    name: "Card".into(),
                }])
                .unwrap();
            session
                .accept_page(
                    key,
                    Ok(om_data::RecordPage {
                        versions: Default::default(),
                        fields: Vec::new(),
                        records: vec![om_data::Record {
                            id: 1,
                            values: Vec::new(),
                        }],
                        total: 1,
                    }),
                )
                .unwrap();
            session
        };
        let render = |app: &mut OpenMakerApp, card| {
            app.on_reply(
                &ctx,
                Reply::RenderLayout {
                    layout_id: 1,
                    result: Box::new(Ok(Some(card))),
                },
            );
        };
        let yellow = Color32::from_rgb(255, 255, 0);
        app.w.session = Some(open("First"));
        render(&mut app, card(Color32::RED, 2));
        assert_eq!(shown(&mut app, &ctx), (vec![Color32::RED], vec![[2, 2]]));
        // The same file's layout again, changed under the same ids.
        render(&mut app, card(Color32::GREEN, 3));
        assert_eq!(shown(&mut app, &ctx), (vec![Color32::GREEN], vec![[3, 3]]));
        // Another hosted file whose layout has the same ids.
        app.w.session = Some(open("Second"));
        render(&mut app, card(Color32::BLUE, 4));
        assert_eq!(shown(&mut app, &ctx), (vec![Color32::BLUE], vec![[4, 4]]));
        // Reselecting the layout replaces it before its page arrives; a
        // lost connection then puts the shown snapshot back.
        app.w.session.as_mut().unwrap().select_layout(1);
        render(&mut app, card(yellow, 5));
        assert_eq!(shown(&mut app, &ctx), (vec![yellow], vec![[5, 5]]));
        app.lose_connection(&DataError::connection_lost("The host went away."));
        assert_eq!(shown(&mut app, &ctx), (vec![Color32::BLUE], vec![[4, 4]]));
    }

    #[test]
    fn a_lost_connection_clears_the_restored_layout_cache_in_every_window() {
        let mut app = two_record_windows();
        let contexts = [egui::Context::default(), egui::Context::default()];
        for ctx in &contexts {
            theme::install(ctx);
        }
        let originals = [(Color32::RED, 2), (Color32::BLUE, 3)];
        let replacements = [(Color32::GREEN, 4), (Color32::YELLOW, 5)];
        for (index, ctx) in contexts.iter().enumerate() {
            app.with_window(index as u32 + 1, |app| {
                let (color, size) = originals[index];
                app.on_reply(
                    ctx,
                    Reply::RenderLayout {
                        layout_id: 1,
                        result: Box::new(Ok(Some(card(color, size)))),
                    },
                );
                assert_eq!(shown(app, ctx), (vec![color], vec![[size as usize; 2]]));
                // Warm the cache with a replacement under the same ids while
                // the previous snapshot is still kept for a pending page.
                app.w.session.as_mut().unwrap().select_layout(1);
                let (color, size) = replacements[index];
                app.on_reply(
                    ctx,
                    Reply::RenderLayout {
                        layout_id: 1,
                        result: Box::new(Ok(Some(card(color, size)))),
                    },
                );
                assert_eq!(shown(app, ctx), (vec![color], vec![[size as usize; 2]]));
            })
            .unwrap();
        }
        // A hidden window of the file is lost too (Window > Show Window
        // can show it).
        app.windows[0].hidden = true;
        app.lose_connection(&DataError::connection_lost("The host went away."));
        assert!(app.docs().all(|d| d.connection_lost.is_some()));
        assert_eq!(app.w.id, 1, "the front window is unchanged");
        for (index, ctx) in contexts.iter().enumerate() {
            app.with_window(index as u32 + 1, |app| {
                let (color, size) = originals[index];
                assert_eq!(shown(app, ctx), (vec![color], vec![[size as usize; 2]]));
                assert!(app.w.session.as_ref().unwrap().pending.is_none());
            })
            .unwrap();
        }
    }

    #[test]
    fn only_the_current_license_request_can_finish_the_dialog() {
        struct RejectSave;
        impl crate::licensing::LicenseStore for RejectSave {
            fn load(&mut self) -> Result<Option<LicenseKey>, DataError> {
                Ok(Some(LicenseKey::new("synthetic-saved-key".into())))
            }
            fn save(&mut self, _: &LicenseKey) -> Result<(), DataError> {
                Err(DataError::new("Fake store refused the save."))
            }
            fn remove(&mut self) -> Result<(), DataError> {
                Ok(())
            }
        }

        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        let (worker, jobs, replies) = Worker::capture_jobs_with_replies();
        app.worker = worker;
        app.client_license = true;
        app.windows = vec![windows::Doc::new(2), windows::Doc::new(3)];
        let mut provider: Box<dyn DataProvider> = Box::new(om_data::mock::MockProvider::new());
        let mut files = crate::scripting::databases::OpenFiles::default();
        let mut scripts = crate::scripting::ScriptSession::new(Default::default());
        let mut io = crate::scripting::session::Io {
            provider: &mut provider,
            files: &mut files,
            store: &mut RejectSave,
            jobs: &jobs,
            responses: &replies,
        };

        app.with_window(2, |app| app.apply(&ctx, Action::ManageLicense))
            .unwrap();
        app.with_window(3, |app| app.apply(&ctx, Action::ManageLicense))
            .unwrap();
        let status = jobs.try_recv().unwrap();
        assert_eq!(status.window, 2);
        assert!(jobs.try_recv().is_err(), "one dialog requests status once");
        let Request::License { id, .. } = &status.request else {
            panic!("expected a license job");
        };
        let (status_id, status_epoch, status_window) = (*id, status.epoch, status.window);
        app.remove_window(status.window);
        app.epoch += 1;
        scripts.handle(&mut io, status);
        app.poll_worker(&ctx);
        let dialog = app.license_dialog.as_mut().unwrap();
        assert!(!dialog.pending());
        assert_eq!(dialog.stored, Some(true));
        let draft = "synthetic-unsaved-key";
        dialog.input.push_str(draft);
        app.license_request(&ctx, LicenseOperation::Save(LicenseKey::new(draft.into())));

        // Opening the same app-wide dialog from another window leaves
        // the write and its draft in place.
        app.with_window(3, |app| app.apply(&ctx, Action::ManageLicense))
            .unwrap();
        let save = jobs.try_recv().unwrap();
        assert!(jobs.try_recv().is_err(), "reentry does not request status");

        // Even a successful status reply cannot settle a later write.
        replies
            .send(worker::Response {
                epoch: status_epoch,
                window: status_window,
                reply: Reply::License {
                    id: status_id,
                    result: Ok(true),
                },
            })
            .unwrap();
        app.poll_worker(&ctx);
        let dialog = app.license_dialog.as_ref().unwrap();
        assert!(dialog.pending());
        assert_eq!(dialog.input.as_str(), draft);

        scripts.handle(&mut io, save);
        app.poll_worker(&ctx);
        let dialog = app.license_dialog.as_ref().unwrap();
        assert!(!dialog.pending());
        assert_eq!(
            dialog.error.as_deref(),
            Some("Fake store refused the save.")
        );
        assert_eq!(dialog.input.as_str(), draft);
    }

    /// FileMaker Pro 26.0.3 shows a layout the window goes back to in the
    /// view it last had there, not in the window's current view, also when
    /// that view is not the one the layout stores (#805, measured on two
    /// layouts of one table: A stored Form, B stored List).
    #[test]
    fn each_layout_comes_back_in_the_view_it_last_had() {
        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        app.w = window_with_records(1, &["Ada"]);
        let render = |app: &mut OpenMakerApp, layout_id: u32, flags: u64| {
            let layout = om_data::RenderLayout {
                layout: om_layout::Layout {
                    id: u64::from(layout_id),
                    def: Some(om_layout::LayoutDef {
                        flags,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            };
            app.on_reply(
                &ctx,
                Reply::RenderLayout {
                    layout_id,
                    result: Box::new(Ok(Some(layout))),
                },
            );
        };
        const FORM: u64 = 0;
        const LIST: u64 = 0x200;
        render(&mut app, 1, FORM);
        assert_eq!(app.view(), ViewMode::Form);
        app.apply(&ctx, Action::SelectLayout(2));
        render(&mut app, 2, LIST);
        assert_eq!(app.view(), ViewMode::List);
        // Back on A: Form at once, before its render arrives, and after.
        app.apply(&ctx, Action::SelectLayout(1));
        assert_eq!(app.view(), ViewMode::Form);
        render(&mut app, 1, FORM);
        assert_eq!(app.view(), ViewMode::Form);
        // A in Table, B, then A again: Table, which A does not store.
        app.apply(&ctx, Action::SetView(ViewMode::Table));
        app.apply(&ctx, Action::SelectLayout(2));
        assert_eq!(app.view(), ViewMode::List);
        render(&mut app, 2, LIST);
        app.apply(&ctx, Action::SelectLayout(1));
        render(&mut app, 1, FORM);
        assert_eq!(app.view(), ViewMode::Table);
        // A script starts from the window's views and leaves its own.
        let state = app.window_state();
        assert_eq!(state.views.get(&2), Some(&crate::scripting::View::List));
        assert_eq!(state.views.get(&1), Some(&crate::scripting::View::Table));
        // A view the layout no longer offers (Layout Setup turned Table
        // off) gives way to the one it stores.
        const TABLE_OFF: u64 = 8;
        render(&mut app, 1, FORM | TABLE_OFF);
        assert_eq!(app.view(), ViewMode::Form);
        // A layout left before its first render arrives is not given the
        // view the window still had from the layout before it: C, stored
        // Form, left while B's List showed, then loads in Form.
        app.apply(&ctx, Action::SelectLayout(2));
        render(&mut app, 2, LIST);
        app.apply(&ctx, Action::SelectLayout(3));
        app.apply(&ctx, Action::SelectLayout(2));
        app.apply(&ctx, Action::SelectLayout(3));
        render(&mut app, 3, FORM);
        assert_eq!(app.view(), ViewMode::Form);
        // A lost connection puts back the layout last shown with its
        // records (A) in A's view, not the List of B switched to.
        app.apply(&ctx, Action::SelectLayout(2));
        assert_eq!(app.view(), ViewMode::List);
        app.lose_connection(&DataError::connection_lost("The host went away."));
        assert_eq!(app.w.session.as_ref().unwrap().layout, Some(1));
        assert_eq!(app.view(), ViewMode::Form);
    }

    #[test]
    fn find_requests_add_delete_and_navigate() {
        let mut find = FindState::default();
        assert_eq!(find.len(), 1);
        find.delete();
        assert_eq!(find.len(), 1, "the last request stays");

        find.current_mut().set("Last Name", "Smith");
        find.add(find.current().clone());
        assert_eq!((find.len(), find.current_index()), (2, 1));
        assert_eq!(find.current().get("Last Name"), Some("Smith"));

        find.add(FindRequest::default());
        find.go_to(99);
        assert_eq!(find.current_index(), 2);
        find.delete();
        assert_eq!((find.len(), find.current_index()), (2, 1));
    }

    /// An app with windows 1 (in front), 2 and 3.
    fn three_windows() -> OpenMakerApp {
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        app.windows = vec![windows::Doc::new(2), windows::Doc::new(3)];
        app
    }

    #[test]
    fn working_on_another_window_gives_the_front_back_by_id() {
        let mut app = three_windows();
        assert_eq!(app.with_window(3, |app| app.w.id), Some(3));
        assert_eq!(app.window_ids(), [1, 3, 2]);
        // A window the file does not have.
        assert_eq!(app.with_window(9, |_| ()), None);
        // Another window added meanwhile does not move the front.
        app.with_window(2, |app| app.windows.push(windows::Doc::new(4)));
        assert_eq!(app.w.id, 1);
    }

    #[test]
    fn a_background_window_menu_respects_the_front_files_dialogs() {
        let mut app = three_windows();
        let ctx = egui::Context::default();
        app.w.file_id = 1;
        app.windows[0].file_id = 2;
        app.windows[1].file_id = 2;
        app.database = Some(crate::database::ManageDatabase::new("First".into()));
        app.with_window(3, |app| app.apply(&ctx, Action::SelectWindow(2)));
        assert_eq!(app.w.id, 1);
        assert!(app.database.is_some());
        app.database = None;
        app.workspace = Some(crate::script_workspace::tests::drafted(1));
        app.with_window(3, |app| app.apply(&ctx, Action::SelectWindow(1)));
        assert_eq!(app.w.id, 1);
        let workspace = app.workspace.as_ref().unwrap();
        assert!(workspace.owns(1));
        assert_eq!(
            crate::script_workspace::tests::state(workspace),
            (false, true, None)
        );
        // Selecting the menu's own window can bring it forward too.
        app.with_window(3, |app| app.apply(&ctx, Action::SelectWindow(3)));
        assert_eq!(app.w.id, 3);
        assert!(app.workspace.is_none());
        assert_eq!(app.window_ids().len(), 3);
    }

    #[test]
    fn closing_windows_restores_the_other_files_parked_draft() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.w.file_id = 1;
        app.add_window(3);
        app.windows[0].file_id = 2;
        app.workspace = Some(crate::script_workspace::tests::drafted(1));
        assert!(app.bring_to_front(2));
        // Closing the window that was in front in file 1 keeps its draft
        // with the file's surviving window.
        app.with_window(1, |app| app.apply(&ctx, Action::CloseWindow));
        assert_eq!(app.w.id, 2);
        assert!(!app.window_ids().contains(&1));
        assert!(app.workspace.is_none());
        // Close file 2's only window. File 1 comes back with its draft.
        app.apply(&ctx, Action::CloseWindow);
        assert_eq!(app.w.id, 3);
        let workspace = app.workspace.as_ref().unwrap();
        assert!(workspace.owns(1));
        assert_eq!(
            crate::script_workspace::tests::state(workspace),
            (false, true, None)
        );
    }

    #[test]
    fn security_catalog_replies_belong_to_the_file_and_dialog_request() {
        let mut app = three_windows();
        let ctx = egui::Context::default();
        let (worker, requests) = worker::Worker::capture_jobs();
        app.worker = worker;
        app.w.file_id = 1;
        app.w.session = Some(Session::new(
            Target {
                host: "test".into(),
                file: "First".into(),
                local: None,
            },
            DEFAULT_PAGE_SIZE,
        ));
        app.security = Some(crate::security::ManageSecurity::new(1, "First".into()));
        app.request_security_catalog(&ctx);
        let first = requests.try_recv().unwrap();
        let Request::SecurityCatalog { token: old } = first.request else {
            panic!("expected a security catalog request");
        };
        assert_eq!(first.window, 1);
        app.request_security_catalog(&ctx);
        let next = requests.try_recv().unwrap();
        let Request::SecurityCatalog { token } = next.request else {
            panic!("expected a security catalog request");
        };
        assert_ne!(old, token);
        let refused = |token| Reply::Security {
            token,
            result: Err(DataError::connection_lost("obsolete catalog")),
        };
        app.on_reply(&ctx, refused(old));
        assert!(app.w.connection_lost.is_none());
        app.w.file_id = 2;
        app.request_security_catalog(&ctx);
        assert!(
            requests.try_recv().is_err(),
            "another file cannot refresh the dialog"
        );
        app.on_reply(&ctx, refused(token));
        assert!(app.w.connection_lost.is_none());
        app.w.file_id = 1;
        app.on_reply(&ctx, refused(token));
        assert!(
            app.w.connection_lost.is_some(),
            "the current request reaches its owner"
        );
    }

    /// File 1's Manage Value Lists asks for its catalog and file 2's
    /// dialog replaces it: file 1's late answer, whichever window it comes
    /// back to, must not fill file 2's dialog, nor an answer to a dialog
    /// since closed the one reopened in its place.
    #[test]
    fn a_value_list_reply_fills_only_the_dialog_that_asked_for_it() {
        let mut app = three_windows();
        let ctx = egui::Context::default();
        let (worker, requests) = worker::Worker::capture_jobs();
        app.worker = worker;
        app.w.session = Some(Session::new(
            Target {
                host: "test".into(),
                file: "First".into(),
                local: None,
            },
            DEFAULT_PAGE_SIZE,
        ));
        let ask = |app: &mut OpenMakerApp, file: u64| {
            app.w.file_id = file;
            app.value_lists = Some(crate::value_lists::ManageValueLists::new(
                file,
                "File".into(),
            ));
            app.request_value_lists(&ctx);
            let Request::ValueLists { token } = requests.try_recv().unwrap().request else {
                panic!("expected a value-list catalog request");
            };
            token
        };
        let lost = |token| Reply::ValueLists {
            token,
            result: Err(DataError::connection_lost("an earlier catalog")),
        };
        let first = ask(&mut app, 1);
        let second = ask(&mut app, 2);
        assert_ne!(first, second);
        app.w.file_id = 1;
        app.on_reply(&ctx, lost(first));
        app.w.file_id = 2;
        app.on_reply(&ctx, lost(first));
        assert!(app.w.connection_lost.is_none());
        // Closed and reopened: the earlier answer is stale too.
        let reopened = ask(&mut app, 2);
        app.on_reply(&ctx, lost(second));
        assert!(app.w.connection_lost.is_none());
        app.on_reply(&ctx, lost(reopened));
        assert!(
            app.w.connection_lost.is_some(),
            "the current request reaches its dialog"
        );
    }

    #[test]
    fn closing_the_file_or_the_front_window_from_another_window_does_not_panic() {
        let mut app = three_windows();
        // Window 2 closes the front window: window 2 stays in front.
        app.with_window(2, |app| app.remove_window(1));
        assert_eq!(app.window_ids(), [2, 3]);
        // Window 3 empties the file's windows.
        app.with_window(3, |app| {
            app.windows.clear();
            app.w = windows::Doc::new(windows::FIRST);
        });
        assert_eq!(app.window_ids(), [windows::FIRST]);
    }

    /// Window `id` on a one-field layout showing records named `names`,
    /// the first current, editable.
    fn window_with_records(id: u32, names: &[&str]) -> windows::Doc {
        let mut session = Session::new(
            Target {
                host: "host".into(),
                file: "Tasks.fmp12".into(),
                local: None,
            },
            DEFAULT_PAGE_SIZE,
        );
        let key = session.select_layout(1);
        let page = om_data::RecordPage {
            versions: Default::default(),
            fields: vec![om_data::Field {
                name: "Name".into(),
                kind: om_data::FieldKind::Text,
            }],
            records: names
                .iter()
                .enumerate()
                .map(|(i, name)| om_data::Record {
                    id: i as i64 + 1,
                    values: vec![Some((*name).to_owned())],
                })
                .collect(),
            total: names.len() as u64,
        };
        session.accept_page(key, Ok(page)).unwrap();
        let mut doc = windows::Doc::new(id);
        doc.session = Some(session);
        doc.document.capabilities.update = true;
        doc
    }

    /// Window 1 in front on "Ada", window 2 behind it on "Bob" of its own
    /// found set "Bob", "Cy".
    pub(super) fn two_record_windows() -> OpenMakerApp {
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        app.w = window_with_records(1, &["Ada"]);
        app.windows = vec![window_with_records(2, &["Bob", "Cy"])];
        app
    }

    /// Records > Show All Records and Unsort are on only when they would
    /// change the found set, as in FileMaker Pro 26.1.1 (script-runtime.md
    /// 6.2): Show All for a set that leaves records out, Unsort for a
    /// sorted one, each whatever the other condition is. The shortcuts
    /// follow the menu, so a disabled Show All commits nothing.
    #[test]
    fn show_all_and_unsort_need_a_found_set_they_would_change() {
        use crate::menu_record::{Recorder, Row};
        use om_data::found::FoundSet;
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let menu_item = |app: &OpenMakerApp, item: &str| {
            let mut state = None;
            app.with_menu_context(&ctx, true, false, None, |context| {
                menubar::menus(context, &mut Vec::new(), &mut |title, rows| {
                    if title != "Records" {
                        return;
                    }
                    let mut chosen = None;
                    let mut menu = Recorder::new(title.into(), &mut chosen, true, false);
                    rows(&mut menu);
                    for row in menu.rows {
                        match row {
                            Row::Item { label, enabled, .. } if label == item => {
                                state = Some(enabled);
                            }
                            _ => {}
                        }
                    }
                });
            });
            state.unwrap()
        };
        let records_menu =
            |app: &OpenMakerApp| (menu_item(app, "Show All Records"), menu_item(app, "Unsort"));
        let pressed = |app: &OpenMakerApp, key, step| {
            let mut actions = Vec::new();
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                }],
                ..Default::default()
            };
            ctx.run_ui(input, |ui| app.shortcuts(ui, &mut actions))
                .drop_without_applying_deltas();
            actions.contains(&Action::Step(step, 0))
        };
        let command_j = |app: &OpenMakerApp| pressed(app, Key::J, steps::SHOW_ALL);
        let set = |found, sorted, partial| {
            Some(FoundSet {
                found,
                total: 2,
                sorted,
                partial,
            })
        };
        // (found set, Show All, Unsort); None: its size not read yet.
        for (found_set, show_all, unsort) in [
            (set(2, false, false), false, false),
            (set(1, false, true), true, false),
            (set(2, true, false), false, true),
            (set(1, true, true), true, true),
            // Go to List of Records naming a record twice: the table's
            // count, and a record left out.
            (set(2, false, true), true, false),
            (None, true, true),
        ] {
            app.w.found_set = found_set;
            assert_eq!(records_menu(&app), (show_all, unsort), "{found_set:?}");
            assert_eq!(command_j(&app), show_all, "{found_set:?}");
        }

        // Another layout of the table keeps its found set. Another
        // table's is unknown until its page tells it: Show All is on, and
        // Unsort waits for a record, as Omit and Sort do.
        let mut schema = om_data::host::CalcSchema::new("Contacts", om_data::calc::Locale::en_us());
        schema.add_table(0x8001, "Contacts");
        schema.add_table(0x8002, "Tasks");
        for (layout, occurrence, table) in [
            (1, 0xd00001, 0x8001),
            (2, 0xd00002, 0x8001),
            (3, 0xd00003, 0x8002),
        ] {
            schema.add_occurrence(occurrence, format!("Occurrence {layout}"), table);
            schema.add_layout(layout, format!("Layout {layout}"), Some(occurrence));
        }
        app.w.calcs.set_schema(Some(std::sync::Arc::new(schema)));
        let full = set(2, false, false);
        app.w.found_set = full;
        app.apply(&ctx, Action::SelectLayout(2));
        assert_eq!(app.w.found_set, full);
        app.apply(&ctx, Action::SelectLayout(3));
        assert_eq!(app.w.found_set, None);
        assert_eq!(records_menu(&app), (true, false), "no page yet");
        assert!(command_j(&app));
        // A script's found set is the table it leaves the window on; with
        // none, the table left's goes.
        let script_goes_to = |app: &mut OpenMakerApp, layout, found_set| {
            let mut state = app.window_state();
            state.layout = Some(layout);
            let update = crate::scripting::WindowUpdate {
                file: app.w.file_id,
                state,
                data_changed: false,
                refreshed: false,
                objects: Vec::new(),
                scroll: Vec::new(),
                fronted: Vec::new(),
                originals: Default::default(),
                found_set,
                background: false,
            };
            app.apply_window(&ctx, update);
        };
        let found = set(1, true, true);
        script_goes_to(&mut app, 1, Some(found));
        assert_eq!(app.w.found_set, found);
        script_goes_to(&mut app, 3, None);
        assert_eq!(app.w.found_set, None);

        // A list row's page tells the found set too, while the current
        // record stays on the first page: another user added a record the
        // sorted 50 leave out. A range asked for before a reload does not.
        let names: Vec<String> = (1..=25).map(|n| format!("Row {n}")).collect();
        app.w = window_with_records(1, &names.iter().map(String::as_str).collect::<Vec<_>>());
        let session = app.w.session.as_mut().unwrap();
        session.page.as_mut().unwrap().data.total = 50;
        let stale = session.request_range(30).unwrap();
        let primary = session.refresh();
        let range = session.request_range(30).unwrap();
        app.w.found_set = Some(FoundSet {
            found: 50,
            total: 50,
            sorted: true,
            partial: false,
        });
        let grown = Some(FoundSet {
            found: 50,
            total: 51,
            sorted: true,
            partial: true,
        });
        let epoch = app.epoch;
        let row_page = |key| worker::Response {
            epoch,
            window: 1,
            reply: Reply::Records {
                key,
                result: Ok(om_data::RecordPage {
                    versions: Default::default(),
                    fields: vec![om_data::Field {
                        name: "Name".into(),
                        kind: om_data::FieldKind::Text,
                    }],
                    records: (26..=50)
                        .map(|id| om_data::Record {
                            id,
                            values: vec![Some(format!("Row {id}"))],
                        })
                        .collect(),
                    total: 50,
                }),
                found: grown,
                no_access: Default::default(),
                generation: None,
            },
        };
        app.on_response(&ctx, row_page(stale));
        assert_eq!(records_menu(&app), (false, true), "range before a reload");
        app.on_response(&ctx, row_page(range));
        assert_eq!(app.w.found_set, grown);
        let session = app.w.session.as_ref().unwrap();
        assert_eq!((session.current, session.pending), (0, primary));
        assert_eq!(records_menu(&app), (true, true));
        assert!(command_j(&app));

        // Omit Record and Sort Records, and Command-T and Command-S, need
        // a record.
        for (names, on) in [(&["Ada"][..], true), (&[][..], false)] {
            app.w = window_with_records(1, names);
            assert_eq!(menu_item(&app, "Omit Record"), on);
            assert_eq!(menu_item(&app, "Sort Records..."), on);
            assert_eq!(pressed(&app, Key::T, steps::OMIT_RECORD), on);
            assert_eq!(pressed(&app, Key::S, steps::SORT_RECORDS), on);
        }
    }

    #[test]
    fn delete_record_needs_the_record_the_confirmation_will_name() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.w.record_capabilities.delete = true;
        // A script appended a second record. The old page still gives a
        // positive found count while the new record is on its way.
        let session = app.w.session.as_mut().unwrap();
        session.current = 1;
        let key = session.refresh().unwrap();
        assert_eq!(session.total(), Some(1));
        assert!(!app.browse_commands().allows(steps::DELETE_RECORD));
        assert!(app.browse_commands().allows(steps::DELETE_ALL));

        let session = app.w.session.as_mut().unwrap();
        let mut page = session.page.as_ref().unwrap().data.clone();
        page.records.push(om_data::Record {
            id: 17,
            values: vec![Some("New".into())],
        });
        page.total = 2;
        session.accept_page(key, Ok(page)).unwrap();
        assert!(app.browse_commands().allows(steps::DELETE_RECORD));
        app.apply(&ctx, Action::DeleteRecord);
        assert_eq!(app.w.delete_record, Some((1, 17)));

        // A script changes the order while the question is open. The
        // previous page still draws record 17 in the second position.
        let (worker, jobs) = worker::Worker::capture_jobs();
        app.worker = worker;
        let session = app.w.session.as_mut().unwrap();
        let key = session.refresh().unwrap();
        let mut reordered = session.page.as_ref().unwrap().data.clone();
        reordered.records.swap(0, 1);
        assert_eq!(session.current_record().unwrap().1.id, 17);
        app.apply(&ctx, Action::ConfirmDeleteRecord);
        assert!(app.w.delete_record.is_none());
        assert!(jobs.try_recv().is_err());
        assert!(!app.browse_commands().allows(steps::DELETE_RECORD));
        assert!(app.browse_commands().allows(steps::DELETE_ALL));
        app.apply(&ctx, Action::DeleteRecord);
        assert!(app.w.delete_record.is_none());

        let session = app.w.session.as_mut().unwrap();
        session.accept_page(key, Ok(reordered)).unwrap();
        assert!(app.browse_commands().allows(steps::DELETE_RECORD));
        app.apply(&ctx, Action::DeleteRecord);
        assert_eq!(app.w.delete_record, Some((1, 1)));
    }

    #[test]
    fn preparing_field_entry_preserves_the_script_edit_on_another_record() {
        let ctx = egui::Context::default();
        for in_flight in [true, false] {
            let mut app = two_record_windows();
            let (worker, jobs) = worker::Worker::capture_jobs();
            app.worker = worker;
            let doc = &mut app.w.document;
            doc.capabilities.prepare_edit = true;
            doc.set_field(app.w.session.as_ref().unwrap(), "Name", "typed".into())
                .unwrap();
            // Treat the input as a fresh keystroke needing preparation.
            doc.forget_edit_preparations(1, 1);
            if in_flight {
                app.prepare_record_edits(&ctx, true);
            }
            let mut edit = crate::scripting::Uncommitted::default();
            edit.cells.insert(1, Some("keep".into()));
            app.w.uncommitted = Some((1, 17, edit));
            if in_flight {
                let Request::PrepareRecordEdit(token, request) = jobs.try_recv().unwrap().request
                else {
                    panic!("expected a preparation request");
                };
                app.on_reply(
                    &ctx,
                    Reply::RecordEditPrepared(
                        token,
                        request,
                        Ok(om_data::EditPreparation::Prepared),
                    ),
                );
            } else {
                app.prepare_record_edits(&ctx, true);
            }
            assert!(jobs.try_recv().is_err());
            let (layout, record, open) = app.w.uncommitted.as_ref().unwrap();
            assert_eq!((*layout, *record), (1, 17));
            assert_eq!(open.cells[&1].as_deref(), Some("keep"));
            assert!(app.w.document.failed_edit());
            assert!(app
                .w
                .document
                .changes(app.w.session.as_ref().unwrap())
                .is_empty());
            assert!(app.error().is_some_and(|message| message.contains("17")));

            app.retain_drafts(&ctx);
            app.apply(&ctx, Action::DiscardEntryCandidates);
            app.retain_drafts(&ctx);
            assert!(jobs.try_iter().any(|job| {
                matches!(job.request, Request::ReleaseRecords(keys) if keys == [(1, 1)])
            }));
            assert_eq!(app.w.uncommitted.as_ref().unwrap().1, 17);
        }
    }

    /// File > Open's and Create New's system panels: a chosen file opens,
    /// or is made and opens, as from OpenMaker's own choosers; with no
    /// panel after all (no portal on the session bus) those choosers ask;
    /// a name already taken replaces nothing and says so in an alert.
    #[test]
    fn a_file_panels_answer_opens_creates_or_asks_in_the_apps_chooser() {
        use crate::file_panel::{Answer, FilePanel};
        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        let answer = |app: &mut OpenMakerApp, launch: Launch, answer: Answer| {
            app.file_panel = Some((launch, false, FilePanel::answered(answer)));
            app.file_panel_answered(&ctx);
            assert!(app.file_panel.is_none());
        };
        let chosen = |path: std::path::PathBuf| Answer::Chosen {
            path,
            asking: false,
        };
        let tasks = std::path::PathBuf::from("/nowhere/Tasks.fmp12");
        answer(
            &mut app,
            Launch::OpenFile { asking: false },
            chosen(tasks.clone()),
        );
        assert_eq!(app.status, ConnectStatus::Connecting);
        let opening = app.opening.as_ref().and_then(|o| o.target.local.as_ref());
        assert_eq!(opening, Some(&tasks));

        // The panel is modeless: an answer that comes once a file is opening
        // makes no file.
        let folder = tempfile::tempdir().unwrap();
        answer(
            &mut app,
            Launch::CreateNew,
            chosen(folder.path().join("Late")),
        );
        assert!(!folder.path().join("Late.fmp12").exists());
        app.status = ConnectStatus::Idle;
        app.opening = None;

        answer(
            &mut app,
            Launch::OpenFile { asking: false },
            Answer::Canceled,
        );
        assert!(app.opening.is_none() && app.open_file.is_none() && app.create_new.is_none());
        answer(
            &mut app,
            Launch::OpenFile { asking: false },
            Answer::Unavailable,
        );
        assert!(app.open_file.take().is_some());
        // Shift held as File > Open was chosen goes on to OpenMaker's own
        // chooser when no panel can be shown.
        app.file_panel = Some((
            Launch::OpenFile { asking: true },
            true,
            FilePanel::answered(Answer::Unavailable),
        ));
        app.file_panel_answered(&ctx);
        assert!(app.open_file.take().is_some() && std::mem::take(&mut app.open_file_asking));
        answer(&mut app, Launch::CreateNew, Answer::Unavailable);
        assert!(app.create_new.take().is_some());

        // Named without its extension, the file is made with it.
        answer(
            &mut app,
            Launch::CreateNew,
            chosen(folder.path().join("New")),
        );
        let made = folder.path().join("New.fmp12");
        assert!(made.is_file());
        assert_eq!(app.database_after_open.as_deref(), Some(made.as_path()));
        assert!(app.error.is_none());
        let bytes = std::fs::read(&made).unwrap();
        app.status = ConnectStatus::Idle;
        app.opening = None;
        answer(&mut app, Launch::CreateNew, chosen(made.clone()));
        assert!(app
            .error
            .as_deref()
            .is_some_and(|error| error.contains("already exists")));
        assert_eq!(std::fs::read(&made).unwrap(), bytes);
    }

    /// Home's and the File menu's file commands close the front file first,
    /// and nothing while another file is open or a layout has unsaved
    /// changes. With no file open, none starts over Create New's sheet or
    /// File > Open's chooser, whose rows the File menu shows disabled.
    #[test]
    fn a_launch_command_closes_the_front_file_only_when_nothing_else_is_lost() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.launcher = Launcher::Home;
        app.w.file_id = 1;
        app.windows[0].file_id = 2;
        app.windows[0].hidden = true;
        app.apply(&ctx, Action::ShowHosts);
        assert_eq!(app.error.as_deref(), Some(OTHER_FILES_OPEN));
        assert_eq!(app.windows.len(), 1);
        assert!(app.w.session.is_some() && app.launch_after_close.is_none());

        // Behind a blank Home, the hidden file refuses a command that
        // would open a file; showing a list of Home opens nothing.
        let front = std::mem::replace(&mut app.w, windows::Doc::new(windows::FIRST));
        app.error = None;
        app.apply(
            &ctx,
            Action::OpenSaved(crate::file_history::SavedFile::Local {
                path: "/nowhere/Other.fmp12".into(),
            }),
        );
        assert_eq!(app.error.as_deref(), Some(OTHER_FILES_OPEN));
        assert!(app.opening.is_none() && app.status == ConnectStatus::Idle);
        app.error = None;
        app.apply(&ctx, Action::ShowHome(app.file_history.tab()));
        assert!(app.error.is_none());
        app.w = front;

        // A second window of the same file, with a layout save under way.
        app.error = None;
        app.windows[0].file_id = 1;
        app.windows[0].layout_workspace.saving = true;
        app.apply(&ctx, Action::ShowHosts);
        assert_eq!(app.error.as_deref(), Some(LAYOUT_UNSAVED));
        assert!(app.w.session.is_some() && app.launch_after_close.is_none());

        // The connection lost, with a change the window holds: closing for
        // Show Recent would lose it, so nothing closes.
        app.windows[0].layout_workspace.saving = false;
        app.error = None;
        app.w.connection_lost = Some("gone".into());
        app.w
            .document
            .put_draft(1, 1, "Name", "Ada".into(), "Ada Lovelace".into());
        app.apply(&ctx, Action::ShowHome(crate::file_history::Tab::Recent));
        assert_eq!(app.error.as_deref(), Some(LOST_EDITS));
        assert!(app.w.session.is_some() && app.launch_after_close.is_none());
        assert_eq!(app.w.document.unsaved(), 1);
        app.w.connection_lost = None;
        app.w.document = Default::default();

        // Without Home, Show Recent has nothing to show and closes nothing.
        app.error = None;
        app.launcher = Launcher::Network;
        app.apply(&ctx, Action::ShowHome(crate::file_history::Tab::Recent));
        assert!(app.error.is_none() && app.w.session.is_some() && app.closing.is_none());
        app.launcher = Launcher::Home;

        app.error = None;
        app.apply(&ctx, Action::ShowHosts);
        for _ in 0..3 {
            ctx.run_ui(egui::RawInput::default(), |ui| app.show(ui))
                .drop_without_applying_deltas();
        }
        assert!(app.w.session.is_none(), "{:?}", app.error);
        assert!(app.windows.is_empty());
        assert!(app.home.on_hosts());

        // File > Create New... and Open... as the File menu shows them.
        let launch_rows = |app: &OpenMakerApp| {
            use crate::menu_record::{Recorder, Row};
            let mut enabled = Vec::new();
            app.with_menu_context(&ctx, true, true, None, |context| {
                menubar::menus(context, &mut Vec::new(), &mut |title, rows| {
                    if title != "File" {
                        return;
                    }
                    let mut chosen = None;
                    let mut file = Recorder::new(title.into(), &mut chosen, true, false);
                    rows(&mut file);
                    enabled.extend(file.rows.into_iter().filter_map(|row| match row {
                        Row::Item { label, enabled, .. }
                            if label == om_data::new_file::CREATE_FILE_LABEL
                                || label == "Open..." =>
                        {
                            Some(enabled)
                        }
                        _ => None,
                    }));
                });
            });
            enabled
        };
        assert_eq!(launch_rows(&app), [true, true]);
        // Over Create New's sheet, neither Open nor another launch starts a
        // second dialog, and the other way round.
        app.apply(&ctx, Action::ShowCreateNew);
        assert!(app.create_new.is_some());
        assert_eq!(launch_rows(&app), [false, false]);
        app.apply(&ctx, Action::ShowOpenFile);
        app.apply(&ctx, Action::OpenNetworkFile(String::new()));
        assert!(app.open_file.is_none() && app.network.is_none());
        app.create_new = None;
        app.apply(&ctx, Action::ShowOpenFile);
        assert!(app.open_file.is_some());
        assert_eq!(launch_rows(&app), [false, false]);
        app.apply(&ctx, Action::ShowCreateNew);
        assert!(app.create_new.is_none() && app.open_file.is_some());
    }

    /// File > Close closes the windows its file had when it began, one at
    /// a time, whichever window a close trigger brings to the front, and
    /// stops at a window of the file a close trigger opened since, a card
    /// too, which stays open with its edits: when the close goes on
    /// directly and when a trigger's held close goes on (`resume_held`).
    #[test]
    fn file_close_goes_through_the_windows_it_began_with_and_stops_at_new_ones() {
        let ctx = egui::Context::default();
        let close = |app: &OpenMakerApp| {
            scripts::Held::Action(app.scoped_close_action(Action::CloseWindow), 1)
        };
        let mut app = two_record_windows();
        app.w.file_id = 1;
        app.windows[0].file_id = 1;
        let mut other = window_with_records(3, &["Zed"]);
        other.file_id = 2;
        app.windows.push(other);
        // As a trigger leaves it: File > Close began with windows 1 and 2,
        // and file 2's window, which the trigger opened, is in front.
        app.closing = Some(Closing {
            id: 0,
            file: 1,
            windows: vec![1, 2],
            quit: false,
            quiet: false,
        });
        let front = app.windows.len() - 1;
        std::mem::swap(&mut app.w, &mut app.windows[front]);
        app.with_window(1, |app| app.apply(&ctx, Action::CloseWindow));
        assert_eq!(app.window_ids(), [3]);
        assert!(app.w.session.is_some() && app.closing.is_none());

        // Window 2 came from a close trigger after File > Close began: the
        // close stops past the windows it began with, and at one a trigger
        // opened, leaving it open with whatever it holds.
        for closed in [1, 2] {
            let mut app = two_record_windows();
            app.w.file_id = 1;
            app.windows[0].file_id = 1;
            app.closing = Some(Closing {
                id: 0,
                file: 1,
                windows: vec![1],
                quit: false,
                quiet: false,
            });
            app.with_window(closed, |app| app.apply(&ctx, Action::CloseWindow));
            assert_eq!(app.window_ids(), [3 - closed], "closed {closed}");
            assert!(
                app.w.session.is_some() && app.closing.is_none(),
                "closed {closed}"
            );
        }

        // Window 1's OnWindowClose opened a card on it and let the close
        // go on: the card is not one the close began with, so the close
        // stops there rather than close the card without its own triggers.
        let mut app = two_record_windows();
        app.windows[0].file_id = app.w.file_id;
        app.closing = Some(app.closing_front(false));
        app.add_window(4);
        app.windows[1].style = crate::scripting::WindowStyle::Card(crate::scripting::Card {
            parent: 1,
            dim: true,
            close: true,
            left: None,
            top: None,
            width: None,
            height: None,
        });
        app.resume_held(&ctx, 1, close(&app), true, None);
        assert_eq!(app.window_ids(), [1, 4, 2]);
        assert!(app.closing.is_none());

        // Window 1's OnWindowClose closed window 1 itself (Close Window):
        // a close it let go on goes on with window 2 and closes the file,
        // and one it stopped ends there.
        for proceed in [true, false] {
            let mut app = two_record_windows();
            app.windows[0].file_id = app.w.file_id;
            app.closing = Some(app.closing_front(false));
            app.remove_window(1);
            app.resume_held(&ctx, 1, close(&app), proceed, None);
            assert_eq!(app.w.session.is_none(), proceed, "proceed {proceed}");
            assert!(app.closing.is_none(), "proceed {proceed}");
        }

        // The close's commit finds nothing left to save (an approving
        // OnRecordCommit reverted the record): the close goes on.
        let mut app = two_record_windows();
        app.windows[0].file_id = app.w.file_id;
        app.closing = Some(app.closing_front(false));
        app.w.deferred_action = Some(Action::CloseWindow);
        app.apply(&ctx, Action::CommitRecord);
        assert!(app.docs().all(|doc| doc.session.is_none()));
        assert!(app.closing.is_none());

        // File 1's close waits on its trigger while file 2's window is in
        // front: acknowledging file 2's forced disconnect leaves it.
        let mut app = two_record_windows();
        app.w.file_id = 2;
        app.windows[0].file_id = 1;
        let closing = Closing {
            id: 0,
            file: 1,
            windows: vec![2],
            quit: false,
            quiet: false,
        };
        app.closing = Some(closing.clone());
        app.apply(&ctx, Action::CloseDisconnectedFile(2));
        assert_eq!(app.window_ids(), [2]);
        assert_eq!(app.closing, Some(closing));
    }

    /// Quit closes every open file as File > Close does, a hidden one too,
    /// whether it starts from the menu, behind a blank Home or from the
    /// root window's close box; a close trigger's Close File keeps it a
    /// Quit.
    #[test]
    fn quit_closes_every_open_file_hidden_ones_too() {
        for (how, blank, close_box) in [
            ("Quit", false, false),
            ("Quit behind Home", true, false),
            ("Show Window then Quit", true, false),
            ("the close box behind Home", true, true),
            ("Close File during Quit", false, false),
        ] {
            let ctx = egui::Context::default();
            let mut app = two_record_windows();
            app.windows[0].file_id = 1;
            if blank {
                // The second file hides the first, then closes. Home
                // must leave the first window reachable by its id.
                app.w.hidden = true;
                assert!(app.bring_to_front(2));
                app.apply(&ctx, Action::CloseFile);
                assert!(!app.is_open());
                if how == "Show Window then Quit" {
                    app.apply(&ctx, Action::SelectWindow(windows::FIRST));
                    assert!(app.is_open());
                    assert_eq!(app.window_ids(), [windows::FIRST]);
                }
            } else {
                app.windows[0].hidden = true;
            }
            if close_box {
                let mut input = egui::RawInput::default();
                input
                    .viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .events
                    .push(egui::ViewportEvent::Close);
                ctx.run_ui(input, |ui| app.show(ui))
                    .drop_without_applying_deltas();
            } else if how == "Close File during Quit" {
                app.closing = Some(app.closing_front(true));
                app.apply(&ctx, Action::CloseFile);
            } else {
                app.apply(&ctx, Action::Quit);
            }
            assert!(app.docs().all(|doc| doc.session.is_none()), "{how}");
            assert_eq!((app.w.id, app.w.file_id), (windows::FIRST, 0), "{how}");
            assert!(app.quit_ready || app.quit_waiting.is_some(), "{how}");
        }
    }

    fn layout_draft_behind() -> OpenMakerApp {
        let mut app = two_record_windows();
        app.w.file_id = 1;
        let draft = &mut app.windows[0];
        draft.file_id = 1;
        draft.mode = Mode::Layout;
        draft.layout_workspace.stage_field(
            draft.session.as_ref().unwrap(),
            crate::layout_canvas::NewField {
                left: 20.0,
                top: 30.0,
                width: 100.0,
                height: 22.0,
                field: None,
                label: false,
                control: 0,
                value_list: None,
                revision: None,
            },
        );
        app
    }

    #[test]
    fn scripted_close_window_gets_its_answer_behind_a_disconnected_file() {
        use crate::scripting::{Answer, ScriptEvent};
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let (worker, jobs) = worker::Worker::capture_jobs();
        app.worker = worker;
        app.w.file_id = 9;
        app.w.connection_lost = Some("offline".into());
        let epoch = app.epoch;
        let response = |event| worker::Response {
            epoch,
            window: 2,
            reply: Reply::Script(event),
        };
        app.on_response(
            &ctx,
            response(ScriptEvent::CheckCloseWindow {
                id: 7,
                windows: vec![2],
            }),
        );
        assert_eq!(app.script.closing_windows, [2]);
        let job = jobs.try_recv().expect("answer to Close Window");
        assert_eq!(job.window, 2);
        assert!(matches!(
            job.request,
            Request::Answer {
                prompt: 7,
                answer: Answer::CloseWindow(Ok(())),
            }
        ));
        app.on_response(&ctx, response(ScriptEvent::WindowCloseDone));
        assert!(app.script.closing_windows.is_empty());
    }

    #[test]
    fn scripted_close_window_keeps_layout_drafts_and_pending_saves() {
        use om_data::formula::{polish, Expr, Text};
        use std::time::{Duration, Instant};
        let ctx = egui::Context::default();
        for saving in [false, true] {
            let mut app = if saving {
                two_record_windows()
            } else {
                layout_draft_behind()
            };
            let target = &mut app.windows[0];
            target.title = Some("Design".into());
            target.mode = Mode::Layout;
            let mut step = om_data::ScriptStep::new(121);
            step.value = 1;
            step.flags |= om_data::scripts::flag::MENU_SELECTION;
            let literal = polish::encode(&Expr::Text(Text::plain("Design")));
            step.set_calculation(0, Some(&om_data::Calculation::new(None, literal)));
            app.run_command(&ctx, step);
            // The second case starts saving after the worker took its
            // window snapshots but before the desktop answers the check.
            app.windows[0].layout_workspace.saving = saving;
            let deadline = Instant::now() + Duration::from_secs(15);
            while app.script.running && app.script.prompt.is_none() {
                app.poll_worker(&ctx);
                assert!(Instant::now() < deadline, "waiting for Close Window");
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(app.window_ids(), [1, 2]);
            assert!(app.windows[0].layout_unsaved());
            assert_eq!(app.windows[0].layout_workspace.saving, saving);
            assert!(
                app.error()
                    .is_some_and(|text| text.contains(LAYOUT_UNSAVED)),
                "{:?}",
                app.error()
            );
            assert!(app.script.closing_windows.is_empty());
        }
    }

    #[test]
    fn layout_close_protects_drafts_in_affected_windows() {
        let ctx = egui::Context::default();
        let mut app = layout_draft_behind();
        app.apply(&ctx, Action::CloseFile);
        assert_eq!(app.error.as_deref(), Some(LAYOUT_UNSAVED));
        assert_eq!(app.window_ids(), [1, 2]);

        // Quit checks other files, including hidden windows, before closing
        // the clean front file. Closing that file alone is still allowed.
        app.windows[0].file_id = 2;
        app.windows[0].hidden = true;
        app.error = None;
        app.apply(&ctx, Action::Quit);
        assert_eq!(app.error.as_deref(), Some(LAYOUT_UNSAVED));
        assert_eq!(app.docs().filter(|doc| doc.session.is_some()).count(), 2);
        app.windows[0].connection_lost = Some("offline".into());
        app.error = None;
        app.apply(&ctx, Action::Quit);
        assert_eq!(app.error.as_deref(), Some(LAYOUT_OFFLINE));
        app.windows[0].connection_lost = None;
        app.error = None;
        app.apply(&ctx, Action::CloseFile);
        assert!(app.error.is_none());
        assert_eq!(app.docs().filter(|doc| doc.session.is_some()).count(), 1);

        app.with_window(2, |app| app.apply(&ctx, Action::CloseWindow));
        assert_eq!(app.error.as_deref(), Some(LAYOUT_UNSAVED));
        assert!(app.docs().any(|doc| doc.id == 2 && doc.layout_unsaved()));
    }

    #[test]
    fn reverting_a_disconnected_layout_draft_allows_close() {
        check_offline_layout_revert(Mode::Layout);
        check_offline_layout_revert(Mode::Browse);
    }

    fn check_offline_layout_revert(mode: Mode) {
        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        app.w = window_with_records(1, &["Ada"]);
        app.w.mode = Mode::Layout;
        app.w.layout_workspace.stage_field(
            app.w.session.as_ref().unwrap(),
            crate::layout_canvas::NewField {
                left: 20.0,
                top: 30.0,
                width: 100.0,
                height: 22.0,
                field: None,
                label: false,
                control: 0,
                value_list: None,
                revision: None,
            },
        );
        let commands = |app: &OpenMakerApp| {
            use crate::menu_record::{Recorder, Row};
            let mut items = Vec::new();
            app.with_menu_context(&ctx, true, true, None, |context| {
                menubar::menus(context, &mut Vec::new(), &mut |title, rows| {
                    if title == "Layouts" {
                        let mut chosen = None;
                        let mut menu = Recorder::new(title.into(), &mut chosen, false, false);
                        rows(&mut menu);
                        items = menu.rows;
                    }
                });
            });
            let enabled = |name: &str| {
                items.iter().any(
                    |row| matches!(row, Row::Item { label, enabled: true, .. } if label == name),
                )
            };
            (enabled("Save Layout"), enabled("Revert Layout"))
        };
        assert_eq!(commands(&app), (true, true));
        // A script can leave the draft in Browse before the host disconnects.
        app.w.mode = mode;
        if mode == Mode::Browse {
            assert_eq!(commands(&app), (false, false));
        }
        app.lose_connection(&DataError::new("Connection lost"));
        assert!(app.w.connection_lost.is_some());
        assert_eq!(commands(&app), (false, true));
        app.apply(&ctx, Action::CloseWindow);
        assert_eq!(app.error.as_deref(), Some(LAYOUT_OFFLINE));
        assert!(app.w.session.is_some() && app.layout_unsaved());

        app.apply(&ctx, Action::DismissAlert);
        app.apply(&ctx, Action::RevertLayout);
        assert!(!app.layout_unsaved());
        assert!(app.w.session.is_some());
        assert_eq!(commands(&app), (false, false));
        app.apply(&ctx, Action::CloseWindow);
        assert!(app.w.session.is_none());
        assert!(app.error.is_none());
    }

    #[test]
    fn layout_close_rechecks_the_file_after_a_deferred_commit() {
        let ctx = egui::Context::default();
        for repeat in [Action::CloseFile, Action::CloseWindow] {
            let mut app = two_record_windows();
            app.windows[0].file_id = app.w.file_id;
            app.closing = Some(app.closing_front(false));
            app.w.deferred_action = Some(app.scoped_close_action(Action::CloseWindow));
            app.w.document.pending = true;
            app.windows[0].layout_workspace.saving = true;

            app.with_window(2, |app| app.apply(&ctx, repeat));
            assert_eq!(app.error.as_deref(), Some(LAYOUT_UNSAVED));
            assert!(app.closing.is_some());

            app.w.document.pending = false;
            let deferred = app.w.deferred_action.take().unwrap();
            app.resume_saved_action(&ctx, deferred);
            assert_eq!(app.window_ids(), [1, 2]);
            assert!(app.closing.is_none());
            assert!(app.windows[0].layout_workspace.saving);
        }
    }

    #[test]
    fn layout_close_continuation_does_not_outlive_its_file_close() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.w.file_id = 1;
        app.windows[0].file_id = 1;
        let mut other = window_with_records(3, &["Zed"]);
        other.file_id = 2;
        app.windows.push(other);

        app.closing = Some(app.closing_front(false));
        let deferred = app.scoped_close_action(Action::CloseWindow);
        app.w.deferred_action = Some(deferred.clone());
        let held_commit = app.scoped_close_action(Action::CommitRecord);
        app.w.document.pending = true;
        app.windows[0].layout_workspace.saving = true;
        app.with_window(3, |app| app.apply(&ctx, Action::CloseFile));
        assert_eq!(app.window_ids(), [1, 2]);
        assert!(app.closing.is_none());

        app.w.document.pending = false;
        app.resume_saved_action(&ctx, deferred.clone());
        assert_eq!(app.window_ids(), [1, 2]);
        assert!(app.windows[0].layout_workspace.saving);

        // Another close of the original file cannot adopt that action,
        // including while its own close trigger is still running.
        app.windows[0].layout_workspace.saving = false;
        let replacement = app.closing_front(false);
        app.closing = Some(replacement.clone());
        app.script.running = true;
        app.resume_saved_action(&ctx, deferred.clone());
        assert_eq!(app.window_ids(), [1, 2]);
        assert_eq!(app.closing.as_ref(), Some(&replacement));

        let replacement_action = Action::ContinueCloseWindow(replacement.id);
        app.w.deferred_action = Some(replacement_action.clone());
        app.resume_held(&ctx, 1, scripts::Held::Action(held_commit, 1), false, None);
        assert_eq!(app.closing.as_ref(), Some(&replacement));
        assert_eq!(app.w.deferred_action, Some(replacement_action));

        // An old save's refusal cannot cancel the replacement either.
        let refuse_save = |app: &mut OpenMakerApp, deferred| {
            app.w.deferred_action = Some(deferred);
            app.on_response(
                &ctx,
                worker::Response {
                    epoch: app.epoch,
                    window: app.w.id,
                    reply: Reply::Updated {
                        layout_id: 1,
                        record_id: 1,
                        result: Err(DataError::new("refused")),
                    },
                },
            );
        };
        refuse_save(&mut app, deferred);
        assert_eq!(app.closing, Some(replacement.clone()));
        refuse_save(&mut app, Action::ContinueCloseWindow(replacement.id));
        assert!(app.closing.is_none());
    }

    /// While a script runs or pauses, Escape on the app's alert (a pause's
    /// message, a waiting alert) dismisses the alert, as Return does, and
    /// does not reach the script; neither do the repeats of the held key.
    /// A new Escape, and Command-period even with the alert up, stop it
    /// (#859).
    #[test]
    fn escape_on_an_alert_during_a_script_dismisses_the_alert() {
        let key = |key: Key, repeat: bool, modifiers: Modifiers| egui::RawInput {
            events: vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat,
                    modifiers,
                },
            ],
            ..Default::default()
        };
        let alert = || Some("The layout menus of \"Peer\" could not be read.".to_owned());
        for paused in [false, true] {
            let ctx = egui::Context::default();
            let mut app = two_record_windows();
            app.script.running = true;
            let pause = paused.then_some(scripts::PausedScript {
                owner: app.w.id,
                seconds: None,
                allow_abort: true,
            });
            app.script.paused = pause;
            app.error = alert();
            ctx.run_ui(key(Key::Escape, false, Modifiers::NONE), |ui| app.show(ui))
                .drop_without_applying_deltas();
            assert_eq!(app.error, None, "paused={paused}");
            assert_eq!(app.script.paused, pause, "paused={paused}");
        }
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.script.running = true;
        app.error = alert();
        let frame = |app: &mut OpenMakerApp, input| {
            ctx.run_ui(input, |ui| app.show(ui))
                .drop_without_applying_deltas();
        };
        frame(&mut app, key(Key::Escape, false, Modifiers::NONE));
        assert_eq!(app.error, None);
        // The held key's repeats neither dismiss the next alert nor stop
        // the script.
        app.error = alert();
        frame(&mut app, key(Key::Escape, true, Modifiers::NONE));
        assert!(app.error.is_some(), "the next alert stays");
        app.error = None;
        frame(&mut app, key(Key::Escape, true, Modifiers::NONE));
        assert!(!app.worker.abort_asked(), "the held key's repeat");
        // egui reads a press of a key it holds down as a repeat: the key
        // is released first.
        let mut again = key(Key::Escape, false, Modifiers::NONE);
        again.events.insert(
            1,
            egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        );
        frame(&mut app, again);
        assert!(app.worker.abort_asked(), "a new press");
        let mut app = two_record_windows();
        app.script.running = true;
        app.error = alert();
        frame(&mut app, key(Key::Period, false, Modifiers::COMMAND));
        assert!(app.worker.abort_asked(), "Command-period");
        assert!(app.error.is_some(), "the alert stays");
    }

    /// Quit while File > Close waits on a close trigger, from the menu or
    /// the root close box, makes that close a Quit: the trigger's veto
    /// still keeps the file open, and its approval quits. While a script
    /// runs with no close under way, Quit waits for it.
    #[test]
    fn quit_waits_for_a_pending_close_and_a_running_script() {
        for (how, close_box, proceed) in [
            ("menu, veto", false, false),
            ("close box, veto", true, false),
            ("menu, approval", false, true),
        ] {
            let ctx = egui::Context::default();
            let mut app = two_record_windows();
            app.windows[0].file_id = app.w.file_id;
            app.closing = Some(app.closing_front(false));
            let close = scripts::Held::Action(app.scoped_close_action(Action::CloseWindow), 1);
            app.script.running = true;
            if close_box {
                let mut input = egui::RawInput::default();
                input
                    .viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .events
                    .push(egui::ViewportEvent::Close);
                ctx.run_ui(input, |ui| app.show(ui))
                    .drop_without_applying_deltas();
            } else {
                app.apply(&ctx, Action::Quit);
            }
            assert_eq!(app.window_ids(), [1, 2], "{how}");
            assert!(app.closing.as_ref().is_some_and(|c| c.quit), "{how}");
            // The trigger ends.
            app.script.running = false;
            app.resume_held(&ctx, 1, close, proceed, None);
            let quit = app.quit_ready || app.quit_waiting.is_some();
            assert_eq!(quit, proceed, "{how}");
            assert_eq!(app.w.session.is_none(), proceed, "{how}");
            assert!(app.closing.is_none(), "{how}");
        }

        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.script.running = true;
        app.apply(&ctx, Action::Quit);
        assert_eq!(app.window_ids(), [1, 2]);
        assert!(app.closing.is_none() && app.quit_waiting.is_none() && !app.quit_ready);

        // Quit with a close left waiting on nothing begins at once.
        let mut stale = two_record_windows();
        stale.closing = Some(stale.closing_front(false));
        stale.apply(&ctx, Action::Quit);
        assert!(stale.quit_ready || stale.quit_waiting.is_some());

        // A script's Exit Application drops a command waiting for the
        // close, as Quit does.
        app.launch_after_close = Some((Launch::Hosts, app.w.file_id));
        app.on_script_event(&ctx, crate::scripting::ScriptEvent::Quit);
        assert!(app.launch_after_close.is_none());
    }

    #[test]
    fn layout_selection_shortcuts_keep_text_focus_and_stage_moves_until_save() {
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        app.w = window_with_records(1, &["Ada"]);
        app.w.mode = Mode::Layout;
        let session = app.w.session.as_mut().unwrap();
        let old_frame = om_data::GeomRect {
            left: 20.0,
            top: 30.0,
            right: 40.0,
            bottom: 60.0,
        };
        session.geometry = crate::session::Geometry::Loaded(om_data::LayoutGeometry {
            objects: vec![om_data::ObjectGeom {
                key: 1,
                movable: true,
                rect: old_frame,
                selection: om_data::layout_selection::Target::Object(
                    om_layout::ObjectKind::Rectangle,
                ),
                ..Default::default()
            }],
            revision: Some([1; 32]),
            ..Default::default()
        });
        app.w.layout_workspace.stage_field(
            session,
            crate::layout_canvas::NewField {
                left: 50.0,
                top: 30.0,
                width: 20.0,
                height: 30.0,
                field: None,
                label: false,
                control: 0,
                value_list: None,
                revision: Some([1; 32]),
            },
        );
        let ctx = egui::Context::default();
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let input = || egui::RawInput {
            events: vec![
                key(Key::A, Modifiers::COMMAND),
                key(Key::ArrowRight, Modifiers::NONE),
                key(
                    Key::ArrowRight,
                    if cfg!(target_os = "macos") {
                        Modifiers::ALT
                    } else {
                        Modifiers::NONE
                    },
                ),
                key(Key::ArrowUp, Modifiers::SHIFT),
                key(Key::ArrowLeft, Modifiers::CTRL),
            ],
            ..Default::default()
        };
        let mut text = String::from("Layout text");
        let editor = Id::unique("layout-test-text");
        let mut frame = |app: &mut OpenMakerApp, input, edit| {
            ctx.run_ui(input, |ui| {
                let mut actions = Vec::new();
                app.shortcuts(ui, &mut actions);
                if edit {
                    ui.add(egui::TextEdit::singleline(&mut text).id(editor))
                        .request_focus();
                }
                for action in actions {
                    app.apply(ui.ctx(), action);
                }
            })
            .drop_without_applying_deltas();
        };
        frame(&mut app, egui::RawInput::default(), true);
        frame(&mut app, input(), true);
        let session = app.w.session.as_ref().unwrap();
        assert_eq!(app.w.layout_workspace.selection_count(session), 1);
        assert!(app.w.layout_workspace.moved().frames.is_empty());
        assert_eq!(app.w.layout_workspace.new_field().unwrap().left, 50.0);
        assert_eq!(app.w.layout_workspace.new_field().unwrap().top, 30.0);

        ctx.memory_mut(|m| m.surrender_focus(editor));
        frame(&mut app, input(), false);
        let session = app.w.session.as_ref().unwrap();
        assert_eq!(app.w.layout_workspace.selection_count(session), 2);
        assert_eq!(app.w.layout_workspace.new_field().unwrap().left, 52.0);
        assert_eq!(app.w.layout_workspace.new_field().unwrap().top, 20.0);
        assert_eq!(
            app.w.layout_workspace.moved().frames[&1],
            om_data::GeomRect {
                left: 22.0,
                top: 20.0,
                right: 42.0,
                bottom: 50.0,
            }
        );
        let undo = key(Key::Z, shortcuts::UNDO.modifiers);
        let redo = key(Key::Z, shortcuts::REDO.modifiers);
        frame(
            &mut app,
            egui::RawInput {
                events: vec![undo.clone()],
                ..Default::default()
            },
            false,
        );
        assert_eq!(app.w.layout_workspace.new_field().unwrap().top, 30.0);
        assert_eq!(app.w.layout_workspace.moved().frames[&1].top, 30.0);
        assert_eq!(app.w.layout_workspace.moved().frames[&1].left, 22.0);
        frame(
            &mut app,
            egui::RawInput {
                events: vec![undo, redo.clone(), redo],
                ..Default::default()
            },
            false,
        );
        assert_eq!(app.w.layout_workspace.new_field().unwrap().left, 52.0);
        assert_eq!(app.w.layout_workspace.new_field().unwrap().top, 20.0);
        assert_eq!(app.w.layout_workspace.moved().frames[&1].left, 22.0);
        assert_eq!(app.w.layout_workspace.moved().frames[&1].top, 20.0);

        app.apply(&ctx, Action::RevertLayout);
        assert!(!app.w.layout_workspace.has_changes());
        let save = egui::RawInput {
            events: vec![
                key(Key::A, Modifiers::COMMAND),
                key(Key::A, shortcuts::SELECT_SAME.modifiers),
                key(Key::ArrowRight, Modifiers::NONE),
                key(Key::S, Modifiers::COMMAND),
            ],
            ..Default::default()
        };
        ctx.run_ui(save, |ui| {
            let mut actions = Vec::new();
            app.shortcuts(ui, &mut actions);
            assert_eq!(
                actions,
                [
                    Action::SelectAllLayoutObjects,
                    Action::SelectSameLayoutObjects,
                    Action::NudgeLayoutObjects(Delta { dx: 1.0, dy: 0.0 }),
                    Action::SaveLayout
                ]
            );
        })
        .drop_without_applying_deltas();
        app.apply(&ctx, Action::SelectTool(LayoutTool::Shape));
        assert!(app.can_select_all_layout_objects(&ctx));
        let mut shape_input = input();
        shape_input.events.truncate(1);
        frame(&mut app, shape_input, false);
        let session = app.w.session.as_ref().unwrap();
        assert_eq!(app.w.tool, LayoutTool::Selection);
        assert_eq!(app.w.layout_workspace.selection_count(session), 1);

        app.lose_connection(&DataError::new("Connection lost"));
        let offline = egui::RawInput {
            events: vec![key(Key::S, Modifiers::COMMAND)],
            ..Default::default()
        };
        ctx.run_ui(offline, |ui| {
            let mut actions = Vec::new();
            app.shortcuts(ui, &mut actions);
            assert!(!actions.contains(&Action::SaveLayout));
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn a_missing_field_cannot_be_fixed_by_choosing_a_value_list() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.w.mode = Mode::Layout;
        app.w.session.as_mut().unwrap().render =
            crate::session::RenderState::Loaded(Box::new(om_data::RenderLayout {
                layout: om_layout::Layout::default(),
                field_bindings: Default::default(),
            }));
        app.w
            .layout_workspace
            .set_placed_control(7, (2, None), [1; 32]);
        app.apply(&ctx, Action::SaveLayout);
        let error = app.error.as_deref().unwrap();
        assert!(
            error.contains("no longer") && error.contains("Revert Layout"),
            "{error}"
        );
        assert_eq!(
            app.w.layout_workspace.controls().objects.get(&7),
            Some(&(2, None))
        );
        assert!(!app.w.layout_workspace.saving);
    }

    #[test]
    fn a_refused_layout_save_keeps_history_undoable_offline() {
        use crate::layout_canvas::DraftEdit;

        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::with_license_store(
            Box::new(om_data::mock::MockProvider::new()),
            Box::new(NoLicense),
        );
        app.w = window_with_records(1, &["Ada"]);
        app.w.mode = Mode::Layout;
        let session = app.w.session.as_mut().unwrap();
        session.geometry = crate::session::Geometry::Loaded(om_data::LayoutGeometry {
            revision: Some([1; 32]),
            ..Default::default()
        });
        app.w.layout_workspace.stage_field(
            session,
            crate::layout_canvas::NewField {
                left: 20.0,
                top: 30.0,
                width: 100.0,
                height: 22.0,
                field: None,
                label: false,
                control: 0,
                value_list: None,
                revision: Some([1; 32]),
            },
        );
        for _ in 0..2 {
            app.apply(&ctx, Action::NudgeLayoutObjects(Delta { dx: 1.0, dy: 0.0 }));
        }
        assert_eq!(app.w.layout_workspace.new_field().unwrap().left, 22.0);
        app.apply(&ctx, Action::SaveLayout);
        assert_eq!(
            app.error.as_deref(),
            Some("Choose the field to place in the Inspector, then save the layout.")
        );
        assert!(!app.w.layout_workspace.saving);
        app.apply(&ctx, Action::DismissAlert);
        assert_eq!(app.layout_history_commands(&ctx), (true, false));

        let management = |app: &OpenMakerApp| {
            app.with_menu_context(&ctx, true, false, None, |menu| {
                (menu.design, menu.layout_revert)
            })
        };
        assert_eq!(management(&app), (true, true));
        app.lose_connection(&DataError::new("Connection lost"));
        assert_eq!(management(&app), (false, true));
        assert_eq!(app.layout_history_commands(&ctx), (true, false));
        app.apply(&ctx, Action::EditLayoutDraft(DraftEdit::Undo));
        assert_eq!(app.w.layout_workspace.new_field().unwrap().left, 21.0);
        assert_eq!(app.layout_history_commands(&ctx), (true, true));
        app.apply(&ctx, Action::EditLayoutDraft(DraftEdit::Redo));
        assert_eq!(app.w.layout_workspace.new_field().unwrap().left, 22.0);
    }

    #[test]
    fn insert_field_waits_for_the_geometry_after_save_layout() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.w.mode = Mode::Layout;
        let geometry = |revision| om_data::LayoutGeometry {
            width: 400.0,
            parts: vec![om_data::PartGeom {
                identity: Some(om_data::PartIdentity {
                    key: 1,
                    part_type: 4,
                }),
                kind_name: "Body".into(),
                top: 0.0,
                height: 200.0,
            }],
            revision: Some(revision),
            ..Default::default()
        };
        let session = app.w.session.as_mut().unwrap();
        session.geometry = crate::session::Geometry::Loaded(geometry([1; 32]));
        app.w
            .layout_workspace
            .select_all(session, om_data::layout_selection::SelectAll::Layout);
        assert!(app.can_insert_field());

        app.objects_framed(
            &ctx,
            Ok(om_data::layout_objects::FramedObjects {
                changed: true,
                revision: [2; 32],
            }),
        );
        app.apply(&ctx, Action::InsertField);
        assert!(app.w.layout_workspace.new_field().is_none());
        let refresh = app.w.session.as_ref().unwrap().pending.unwrap();
        // A read requested before the save cannot unlock this layout.
        app.on_reply(
            &ctx,
            Reply::LayoutGeometry {
                layout_id: refresh.layout_id,
                refresh: Some(refresh.revision - 1),
                result: Ok(Some(geometry([1; 32]))),
            },
        );
        assert!(!app.can_insert_field());
        app.on_reply(
            &ctx,
            Reply::LayoutGeometry {
                layout_id: refresh.layout_id,
                refresh: Some(refresh.revision),
                result: Ok(Some(geometry([2; 32]))),
            },
        );
        app.apply(&ctx, Action::InsertField);
        assert_eq!(
            app.w.layout_workspace.new_field().unwrap().revision,
            Some([2; 32])
        );
    }

    #[test]
    fn a_repeated_field_acknowledgement_keeps_other_drafts_original_revision() {
        for changed in [true, false] {
            let ctx = egui::Context::default();
            let mut app = two_record_windows();
            let session = app.w.session.as_mut().unwrap();
            session.geometry = crate::session::Geometry::Loaded(om_data::LayoutGeometry {
                revision: Some([1; 32]),
                ..Default::default()
            });
            for id in [1, 2] {
                app.w.layout_workspace.stage_field(
                    session,
                    crate::layout_canvas::NewField {
                        left: 20.0,
                        top: id as f64 * 30.0,
                        width: 100.0,
                        height: 22.0,
                        field: Some(crate::layout_canvas::FieldChoice {
                            table: 1,
                            field: id,
                            name: format!("Field{id}"),
                            date: false,
                        }),
                        label: false,
                        control: 0,
                        value_list: None,
                        revision: Some([1; 32]),
                    },
                );
            }
            app.on_response(
                &ctx,
                worker::Response {
                    epoch: app.epoch,
                    window: app.w.id,
                    reply: Reply::LayoutFieldPlaced(Ok(
                        om_data::layout_placement::PlacedLayoutField {
                            changed,
                            field_object: 1,
                            label_object: None,
                            revision: [2; 32],
                        },
                    )),
                },
            );
            let remaining = app.w.layout_workspace.new_field().unwrap();
            assert_eq!(remaining.field.as_ref().unwrap().field, 2);
            assert_eq!(
                remaining.revision,
                Some(if changed { [2; 32] } else { [1; 32] })
            );
        }
    }

    #[test]
    fn close_popover_from_a_script_behind_targets_its_own_document() {
        use crate::scripting::{ScriptEvent, Start};
        use std::time::{Duration, Instant};
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        // Publish both synthetic windows through the ordinary root job before
        // addressing the worker by the background window's id.
        app.start_script(
            &ctx,
            Start::Button {
                step: Box::new(om_data::ScriptStep::new(103)),
                formula: None,
                literal: String::new(),
                portal: None,
            },
        );
        let registered = Instant::now() + Duration::from_secs(30);
        while app.script.running {
            match app.worker.poll() {
                Ok(response) => app.on_response(&ctx, response),
                Err(worker::PollError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(worker::PollError::Stopped) => panic!("worker stopped during setup"),
            }
            assert!(
                Instant::now() < registered,
                "window registration did not finish"
            );
        }
        assert!(app.error.is_none(), "{:?}", app.error);
        for window in [1, 2] {
            app.with_window(window, |app| {
                app.w.document.hold_popover(1, 3);
                app.w.document.hold_popover(7, 9);
                app.w.document.active = Some("Name".into());
                let session = app.w.session.as_ref().unwrap();
                app.w
                    .document
                    .set_field(session, "Name", format!("draft {window}"))
                    .unwrap();
            });
        }
        // Start the actual worker/runtime step in window 2 while window 1
        // stays in front. Its dismissal must be addressed to window 2,
        // even before a later Window/Finished reply brings it forward.
        app.with_window(2, |app| {
            app.start_script(
                &ctx,
                Start::Button {
                    step: Box::new(om_data::ScriptStep::new(169)),
                    formula: None,
                    literal: String::new(),
                    portal: None,
                },
            )
        });
        assert_eq!(app.w.id, 1);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut dismissed = false;
        while app.script.running {
            match app.worker.poll() {
                Ok(response) => {
                    let close = matches!(
                        response.reply,
                        Reply::Script(ScriptEvent::ClosePopover { .. })
                    );
                    if close {
                        assert_eq!(response.window, 2);
                        assert_eq!(app.w.id, 1);
                    }
                    app.on_response(&ctx, response);
                    if close {
                        dismissed = true;
                        assert_eq!(app.w.id, 1);
                        assert_eq!(app.w.document.active.as_deref(), Some("Name"));
                        assert_eq!(app.w.document.popovers().get(&1), Some(&3));
                        app.with_window(2, |app| {
                            assert_eq!(app.w.document.popovers().get(&1), None);
                            assert_eq!(app.w.document.popovers().get(&7), Some(&9));
                            assert_eq!(app.w.document.active, None);
                        });
                    }
                }
                Err(worker::PollError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(worker::PollError::Stopped) => panic!("worker stopped"),
            }
            assert!(
                Instant::now() < deadline,
                "Close Popover script did not finish"
            );
        }
        assert!(dismissed);
        assert_eq!(name_draft(&mut app, 1).as_deref(), Some("draft 1"));
        assert_eq!(name_draft(&mut app, 2).as_deref(), Some("draft 2"));
        assert!(app.error.is_none(), "{:?}", app.error);
        // A late dismissal for a document that closed is discarded.
        app.remove_window(2);
        app.on_response(
            &ctx,
            worker::Response {
                epoch: app.epoch,
                window: 2,
                reply: Reply::Script(ScriptEvent::ClosePopover {
                    layout: 1,
                    popover: 3,
                    button: None,
                }),
            },
        );
        assert_eq!(app.w.document.popovers().get(&1), Some(&3));
        assert_eq!(app.w.document.active.as_deref(), Some("Name"));
    }

    fn name_draft(app: &mut OpenMakerApp, window: u32) -> Option<String> {
        app.with_window(window, |app| {
            let session = app.w.session.as_ref()?;
            app.w
                .document
                .changes(session)
                .get("Name")
                .cloned()
                .flatten()
        })
        .flatten()
    }

    #[test]
    fn a_vetoed_field_exit_gives_the_focus_back_in_its_own_window() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let owner = app.with_window(2, |app| app.key_owner()).unwrap();
        app.resume_held(
            &ctx,
            2,
            scripts::Held::Exit(
                ("Name".into(), None),
                false,
                1,
                None,
                owner,
                Default::default(),
            ),
            false,
            None,
        );
        assert_eq!(app.w.document.focus, None);
        assert_eq!(app.windows[0].document.focus.as_deref(), Some("Name"));
    }

    #[test]
    fn a_held_move_goes_on_in_its_window_and_not_in_another_after_it_closed() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        // Window 2's Next, held while window 1 is in front.
        app.resume_held(
            &ctx,
            2,
            scripts::Held::Action(Action::GoToRecord(1), 1),
            true,
            None,
        );
        let current = |app: &OpenMakerApp, i: Option<usize>| {
            let doc = i.map_or(&app.w, |i| &app.windows[i]);
            doc.session.as_ref().map(|s| s.current)
        };
        assert_eq!(current(&app, Some(0)), Some(1));
        assert_eq!(current(&app, None), Some(0));
        // Window 2 closed before its trigger let the move go on: window 1
        // does not take it.
        app.windows.clear();
        app.resume_held(
            &ctx,
            2,
            scripts::Held::Action(Action::GoToRecord(1), 1),
            true,
            None,
        );
        assert_eq!(current(&app, None), Some(0));
        assert_eq!(app.w.deferred_action, None);
    }

    #[test]
    fn a_run_after_a_workspace_save_waits_for_the_front_windows_frame() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        // The save came back to window 2, behind the front one.
        app.with_window(2, |app| {
            app.workspace_after_save(
                &ctx,
                vec![crate::script_workspace::ScriptWorkspaceAction::Run(5)],
            )
        });
        assert!(!app.script.running, "not started outside a frame");
        assert_eq!(app.workspace_followups, [Action::RunScript(5)]);

        // A save's answer is the workspace's that asked. File 1's workspace
        // waits for its save: file 2's window stays behind until it comes
        // (#497), then file 1's workspace waits with its window, its draft
        // kept, while file 2's, with a script of the same id, waits for
        // its own.
        use crate::script_workspace::tests::{drafted, save_draft, state};
        let (worker, requests) = worker::Worker::capture_jobs();
        app.worker = worker;
        app.workspace_followups.clear();
        app.w.file_id = 1;
        app.windows[0].file_id = 2;
        let saves = || match requests.try_recv().unwrap().request {
            Request::SaveScript { workspace, .. } => workspace,
            other => panic!("expected a script save, not {other:?}"),
        };
        let saved = |workspace| Reply::ScriptSaved {
            workspace,
            result: Ok(om_data::Script {
                id: 2,
                name: "Original".into(),
                ..Default::default()
            }),
        };
        let mut first = drafted(1);
        let asked = save_draft(&mut first);
        app.workspace = Some(first);
        app.workspace_actions(&ctx, asked, &mut Vec::new());
        let old = saves();
        assert!(!app.bring_to_front(2), "it waits for the save");
        assert_eq!(app.w.id, 1);
        app.on_reply(&ctx, saved(old));
        assert_eq!(state(app.workspace.as_ref().unwrap()), (false, false, None));
        assert!(app.w.scripts.script(2).is_some());
        // A draft made after the save goes with the workspace.
        crate::script_workspace::tests::edit(app.workspace.as_mut().unwrap());
        assert!(app.bring_to_front(2));
        assert!(app.workspace.is_none(), "file 1's waits with its window");
        let mut second = drafted(2);
        let asked = save_draft(&mut second);
        app.workspace = Some(second);
        app.workspace_actions(&ctx, asked, &mut Vec::new());
        let new = saves();
        assert_ne!(old, new);
        // A late answer to file 1's save, in its own window, does not
        // reach file 2's workspace, which keeps its draft and wait.
        app.with_window(1, |app| {
            app.on_reply(
                &ctx,
                Reply::ScriptSaved {
                    workspace: old,
                    result: Err(DataError::new("refused")),
                },
            )
        });
        assert_eq!(state(app.workspace.as_ref().unwrap()), (true, true, None));
        assert!(app.workspace_followups.is_empty());
        // File 2's workspace closed and opened again does not take the
        // answer its predecessor waited for.
        app.workspace = Some(drafted(2));
        app.on_reply(&ctx, saved(new));
        assert_eq!(state(app.workspace.as_ref().unwrap()), (false, true, None));
        // Its own answer it takes.
        let asked = save_draft(app.workspace.as_mut().unwrap());
        app.workspace_actions(&ctx, asked, &mut Vec::new());
        let current = saves();
        app.on_reply(&ctx, saved(current));
        assert_eq!(state(app.workspace.as_ref().unwrap()), (false, false, None));
        // Back in file 1's window, its workspace comes back with its draft.
        assert!(app.bring_to_front(1));
        let back = app.workspace.as_ref().unwrap();
        assert!(back.owns(1));
        assert_eq!(state(back), (false, true, None));
    }

    #[test]
    fn a_workspace_run_brings_continue_forward_only_while_the_workspace_has_focus() {
        let workspace = crate::script_workspace::ScriptWorkspace::viewport();
        for (seconds, focused, raise) in [
            (None, true, true),
            (Some(2.0), true, false),
            (None, false, false),
        ] {
            let ctx = egui::Context::default();
            let mut app = two_record_windows();
            let (worker, _jobs) = worker::Worker::capture_jobs();
            app.worker = worker;
            app.workspace = Some(crate::script_workspace::tests::drafted(app.w.file_id));
            let mut input = egui::RawInput::default();
            input.viewports.entry(workspace).or_default().focused = Some(true);
            ctx.run_ui(input.clone(), |_| app.apply(&ctx, Action::RunScript(5)))
                .drop_without_applying_deltas();
            input.viewports.get_mut(&workspace).unwrap().focused = Some(focused);
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .minimized = Some(true);
            let output = ctx.run_ui(input, |_| {
                app.on_response(
                    &ctx,
                    worker::Response {
                        epoch: app.epoch,
                        window: app.w.id,
                        reply: Reply::Script(crate::scripting::ScriptEvent::Paused {
                            seconds,
                            allow_abort: true,
                            message: None,
                        }),
                    },
                );
                app.present_window(&ctx);
            });
            let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
            assert_eq!(commands.contains(&ViewportCommand::Minimized(false)), raise);
            assert_eq!(commands.contains(&ViewportCommand::Focus), raise);
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn a_scripts_change_to_a_window_behind_leaves_it_behind() {
        use crate::scripting::{ScriptEvent, WindowUpdate};
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let epoch = app.epoch;
        let update = |state, background| worker::Response {
            epoch,
            window: 1,
            reply: Reply::Script(ScriptEvent::Window(Box::new(WindowUpdate {
                file: 0,
                state,
                data_changed: false,
                refreshed: false,
                objects: Vec::new(),
                scroll: Vec::new(),
                fronted: Vec::new(),
                originals: Default::default(),
                found_set: None,
                background,
            }))),
        };
        // Set Window Title of window 2, from a script in window 1.
        let mut behind = app.with_window(2, |app| app.window_state()).unwrap();
        behind.title = Some("Renamed".into());
        app.on_response(&ctx, update(behind.clone(), true));
        assert_eq!(app.window_ids(), [1, 2]);
        assert_eq!(app.windows[0].title.as_deref(), Some("Renamed"));
        // New Window, then Select Window back: the new window opens behind.
        let opened = crate::scripting::WindowState {
            id: 3,
            ..behind.clone()
        };
        app.on_response(&ctx, update(opened, true));
        assert_eq!(app.window_ids(), [1, 3, 2]);
        // The window the script works in comes to the front.
        app.on_response(&ctx, update(behind, false));
        assert_eq!(app.window_ids()[0], 2);
    }

    #[test]
    fn a_frozen_selected_peer_survives_an_intervening_frame_and_hidden_peer_stays_hidden() {
        use crate::scripting::{ScriptEvent, WindowUpdate};
        let ctx = egui::Context::default();
        let make_update = |state, background| {
            Box::new(WindowUpdate {
                file: 0,
                state,
                data_changed: false,
                refreshed: false,
                objects: Vec::new(),
                scroll: Vec::new(),
                fronted: Vec::new(),
                originals: Default::default(),
                found_set: None,
                background,
            })
        };

        // Case 1: Peer (2) is hidden when Focus(2) arrives, the initiating
        // frame's click in Root (1) does not cancel its own request, a UI
        // frame ticks `present_window`, then Peer thaws in a background
        // Window update and the script finishes in Root (1). Peer comes first.
        let mut app = two_record_windows();
        let epoch = app.epoch;
        app.script.running = true;
        app.windows[0].hidden = true;
        let root_state = app.with_window(1, |app| app.window_state()).unwrap();
        let mut peer_state = app.with_window(2, |app| app.window_state()).unwrap();
        peer_state.hidden = false;

        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 2,
                reply: Reply::Script(ScriptEvent::Viewport(egui::ViewportCommand::Focus)),
            },
        );
        let parent = app.native_parent;
        let mut click_input = egui::RawInput::default();
        click_input.events.push(egui::Event::PointerButton {
            pos: egui::pos2(10.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        ctx.run_ui(click_input, |ui| app.draw_viewport(ui, 1, false, parent))
            .drop_without_applying_deltas();
        app.present_window(&ctx);
        assert_eq!(app.window_ids()[0], 1);

        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 2,
                reply: Reply::Script(ScriptEvent::Window(make_update(peer_state.clone(), true))),
            },
        );
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 1,
                reply: Reply::Script(ScriptEvent::Finished {
                    window: make_update(root_state.clone(), false),
                    globals: Box::default(),
                    message: None,
                }),
            },
        );
        app.present_window(&ctx);
        assert_eq!(app.window_ids()[0], 2);
        assert!(!app.w.hidden);

        // Case 2: Peer (2) stays hidden through Finished(Root). Peer must
        // stay hidden and behind Root, and the pending presentation is cleared.
        let mut app = two_record_windows();
        let epoch = app.epoch;
        app.script.running = true;
        app.windows[0].hidden = true;
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 2,
                reply: Reply::Script(ScriptEvent::Viewport(egui::ViewportCommand::Focus)),
            },
        );
        app.present_window(&ctx);
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 1,
                reply: Reply::Script(ScriptEvent::Finished {
                    window: make_update(root_state.clone(), false),
                    globals: Box::default(),
                    message: None,
                }),
            },
        );
        app.present_window(&ctx);
        assert_eq!(app.window_ids()[0], 1);
        assert!(app.windows[0].hidden);
        assert!(app.presentation.is_none());

        // Case 3: After a frame defers Focus(Peer) while Peer is still hidden,
        // a later native user selection of Root (1) wins — both when it lands
        // before thaw and when reveal + Finished(Root) drain at the top of the
        // same frame before `draw_viewport` sees `WindowFocused(true)`. In both
        // cases Root stays first, Peer becomes visible, and no presentation
        // marker leaks after completion.
        for drain_before_focus in [false, true] {
            let mut app = two_record_windows();
            let epoch = app.epoch;
            app.script.running = true;
            app.windows[0].hidden = true;
            app.on_response(
                &ctx,
                worker::Response {
                    epoch,
                    window: 2,
                    reply: Reply::Script(ScriptEvent::Viewport(egui::ViewportCommand::Focus)),
                },
            );
            app.present_window(&ctx);
            let deliver_finish = |app: &mut OpenMakerApp| {
                app.on_response(
                    &ctx,
                    worker::Response {
                        epoch,
                        window: 2,
                        reply: Reply::Script(ScriptEvent::Window(make_update(
                            peer_state.clone(),
                            true,
                        ))),
                    },
                );
                app.on_response(
                    &ctx,
                    worker::Response {
                        epoch,
                        window: 1,
                        reply: Reply::Script(ScriptEvent::Finished {
                            window: make_update(root_state.clone(), false),
                            globals: Box::default(),
                            message: None,
                        }),
                    },
                );
            };
            if drain_before_focus {
                deliver_finish(&mut app);
            }
            let parent = app.native_parent;
            let mut focus_input = egui::RawInput::default();
            focus_input.events.push(egui::Event::WindowFocused(true));
            ctx.run_ui(focus_input, |ui| app.draw_viewport(ui, 1, false, parent))
                .drop_without_applying_deltas();
            if !drain_before_focus {
                deliver_finish(&mut app);
            }
            app.present_window(&ctx);
            assert_eq!(app.window_ids()[0], 1);
            assert!(!app.windows[0].hidden);
            assert!(app.presentation.is_none());
        }
    }

    #[test]
    fn a_refused_save_behind_cancels_its_click_but_not_the_front_windows_focus() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let epoch = app.epoch;
        // Window 2's click waits for its save; window 1's editor has the
        // focus of the viewport that takes the reply.
        app.windows[0].document.click_during_save(1, 1, 7);
        let editor = egui::Id::unique("window 1's editor");
        ctx.memory_mut(|memory| memory.request_focus(editor));
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 2,
                reply: Reply::Updated {
                    layout_id: 1,
                    record_id: 1,
                    result: Err(DataError::new("refused")),
                },
            },
        );
        assert_eq!(app.windows[0].document.pending_click(), None);
        assert_eq!(app.error.as_deref(), Some("refused"));
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(editor));
    }

    #[test]
    fn a_saved_field_shows_its_saved_value_before_the_page_is_read_again() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let epoch = app.epoch;
        let session = app.w.session.as_ref().unwrap();
        app.w
            .document
            .set_field(session, "Name", "ada l.".into())
            .unwrap();
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 1,
                reply: Reply::Updated {
                    layout_id: 1,
                    record_id: 1,
                    result: Ok(om_data::Record {
                        id: 1,
                        values: vec![Some("Ada L.".into())],
                    }),
                },
            },
        );
        // The page is being read again; meanwhile the field shows what the
        // save kept, not "Ada" from before it (#783).
        let session = app.w.session.as_ref().unwrap();
        assert!(session.pending.is_some());
        assert!(app.w.document.edited_fields(1, 1).is_empty());
        assert_eq!(
            app.w.document.value(session, "Name").as_deref(),
            Some("Ada L.")
        );
    }

    /// A record page keeps the window's calculation inputs when the
    /// provider read it under the generation they were read under, and
    /// drops them otherwise (#1042): the reply alone decides, as for a
    /// window whose calculations ask for nothing more.
    #[test]
    fn a_page_reply_keeps_calculation_inputs_only_under_their_generation() {
        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        app.w = window_with_records(1, &["Ada"]);
        let epoch = app.epoch;
        let (table, occurrence, other) = (0x8001, 0xd0_0001, 0x8002);
        let mut schema = om_data::host::CalcSchema::new("Tasks", om_data::calc::Locale::en_us());
        schema.add_table(table, "Tasks");
        schema.add_occurrence(occurrence, "Tasks", table);
        app.w.calcs.set_schema(Some(std::sync::Arc::new(schema)));
        app.w.session.as_mut().unwrap().render =
            crate::session::RenderState::Loaded(Box::new(om_data::RenderLayout {
                layout: om_layout::Layout {
                    def: Some(om_layout::LayoutDef {
                        table_alias_key: om_data::layout_placement::serial_value(occurrence)
                            .unwrap(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                field_bindings: Default::default(),
            }));
        let cache = app.w.calcs.cache.get_mut();
        cache.generation = Some(4);
        cache.records.insert((other, 7), None);
        cache.records.insert((table, 1), None);
        let reply = |generation| worker::Response {
            epoch,
            window: 1,
            reply: Reply::Records {
                key: crate::session::PageKey {
                    revision: 0,
                    layout_id: 1,
                    offset: 0,
                    limit: DEFAULT_PAGE_SIZE,
                },
                result: Ok(om_data::RecordPage {
                    versions: Default::default(),
                    fields: Vec::new(),
                    records: vec![om_data::Record {
                        id: 1,
                        values: Vec::new(),
                    }],
                    total: 1,
                }),
                found: None,
                no_access: Default::default(),
                generation,
            },
        };
        app.on_response(&ctx, reply(Some(4)));
        let records = &app.w.calcs.cache.get_mut().records;
        assert!(records.contains_key(&(other, 7)));
        assert!(!records.contains_key(&(table, 1)), "the page's own record");
        app.on_response(&ctx, reply(Some(5)));
        assert!(app.w.calcs.cache.get_mut().records.is_empty());
    }

    #[test]
    fn a_background_windows_post_save_reload_survives_navigation_in_that_window() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let epoch = app.epoch;
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 2,
                reply: Reply::Updated {
                    layout_id: 1,
                    record_id: 1,
                    result: Ok(om_data::Record {
                        id: 1,
                        values: vec![Some("Saved name".into())],
                    }),
                },
            },
        );
        let front = app.w.session.as_ref().unwrap();
        let front_key = front.pending.unwrap();
        let front_page = front.page.as_ref().unwrap().data.clone();
        let behind = app.windows[0].session.as_ref().unwrap();
        let behind_key = behind.pending.unwrap();
        let mut saved_page = behind.page.as_ref().unwrap().data.clone();
        saved_page.records[0].values[0] = Some("Saved name".into());
        // Page keys can be identical across windows; the response's window
        // id decides which session accepts it.
        assert_eq!(front_key, behind_key);
        app.with_window(2, |app| {
            app.apply(&ctx, Action::GoToRecord(1));
            app.apply(&ctx, Action::GoToRecord(0));
            assert_eq!(app.w.session.as_ref().unwrap().pending, Some(behind_key));
        });
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 2,
                reply: Reply::Records {
                    key: behind_key,
                    result: Ok(saved_page),
                    found: None,
                    no_access: Default::default(),
                    generation: None,
                },
            },
        );
        assert_eq!(app.w.id, 1);
        let front = app.w.session.as_ref().unwrap();
        assert_eq!(front.pending, Some(front_key));
        assert_eq!(front.page.as_ref().unwrap().data, front_page);
        let behind = app.windows[0].session.as_ref().unwrap();
        assert_eq!(behind.pending, None);
        assert_eq!(
            behind.current_record().unwrap().1.values[0].as_deref(),
            Some("Saved name")
        );
    }

    #[test]
    fn accepted_calculation_generations_expire_only_the_owning_report_groups() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.w.calcs.cache.borrow_mut().generation = Some(1);
        let remember = |session: &Session| {
            session.accept_report_groups(2, Ok((std::sync::Arc::from([1, 2]), Vec::new())));
        };
        remember(app.w.session.as_ref().unwrap());
        remember(app.windows[0].session.as_ref().unwrap());
        let reply = |epoch, generation| worker::Response {
            epoch,
            window: 1,
            reply: Reply::CalcData {
                needs: Vec::new(),
                result: Box::new(Ok(om_data::host::CalcData {
                    generation: Some(generation),
                    ..Default::default()
                })),
            },
        };
        app.on_response(&ctx, reply(app.epoch, 2));
        assert_eq!(app.w.session.as_ref().unwrap().report_group_record(0), None);
        assert_eq!(
            app.windows[0]
                .session
                .as_ref()
                .unwrap()
                .report_group_record(0),
            Some(1)
        );
        remember(app.w.session.as_ref().unwrap());
        // More data from this snapshot, or a late older reply, must not
        // repeatedly reread groups while paging through the same report.
        for generation in [2, 1] {
            app.on_response(&ctx, reply(app.epoch, generation));
            assert_eq!(
                app.w.session.as_ref().unwrap().report_group_record(0),
                Some(1)
            );
        }
        app.w
            .session
            .as_mut()
            .unwrap()
            .set_paper(Default::default());
        assert_eq!(
            app.w.session.as_ref().unwrap().report_group_record(0),
            Some(1)
        );
    }

    #[test]
    fn a_table_the_file_could_not_read_is_told_once_for_all_its_windows() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        // Window 2 opened as New Window opens it.
        app.windows.clear();
        app.add_window(2);
        let failing = |epoch, window| worker::Response {
            epoch,
            window,
            reply: Reply::CalcData {
                needs: vec![om_data::host::CalcNeed::Records { table: 7 }],
                result: Box::new(Ok(om_data::host::CalcData {
                    failures: [(7, DataError::new("unreadable"))].into(),
                    ..Default::default()
                })),
            },
        };
        app.on_response(&ctx, failing(app.epoch, 1));
        assert!(app.error.take().is_some(), "window 1 tells it");
        app.on_response(&ctx, failing(app.epoch, 2));
        assert_eq!(app.error, None, "window 2 told it again");
        // Each window keeps its own cache.
        let table = |app: &mut OpenMakerApp, window| {
            app.with_window(window, |app| {
                app.w.calcs.cache.borrow().tables.contains_key(&8)
            })
        };
        let read = worker::Response {
            epoch: app.epoch,
            window: 1,
            reply: Reply::CalcData {
                needs: vec![om_data::host::CalcNeed::Records { table: 8 }],
                result: Box::new(Ok(om_data::host::CalcData {
                    tables: [(8, std::sync::Arc::from([1u64]))].into(),
                    ..Default::default()
                })),
            },
        };
        app.on_response(&ctx, read);
        assert_eq!(
            (table(&mut app, 1), table(&mut app, 2)),
            (Some(true), Some(false))
        );
        // The file opened again tells it again.
        app.close_file(&ctx);
        app.on_response(&ctx, failing(app.epoch, 1));
        assert!(app.error.is_some(), "a new file is told again");
    }

    #[test]
    fn closing_a_secondary_window_keeps_pending_hydration_until_the_last_close() {
        use std::sync::mpsc;
        use std::time::Duration;
        struct Pending {
            closes: om_data::CloseRequests,
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl DataProvider for Pending {
            fn list_files(
                &mut self,
                _: &str,
                _: u16,
            ) -> Result<Vec<om_data::HostedFile>, DataError> {
                Ok(Vec::new())
            }
            fn open(&mut self, _: &om_data::Connection) -> Result<(), DataError> {
                Ok(())
            }
            fn layouts(&mut self) -> Result<Vec<om_data::LayoutInfo>, DataError> {
                Ok(Vec::new())
            }
            fn records(
                &mut self,
                _: u32,
                _: u64,
                _: u32,
            ) -> Result<om_data::RecordPage, DataError> {
                Err(DataError::new("no records"))
            }
            fn calc_schema(
                &mut self,
            ) -> Result<Option<std::sync::Arc<om_data::host::CalcSchema>>, DataError> {
                self.started.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(None)
            }
            fn close_requests(&self) -> Option<om_data::CloseRequests> {
                Some(self.closes.clone())
            }
            fn close(&mut self) {}
        }
        let ctx = egui::Context::default();
        let closes = om_data::CloseRequests::default();
        let (started, ready) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let mut app = OpenMakerApp::with_license_store(
            Box::new(Pending {
                closes: closes.clone(),
                started,
                release: resume,
            }),
            Box::new(NoLicense),
        );
        app.w = window_with_records(1, &["Ada"]);
        app.add_window(2);
        app.request(&ctx, Request::CalcSchema);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        app.apply(&ctx, Action::CloseWindow);
        assert!(
            !closes.pending(),
            "the surviving window still needs hydration and sessions"
        );
        app.apply(&ctx, Action::CloseWindow);
        assert!(
            closes.pending(),
            "the last close cancels the file's pending work"
        );
        release.send(()).unwrap();
    }

    #[test]
    fn related_hydration_and_warnings_belong_to_the_file_until_its_last_window_closes() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        app.windows.clear();
        app.add_window(2);
        // Close the window that requested the schema while hydration is pending.
        app.apply(&ctx, Action::CloseWindow);
        assert!(app.is_open());
        assert_eq!(app.window_ids(), [2]);
        let schema = std::sync::Arc::new(om_data::host::CalcSchema::new(
            "Root",
            om_data::calc::Locale::en_us(),
        ));
        let warning = "Related file “Missing” is unavailable".to_owned();
        let reply = |epoch, window| worker::Response {
            epoch,
            window,
            reply: Reply::CalcSchema {
                result: Ok(Some(schema.clone())),
                warnings: vec![warning.clone()],
                sign_ins: Vec::new(),
            },
        };
        app.on_response(&ctx, reply(app.epoch, 1));
        assert!(
            app.w.calcs.schema().is_some(),
            "the surviving window needs the completed schema"
        );
        assert_eq!(app.error.take(), Some(warning.clone()));
        app.add_window(3);
        app.on_response(&ctx, reply(app.epoch, 3));
        assert_eq!(app.error, None, "no repeat warning in the new window");
        app.apply(&ctx, Action::CloseWindow);
        assert!(app.is_open(), "another window keeps the file alive");
        app.apply(&ctx, Action::CloseWindow);
        assert!(!app.is_open(), "the last window closes the file");
        app.on_response(&ctx, reply(app.epoch, 1));
        assert_eq!(
            app.error,
            Some(warning),
            "a reopened file has new warning history"
        );
    }

    #[test]
    fn a_changed_schema_reloads_every_windows_layout() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let epoch = app.epoch;
        app.on_response(
            &ctx,
            worker::Response {
                epoch,
                window: 1,
                reply: Reply::Schema {
                    result: Ok(Default::default()),
                    changed: true,
                },
            },
        );
        for doc in std::iter::once(&app.w).chain(&app.windows) {
            let session = doc.session.as_ref().unwrap();
            assert!(session.pending.is_some(), "window {} reloads", doc.id);
        }
        // And asks for the file's calculation schema again, which Layout
        // mode's Field tool lists the fields of (#726).
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut asked = false;
        while !asked && Instant::now() < deadline {
            match app.worker.poll() {
                Ok(response) => asked = matches!(response.reply, Reply::CalcSchema { .. }),
                Err(worker::PollError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(worker::PollError::Stopped) => break,
            }
        }
        assert!(asked, "the changed schema is asked for");
    }

    /// A record's unsaved edits are kept by layout: Delete Layout saves the
    /// window's own record first, refuses while another window of the file
    /// holds edits made on the layout, and a window whose layout another
    /// client deleted says its changes were not saved.
    #[test]
    fn deleting_a_layout_strands_no_unsaved_edits_silently() {
        let ctx = egui::Context::default();
        let mut app = two_record_windows();
        let layouts = vec![
            om_data::LayoutInfo {
                id: 1,
                name: "Tasks".into(),
            },
            om_data::LayoutInfo {
                id: 2,
                name: "Notes".into(),
            },
        ];
        for doc in std::iter::once(&mut app.w).chain(&mut app.windows) {
            doc.session.as_mut().unwrap().layouts = layouts.clone();
        }
        let edit = |app: &mut OpenMakerApp, window, value: &str| {
            app.with_window(window, |app| {
                let session = app.w.session.as_ref().unwrap();
                app.w
                    .document
                    .set_field(session, "Name", value.into())
                    .unwrap();
            });
        };
        // Window 1's own edit is saved before the alert asks.
        edit(&mut app, 1, "Ada edited");
        app.apply(&ctx, Action::DeleteLayout(1));
        assert_eq!(app.w.deferred_action, Some(Action::DeleteLayout(1)));
        assert_eq!(app.w.delete_layout, None);
        app.w.document.revert(app.w.session.as_ref().unwrap());
        app.w.document.pending = false;
        app.w.deferred_action = None;
        // Window 2's edit on the layout refuses the deletion, at the alert
        // too; a layout it holds no edits on can go.
        edit(&mut app, 2, "Bob edited");
        app.apply(&ctx, Action::DeleteLayout(1));
        assert!(app.error.take().is_some_and(|e| e.contains("unsaved")));
        assert_eq!(app.w.delete_layout, None);
        app.w.delete_layout = Some(1);
        app.apply(&ctx, Action::ConfirmDeleteLayout);
        assert!(app.error.take().is_some_and(|e| e.contains("unsaved")));
        assert_eq!(app.w.after_delete, None, "nothing was sent");
        app.apply(&ctx, Action::DeleteLayout(2));
        assert_eq!((app.error.take(), app.w.delete_layout), (None, Some(2)));
        app.w.delete_layout = None;
        // Another client deleted it: window 2 says its edit was not saved.
        app.on_response(
            &ctx,
            worker::Response {
                epoch: app.epoch,
                window: 2,
                reply: Reply::Layouts(Ok((layouts[1..].to_vec(), Vec::new()))),
            },
        );
        let error = app.error.take().unwrap_or_default();
        assert!(error.contains("\"Tasks\" was deleted"), "{error}");
    }

    #[test]
    fn operators_go_into_the_last_focused_field() {
        let mut find = FindState::default();
        find.insert_operator("*");
        find.set_focused_field("Notes::Body");
        find.insert_operator("==");
        find.insert_operator("Smith");
        assert_eq!(
            find.current().criteria,
            [("Notes::Body".to_owned(), "==Smith".to_owned())]
        );
    }

    #[test]
    fn a_closed_windows_layout_reply_refreshes_its_file_without_moving_a_survivor() {
        use om_data::layout_catalog::{CreatedLayout, RemovedLayout};
        let ctx = egui::Context::default();
        let mut app = three_windows();
        app.windows[0].file_id = 7;
        app.windows[1].file_id = 7;
        app.remove_window(2);
        let (worker, jobs) = worker::Worker::capture_jobs();
        app.worker = worker;
        // Window 3 has its own delete in flight. Window 4 is hidden.
        let mut hidden = windows::Doc::new(4);
        hidden.file_id = 7;
        hidden.hidden = true;
        app.windows.push(hidden);
        app.windows[0].after_delete = Some(4);
        for reply in [
            Reply::LayoutCreated(Ok(CreatedLayout {
                layout: 5,
                changed: true,
            })),
            Reply::LayoutDeleted(Ok(RemovedLayout {
                layout: 6,
                changed: true,
            })),
            Reply::LayoutDeleted(Err(DataError::new("refused"))),
        ] {
            app.on_response(
                &ctx,
                worker::Response {
                    epoch: app.epoch,
                    window: 2,
                    reply,
                },
            );
            let schema = jobs.try_recv().unwrap();
            assert_eq!(schema.window, 3);
            assert!(matches!(schema.request, Request::CalcSchema));
            let lists: Vec<_> = jobs
                .try_iter()
                .map(|job| {
                    assert!(matches!(job.request, Request::Layouts));
                    job.window
                })
                .collect();
            assert_eq!(lists, [3, 4]);
            assert_eq!(app.windows[0].new_layout, None);
            assert_eq!(app.windows[0].after_delete, Some(4));
            assert_eq!(app.w.id, 1);
        }
        assert_eq!(app.error(), Some("refused"));
    }

    #[test]
    fn a_peer_loss_and_schema_reply_preserve_the_other_files_windows() {
        let mut app = two_record_windows();
        app.windows[0].file_id = 9;
        app.window_files.insert(2, 9);
        let ctx = egui::Context::default();
        let drafts = app.w.document.unsaved();
        app.on_response(
            &ctx,
            worker::Response {
                epoch: app.epoch,
                window: 2,
                reply: Reply::ConnectionLost(DataError::connection_lost("peer lost")),
            },
        );
        assert!(app.w.connection_lost.is_none());
        assert_eq!(app.w.document.unsaved(), drafts);
        assert!(app.windows[0].connection_lost.is_some());
        let schema = std::sync::Arc::new(om_data::host::CalcSchema::new(
            "Root",
            om_data::calc::Locale::en_us(),
        ));
        app.on_response(
            &ctx,
            worker::Response {
                epoch: app.epoch,
                window: 1,
                reply: Reply::CalcSchema {
                    result: Ok(Some(schema)),
                    warnings: Vec::new(),
                    sign_ins: Vec::new(),
                },
            },
        );
        assert_eq!(app.w.calcs.schema().unwrap().file_name, "Root");
        assert!(app.windows[0].calcs.schema().is_none());
    }
}

#[cfg(test)]
#[path = "preview_tests.rs"]
mod preview_tests;
