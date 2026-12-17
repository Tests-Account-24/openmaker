//! Scripts as the window sees them: starting them on the worker with the
//! window's state, following what they change, answering their prompts
//! (error alerts, Show Custom Dialog, confirmations, the Sort dialog, the
//! import and export dialogs), the
//! pause bar, Esc / Cmd-period, and the triggers of the user's own actions
//! (script-runtime.md 7). The runtime itself runs on the provider worker
//! (`crate::scripting`).
//!
//! A pre-event trigger of a user action (leaving a layout, committing,
//! reverting, leaving a mode or a field, a keystroke, closing the file)
//! holds the action under a token until its script ends; the worker
//! reports whether it goes on (`ScriptEvent::Action`).
//!
//! The file's own triggers come from its document preferences
//! (file-metadata.md 3): OnFirstWindowOpen and OnWindowOpen when the file's
//! window has opened, before its first layout's OnLayoutEnter, and
//! OnWindowClose then OnLastWindowClose before the user closes the file.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use egui::{CornerRadius, Id, Key, RichText};
use om_data::found::FindRequest;
use om_data::runtime::{AlertChoice, DialogResponse, Mode as RunMode, TriggerEvent, TriggerInfo};
use om_data::ScriptStep;

use super::{Action, FindState, Mode, OpenMakerApp, ViewMode};
use crate::scripting::host::UI_TOKEN;

#[cfg(test)]
mod scroll_drafts;

mod keystrokes;
mod transfer;
use crate::document::{FieldExit, Focused, RelatedEdit, RelatedRow, SelectedRow};
use crate::scripting::{
    Answer, Cells, CloseFileEdits, Prompt, RelatedDraft, ScriptEvent, ScriptJob, SessionContext,
    Start, Uncommitted, View, WindowState, WindowUpdate,
};
use crate::session::RenderState;
use crate::worker::Request;
use crate::{theme, widgets};
pub(super) use keystrokes::{KeyGate, Keys};

/// What a held trigger action does when its script lets it.
#[derive(Clone, Debug)]
pub(super) enum Held {
    /// Go on with the action from this stage of its pre-event triggers;
    /// after the last, perform it.
    Action(Action, usize),
    /// The focus left this field and the object showing it: continue
    /// its validate/save/exit triggers, restoring focus on refusal.
    Exit(
        Focused,
        bool,
        usize,
        Option<Box<ButtonAfterExit>>,
        keystrokes::KeyOwner,
        ExitFocus,
    ),
    /// Let the keystroke through to its original editor after triggers.
    Key(Box<keystrokes::HeldKey>),
}

/// Keep the click with the exit through validation, save and exit scripts.
/// The editor being left can be on the parent record or a related row.
#[derive(Clone, Debug, Default)]
pub(super) struct ExitFocus {
    related: Option<Box<RelatedExit>>,
    /// Portal and saved record, independent of the current display order.
    selected: Option<(u64, u64)>,
}

impl ExitFocus {
    fn still_selected(&self, app: &OpenMakerApp) -> bool {
        self.selected.is_some_and(|selected| {
            app.selected_portal_row()
                .is_some_and(|row| (row.portal, row.record) == selected)
        })
    }
}

/// The next portal editor and any queued typing wait for the exit
/// decision through every stage, including a pause. A refusal must
/// undo the move even when the destination has no OnObjectEnter.
#[derive(Clone, Debug)]
struct RelatedExit {
    left: crate::document::RelatedFocus,
    enter: Option<crate::document::RelatedFocus>,
    keys: Option<keystrokes::PortalNavigation>,
}

/// A trigger borrows the field being left while the next portal
/// editor waits for permission to enter.
#[derive(Clone, Copy, Debug)]
struct PortalEntry {
    window: u32,
    /// Portal and field object of the editor the trigger borrowed.
    from: Option<(u64, u64)>,
    to: crate::document::RelatedFocus,
}

/// The click that caused a field to lose focus, run once the field's exit
/// triggers let it go: a button's, or the layout background's commit of
/// the record (#1066). A trigger can change the document before it ends;
/// the old click then no longer identifies a button, or the record, in the
/// current context.
#[derive(Clone, Debug)]
pub(super) struct ButtonAfterExit {
    action: Action,
    epoch: u64,
    window: u32,
    mode: Mode,
    view: ViewMode,
    found_set_revision: u64,
    layout: Option<u32>,
    record: Option<i64>,
    clicked_record: Option<i64>,
}

impl ButtonAfterExit {
    fn capture(app: &OpenMakerApp, action: Action) -> Self {
        let clicked_record = match &action {
            Action::RunButton { record_index, .. }
            | Action::ActivatePortalRow { record_index, .. } => app
                .w
                .session
                .as_ref()
                .and_then(|s| s.record_at(*record_index).map(|(_, r)| r.id)),
            _ => None,
        };
        Self {
            // A portal click finds its row again after the exit triggers.
            action: action.held(),
            clicked_record,
            epoch: app.epoch,
            window: app.w.id,
            mode: app.w.mode,
            view: app.w.view,
            found_set_revision: app.w.found_set_revision,
            layout: app.w.session.as_ref().and_then(|s| s.layout),
            record: app
                .w
                .session
                .as_ref()
                .and_then(|s| s.current_record().map(|(_, r)| r.id)),
        }
    }

    /// The click commits the record: a click on the layout's background.
    fn commits(&self) -> bool {
        matches!(self.action, Action::CommitRecord)
    }

    fn is_current(&self, app: &OpenMakerApp) -> bool {
        self.epoch == app.epoch
            && self.window == app.w.id
            && self.mode == app.w.mode
            && self.view == app.w.view
            // A button's row is found by its place in the found set; a
            // commit is of the record, wherever the found set put it.
            && (matches!(self.action, Action::CommitRecord)
                || self.found_set_revision == app.w.found_set_revision)
            && app.w.session.as_ref().is_some_and(|s| {
                s.layout == self.layout
                    && s.current_record().map(|(_, r)| r.id) == self.record
                    && match self.action {
                        Action::RunButton { record_index, .. }
                        | Action::ActivatePortalRow { record_index, .. } => {
                            self.clicked_record.is_some()
                                && s.record_at(record_index).map(|(_, r)| r.id)
                                    == self.clicked_record
                        }
                        _ => true,
                    }
            })
    }
}

/// A prompt on screen and what the user has entered so far.
pub(super) struct PromptView {
    id: u64,
    prompt: Prompt,
    inputs: Vec<String>,
    pick: usize,
    /// The export order's selected row (the export dialog).
    order_pick: usize,
    /// The alert's text, for [`OpenMakerApp::error`].
    pub text: String,
    /// [`Prompt::SignIn`]'s dialog, the one a layout's sign-in shows.
    login: Option<crate::open_file::LoginDialog>,
    /// [`Prompt::Sort`]'s dialog: FileMaker's Sort Records.
    sort: Option<Box<crate::script_workspace::SortOrder>>,
    /// The platform's file panel answering an Insert command's
    /// [`Prompt::ContainerFile`] (`file_panel`), in place of the in-app
    /// dialog.
    panel: Option<crate::file_panel::FilePanel>,
    /// When the prompt was shown: a custom dialog's "Close after" counts
    /// from it.
    opened: std::time::Instant,
}

/// The pause bar can be in a different window from the script.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PausedScript {
    pub owner: u32,
    pub seconds: Option<f64>,
    pub allow_abort: bool,
    /// The file whose open transaction the script paused in skips
    /// auto-entry.
    pub skips_auto_entry: Option<u64>,
}

/// How a pause ends: the answer the worker waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PauseAnswer {
    /// Continue.
    Resume,
    /// Cancel or Esc; `stopping` with Allow User Abort on.
    Cancel { stopping: bool },
    /// The worker's request for the paused window (`RequestPauseWindow`).
    Window(u64),
}

/// A close can reach a background window. Confirmation must still refer
/// to the same edit when the user responds and when the worker replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HiddenEdit {
    file: u64,
    window: u32,
    key: (u32, i64, u64),
}

/// The window's script state.
#[derive(Default)]
pub(super) struct ScriptUi {
    /// A script runs: the window takes no input but Esc / Cmd-period.
    pub running: bool,
    pub owner_file: Option<u64>,
    /// Run from the focused Script Workspace. A timer or trigger can
    /// also start while the user works there.
    pub workspace_run: bool,
    pub paused: Option<PausedScript>,
    /// The worker waits for one window and prompt per pause. Its request
    /// waits for the current frame's input before becoming an answer.
    pub pause_request: Option<(u32, u64)>,
    /// Answers to the pause, with the window each is given from, until
    /// they are sent (`send_pause_answers`).
    pause_answers: Vec<(u32, PauseAnswer)>,
    /// The pause those answers end, until one is sent: Esc still answers
    /// it by its Allow User Abort, and a refused edit brings it back.
    answered_pause: Option<PausedScript>,
    pub prompt: Option<PromptView>,
    /// The script `FM.RunScriptIdle` scheduled (the MBS plug-in subset),
    /// until it runs: the window whose script scheduled it, which it runs
    /// in, and the app's idle clock. One for the app, as the plug-in keeps
    /// one [I].
    pub idle: Option<(u32, crate::plugin_ui::IdleClock)>,
    /// The file's `$$` variables, for layout calculations.
    next_token: u64,
    /// Actions held for their triggers, with the window they belong to.
    held: HashMap<u64, (u32, Held)>,
    /// Held actions their trigger scripts let go on (or stopped): they
    /// resume when the job that ran the trigger ends, as FileMaker performs
    /// an event after its pre-event trigger's script; the job's final
    /// window would otherwise undo them.
    resumes: Vec<(u32, Held, bool, Option<Option<i64>>)>,
    /// The user's action applied next already passed its pre-event
    /// triggers (a trigger let it go on, it resumes after its save, or it
    /// is the save of a navigation whose OnRecordCommit ran).
    pub bypass: bool,
    /// The file's window opened and its first layout has not loaded yet:
    /// OnFirstWindowOpen and OnWindowOpen are due.
    pub window_opened: bool,
    /// Install OnTimer Script: interval and next time.
    /// Scripts the window asked for while one ran (timers, callbacks).
    queued: Vec<(u32, Start)>,
    /// The portal editor the user entered before the old field's exit
    /// trigger ran. Its enter trigger can be waiting behind that script.
    entered_during_exit: Option<PortalEntry>,
    /// The window whose record the worker saves or reverts for the user
    /// (`Start::Commit`, `Start::Revert`) until the job ends.
    saving: Option<u32>,
    pub(super) discard_offer: Option<(HiddenEdit, String)>,
    discarding: Option<HiddenEdit>,
    saving_record: Option<(u32, i64)>,
    /// Exit Application asked to quit: when its script has ended, every
    /// window of the file closes as Quit closes them.
    quit: bool,
    /// Files this job must leave open after interrupting Revert, including
    /// the file Quit was closing when Revert stopped it.
    closes_blocked_by_revert: BTreeSet<u64>,
    /// A close trigger's Close File or Exit Application took its close over
    /// (`take_over_close`): the close goes on once the script has ended.
    taken_over: bool,
    /// The file a script's own Close File closes once the script has ended
    /// (`close_after_script`).
    close_file: Option<u64>,
    /// Layout editing stays off between approval and the worker's last close.
    pub(super) closing_windows: Vec<u32>,
    /// The peer whose layout editing is held for an approved scripted close.
    pub(super) closing_peer: Option<u64>,
    /// What started each script sent to the worker, oldest first and at
    /// most [`STARTED_KEPT`]: for measures that run a file's scripts and
    /// triggers (`OpenMakerApp::scripts_started`).
    pub started: Vec<String>,
}

/// How many starts [`ScriptUi::started`] keeps.
const STARTED_KEPT: usize = 4096;

/// A start as [`ScriptUi::started`] records it: `Script 12`, `Button
/// Perform Script`, `LayoutEnter 7` (a trigger's event and script id), ...
fn described(start: &Start) -> String {
    match start {
        Start::Script { id } => format!("Script {id}"),
        Start::NewRecord { .. } => "New Record".into(),
        Start::Button { step, .. } => format!("Button {}", step.name()),
        Start::Trigger { event, script, .. } => format!("{event:?} {script}"),
        Start::WindowTransaction { script, .. } => format!("WindowTransaction {script}"),
        Start::Timer => "Timer".into(),
        Start::Idle => "Idle".into(),
        Start::Callback { .. } => "Callback".into(),
        Start::Commit => "Commit".into(),
        Start::DiscardHidden { .. } => "Discard Hidden Edit".into(),
        Start::Revert => "Revert".into(),
        Start::WebViewer { .. } => "WebViewer".into(),
    }
}

impl ScriptUi {
    /// The window takes no input from the user.
    pub fn busy(&self) -> bool {
        self.running && self.paused.is_none()
    }

    /// No pause waits for the user any more: the script ended, or the
    /// worker left the pause (another pause's answers would not be these).
    pub(super) fn end_pause(&mut self) {
        self.paused = None;
        self.pause_request = None;
        self.pause_answers.clear();
        self.answered_pause = None;
    }

    pub(super) fn discard_pending_close(&mut self) {
        self.closes_blocked_by_revert.clear();
        self.taken_over = false;
        self.quit = false;
        self.close_file = None;
    }

    /// What a script shows and waits on, if anything: the prompt's kind.
    pub fn prompt_kind(&self) -> Option<&'static str> {
        use crate::scripting::Prompt;
        Some(match &self.prompt.as_ref()?.prompt {
            Prompt::Alert { .. } => "alert",
            Prompt::Dialog(_) => "custom dialog",
            Prompt::PluginDialog { .. } => "plug-in alert",
            Prompt::SignIn { .. } => "sign-in",
            Prompt::Confirm { .. } => "confirmation",
            Prompt::Sort { .. } => "sort dialog",
            Prompt::Index { .. } => "index dialog",
            Prompt::Export(_) => "export dialog",
            Prompt::Pdf(_) => "PDF dialog",
            Prompt::PageSetup(_) => "page setup",
            Prompt::Print(_) => "print dialog",
            Prompt::Import(_) => "import dialog",
            Prompt::ImportSource(_) => "import source",
            Prompt::ContainerFile(_) => "file dialog",
            Prompt::ImportSummary { .. } => "import summary",
        })
    }

    /// The text of an error alert on screen.
    pub fn alert_text(&self) -> Option<&str> {
        match self.prompt.as_ref()? {
            PromptView {
                prompt: Prompt::Alert { .. },
                text,
                ..
            } => Some(text),
            _ => None,
        }
    }
}

impl OpenMakerApp {
    /// The viewport identity, without copying record drafts, find requests
    /// or catalog data during every paint.
    pub(super) fn scroll_context(&self) -> crate::scripting::ScrollContext {
        crate::scripting::ScrollContext {
            layout: self.w.session.as_ref().and_then(|s| s.layout),
            index: self.w.session.as_ref().map_or(0, |s| s.current),
            preview_page: self
                .w
                .session
                .as_ref()
                .and_then(crate::session::Session::planned_preview_position)
                .map_or(0, |p| p.0),
            mode: self.w.mode.runtime(),
            view: match self.w.view {
                ViewMode::Form => View::Form,
                ViewMode::List => View::List,
                ViewMode::Table => View::Table,
            },
        }
    }

    // A found-set portal uses the current record's named editor.
    // Keep the portal context only for that exact field and record.
    fn entered_found_row(&self) -> Option<crate::scripting::PortalRow> {
        let (layout, parent, row) = self.w.portal?;
        let session = self.w.session.as_ref()?;
        let field = self.w.document.active_object?;
        (self.w.document.active.is_some()
            && session.layout == Some(layout)
            && session.current_record()?.1.id == parent
            && session.current.checked_add(1) == Some(row.row)
            && crate::calc::layout_occurrence(session) == Some(row.occurrence)
            && row.field == Some(field)
            && row.repetition == 1
            && row.identity
                == Some(crate::scripting::PortalIdentity::Record(
                    u64::try_from(parent).ok()?,
                )))
        .then_some(row)
    }

    /// The record's own field a script's window update put the focus in,
    /// while its editor has not taken the keyboard yet and the window
    /// stays on the layout and record the script asked on (#1527).
    fn requested_focus(&self) -> Option<&crate::document::ScriptedFocus> {
        let document = &self.w.document;
        let session = self.w.session.as_ref()?;
        let record = self
            .script_edits()
            .map(|(id, _)| id)
            .or_else(|| session.current_record().map(|(_, record)| record.id));
        document.scripted_focus.as_ref().filter(|requested| {
            self.w.mode == Mode::Browse
                && document.focus.as_ref() == Some(&requested.field)
                && requested.layout == session.layout
                && requested.record == record
        })
    }

    fn requested_field(&self) -> Option<&String> {
        self.requested_focus().map(|requested| &requested.field)
    }

    /// A script can hand off a portal field before the editor on the
    /// previous row loses focus. Keep the worker's row and its identity
    /// together until the new editor takes over (script-runtime.md 13.24).
    /// The flag tells callers to ignore the previous editor, including
    /// when the worker left the portal and there is no new row, left the
    /// record's own field, or put the focus in another of its fields.
    fn window_portal(
        &self,
        session: &crate::session::Session,
    ) -> (Option<crate::scripting::PortalRow>, bool) {
        if self.w.mode == Mode::Find {
            return (None, false);
        }
        let document = &self.w.document;
        let left = document.portal_field_exit_pending
            || document.local_field_exit_pending
            || self.requested_field().is_some_and(|field| {
                document.active_related.is_some() || document.active.as_ref() != Some(field)
            });
        let (Some(layout), Some((_, record))) = (session.layout, session.current_record()) else {
            return (None, left);
        };
        let remembered = self
            .w
            .portal
            .filter(|(l, r, _)| *l == layout && *r == record.id);
        if document.portal_field_exit_pending || document.local_field_exit_pending {
            return (remembered.map(|(_, _, row)| row), true);
        }
        if let Some((layout, parent, row)) = remembered {
            if document.portal_focus.is_some_and(|focus| {
                focus.layout == u64::from(layout)
                    && focus.parent == parent
                    && focus.row == row.row
                    && Some(focus.field) == row.field
            }) {
                return (Some(row), true);
            }
        }
        // The worker's row stands with the field a script put the focus
        // in, whichever editor the last frame drew.
        if left {
            return (remembered.map(|(_, _, row)| row), true);
        }
        // A field entered outside the portal supersedes a remembered row.
        let row = if document.active.is_some() || document.active_related.is_some() {
            self.focused_portal_row()
                .or_else(|| self.entered_found_row())
        } else {
            remembered.map(|(_, _, row)| row)
        };
        (row, false)
    }

    /// The window as a script starts from.
    pub(super) fn window_state(&self) -> WindowState {
        let context = self.scroll_context();
        let session = self.w.session.as_ref();
        let (portal, pending) = session.map(|s| self.window_portal(s)).unwrap_or_default();
        let find = self
            .w
            .find
            .requests
            .iter()
            .map(|request| FindRequest {
                omit: request.omit,
                criteria: request
                    .criteria
                    .iter()
                    .filter(|(_, c)| !c.trim().is_empty())
                    .cloned()
                    .collect(),
            })
            .collect();
        let drafts = session
            .map(|s| self.w.document.changes(s))
            .unwrap_or_default();
        let layout = session.and_then(|s| s.layout);
        let (record, mut uncommitted, omitted_edit) = match self.script_edits() {
            Some((id, open)) => (Some(id), open.clone(), None),
            None => (
                session.and_then(|s| s.current_record()).map(|(_, r)| r.id),
                Uncommitted::default(),
                self.w
                    .uncommitted
                    .as_ref()
                    .map(|(l, r, _)| (*l, *r, self.w.script_edit_revision)),
            ),
        };
        uncommitted.ui_input = true;
        WindowState {
            id: self.w.id,
            hidden: self.w.hidden,
            layout,
            popovers: self.w.document.popovers().clone(),
            panels: self.w.document.panels.clone(),
            index: session.map_or(0, |s| s.current),
            // The page shown, also while no page of the report draws.
            preview_page: context.preview_page,
            mode: context.mode,
            view: context.view,
            views: self
                .w
                .views
                .iter()
                .map(|(l, v)| (*l, (*v).into()))
                .collect(),
            find,
            find_index: self.w.find.current,
            record,
            related_versions: self
                .w
                .calcs
                .cache
                .borrow()
                .records
                .iter()
                .filter_map(|(key, read)| {
                    read.as_ref()
                        .filter(|r| !r.no_access && !r.prepared_intent)
                        .and_then(|r| r.mod_count)
                        .map(|version| (*key, version))
                })
                .collect(),
            record_version: session.and_then(|s| {
                let id = record?;
                s.loaded_pages().find_map(|page| {
                    (Some(page.key.layout_id) == layout)
                        .then(|| page.data.versions.get(&id).copied())
                        .flatten()
                })
            }),
            // The user's own typing counts once the field is left. A
            // selected container is not typed into. Before the editor of
            // a field a script asked for draws, the script's own typing
            // into it counts, not every draft (#1527). Its draft is the
            // record's by id: a record the script just made may have no
            // page yet, and then no `drafts`.
            typing: match self.requested_focus() {
                Some(requested) => requested
                    .typing
                    .then(|| requested.field.clone())
                    .filter(|f| {
                        drafts.contains_key(f)
                            || layout.zip(record).is_some_and(|(layout, record)| {
                                self.w.document.edited_fields(layout, record).contains(f)
                            })
                    }),
                None => self.w.document.active.clone().filter(|f| {
                    !pending
                        && drafts.contains_key(f)
                        && session
                            .and_then(|s| self.w.document.selected_container(s))
                            .is_none_or(|c| c.field != *f)
                }),
            },
            drafts,
            focus: if self.w.mode == Mode::Find {
                self.w.find.focused_field.clone()
            } else if let Some(field) = self.requested_field() {
                Some(field.clone())
            } else if pending || self.w.document.active_related.is_some() {
                // A related field answers through its portal row (below).
                None
            } else {
                self.w.document.active.clone()
            },
            field_focus: false,
            object: self.w.document.active_object,
            numeric_focus: self
                .w
                .document
                .active_related
                .filter(|_| !pending)
                .map(|focus| (focus.object, focus.repetition)),
            select: false,
            portal,
            uncommitted,
            omitted_edit,
            input: (layout.zip(record)).map_or(0, |(l, r)| self.w.document.input(l, r)),
            title: self.w.title.clone(),
            toolbar: self.w.show_toolbar,
            toolbar_locked: self.w.toolbar_locked,
            formatting_allowed: self.w.formatting_allowed,
            touch_keyboard: self.w.touch_keyboard,
            menubar: self.w.menubar,
            zoom: self.w.document.zoom.percent(),
            zoom_locked: self.w.zoom_locked,
            // The user's selection in the field being typed in.
            selection: if self.w.mode == Mode::Browse && !pending {
                self.w.document.selection(layout, record)
            } else {
                None
            },
            requests: self.w.requests,
            sorted: self.w.found_set.is_some_and(|f| f.sorted),
            // Where the window was last drawn (each window's own).
            placement: self.w.placement.clone(),
            uuid: self.w.uuid.clone(),
            modifiers: 0,
            style: self.w.style,
            hidden_named: self.w.session.as_ref().is_some_and(|s| s.hidden_named),
        }
    }

    /// What `Get` reads of the window's focus, edits, find requests and
    /// sort in the layout's calculations: the answers a script
    /// started now reads (`WindowHost::session_info` over
    /// [`Self::window_state`]), without its reads from the provider. The
    /// active field's text is what its editor holds, else the record's
    /// stored text; a related field's editor not drawn yet holds nothing.
    pub(super) fn window_get_state(
        &self,
        session: &crate::session::Session,
        schema: Option<&om_data::host::CalcSchema>,
        info: &mut om_data::host::SessionInfo,
    ) {
        let find = self.w.mode == Mode::Find;
        let document = &self.w.document;
        let current = session.current_record().map(|(_, record)| record.id);
        info.sorted = self.w.found_set.is_some_and(|f| f.sorted);
        info.request_count = if find {
            self.w.find.len() as u64
        } else {
            self.w.requests
        };
        info.request_omit = find && self.w.find.current().omit;
        let objects = match &session.render {
            RenderState::Loaded(loaded) => Some(&loaded.layout.objects),
            _ => None,
        };
        let object_name = |id: u64| {
            objects
                .and_then(|o| o.get(id))
                .map(|o| o.name.clone().unwrap_or_default())
        };
        let (portal, pending) = self.window_portal(session);
        let related = document.active_related.filter(|_| !find && !pending);
        info.active_portal_row_number = Some(portal.map_or(0, |row| row.row));
        if find {
            if let Some(field) = &self.w.find.focused_field {
                (info.active_field_name, info.active_field_table_name) =
                    crate::calc::focus_names(field, &info.layout_table_name);
                info.active_field_contents = self
                    .w
                    .find
                    .current()
                    .get(field)
                    .unwrap_or_default()
                    .to_owned();
            }
        } else if let Some((object, repetition)) =
            related.map(|f| (f.object, f.repetition)).or_else(|| {
                portal
                    .filter(|_| pending)
                    .and_then(|row| Some((row.field?, row.repetition)))
            })
        {
            // A portal row's field, a related field outside portals, or a
            // later repetition of the record's own field.
            let names = objects
                .and_then(|o| o.get(object)?.field_spec())
                .zip(schema)
                .and_then(|(spec, schema)| {
                    let occurrence = om_layout::occurrence_id(spec.table_key)?;
                    Some((
                        schema.field(occurrence, spec.field_id()?)?.name.clone(),
                        schema.occurrence(occurrence)?.name.clone(),
                    ))
                });
            if let Some((name, table)) = names {
                info.active_field_name = name;
                info.active_field_table_name = table;
            }
            info.active_repetition_number = Some(u64::from(repetition.max(1)));
            info.active_field_contents = related
                .and_then(|focus| document.related_text(&focus.field))
                .unwrap_or_default()
                .to_owned();
            if portal.is_some() {
                info.active_layout_object = object_name(object);
            }
        } else if let Some(name) = self
            .requested_field()
            .or_else(|| document.active.as_ref().filter(|_| !pending))
        {
            info.active_field_name = name.clone();
            info.active_field_table_name = info.layout_table_name.clone();
            info.active_field_contents = document.value(session, name).unwrap_or_default();
        } else if let Some(row) = portal {
            info.active_layout_object = object_name(row.field.unwrap_or(row.object));
        }
        // The record's open state and changed fields.
        let uncommitted = self.uncommitted();
        let drafts = document.changes(session);
        let new = uncommitted.is_some_and(|u| u.new);
        info.record_open_state = Some(if find {
            0
        } else if new {
            1
        } else if !drafts.is_empty()
            || document.related_edited(session)
            || uncommitted.is_some_and(|u| {
                !u.cells.is_empty()
                    || u.discarded_related_draft
                    || u.related.iter().any(|d| d.deleted)
            })
        {
            2
        } else {
            0
        });
        let table = crate::calc::layout_occurrence(session)
            .zip(schema)
            .and_then(|(occurrence, schema)| schema.table_of(occurrence))
            .map(|table| table.id);
        let open_parent = table
            .zip(current)
            .filter(|_| info.record_open_state != Some(0));
        info.open_related_records = uncommitted
            .filter(|_| !find)
            .map_or(0, |u| u.open_related_records(open_parent));
        let (Some(table), Some(record), Mode::Browse) = (table, current, self.w.mode) else {
            return;
        };
        // The user's typing counts once the field is left. A selected
        // container is not typed into.
        let typing = document.active.clone().filter(|f| {
            !pending
                && drafts.contains_key(f)
                && document
                    .selected_container(session)
                    .is_none_or(|c| c.field != *f)
        });
        // The record's own later repetitions: a script's cells, and the
        // user's typing into them but for the one being typed into, a
        // cell of this record (another related record's cell of the same
        // id is not it).
        let parent = u64::try_from(record).ok();
        let focused = related
            .filter(|f| {
                f.portal.is_none()
                    && f.field.table == table
                    && parent.is_some_and(|p| f.field.row == RelatedRow::Record(p))
            })
            .map(|f| f.field.field);
        let scripted = uncommitted
            .into_iter()
            .flat_map(|u| u.cells.keys().copied());
        let drafted = uncommitted.into_iter().flat_map(|u| {
            u.related
                .iter()
                .filter(|d| d.table == table && d.record == parent && !d.deleted)
                .flat_map(|d| d.cells.keys().copied())
        });
        let typed = document
            .related_edits(session.layout.unwrap_or_default(), record)
            .into_iter()
            .filter(|edit| {
                edit.field.table == table
                    && parent.is_some_and(|p| edit.field.row == RelatedRow::Record(p))
            })
            .map(|edit| edit.field.field)
            .chain(drafted)
            .filter(|cell| Some(*cell) != focused);
        let entered = match uncommitted {
            Some(u) if u.new => u.entered.clone(),
            _ => Vec::new(),
        };
        info.modified_fields = self.w.calcs.modified_fields(crate::calc::ModifiedInputs {
            table,
            drafts: drafts.into_keys().collect(),
            typing,
            cells: scripted.chain(typed).collect(),
            entered,
        });
    }

    /// The portal row of the related field the user's focus is in, that
    /// field active in it (#1005).
    fn focused_portal_row(&self) -> Option<crate::scripting::PortalRow> {
        let focus = self.w.document.active_related?;
        let identity = match focus.field.row {
            crate::document::RelatedRow::Record(record) => self.row_identity(record, None),
            // The creation row's editor names the record typing into it
            // begins: that draft once there is one (the user typed), else
            // the creation row.
            crate::document::RelatedRow::New { id, .. } => self
                .row_identity(0, Some(super::UnsavedRow::Begun(id)))
                .or(Some(crate::scripting::PortalIdentity::Creation)),
        };
        Some(crate::scripting::PortalRow {
            object: focus.portal?,
            occurrence: focus.occurrence,
            row: focus.row?,
            identity,
            // The row painted for that record: its identity holds in a
            // portal that sorts or filters its rows too (#1027).
            binding: crate::scripting::PortalBinding::Identity,
            field: Some(focus.object),
            repetition: focus.repetition,
        })
    }

    /// A script can leave an edit before the desktop has the record's
    /// page. A close or move must still save it. Send the worker the same
    /// record id it checks on a read, even while the page is loading.
    pub(super) fn script_edits(&self) -> Option<(i64, &Uncommitted)> {
        Self::script_edits_in(&self.w)
    }

    fn script_edits_in(doc: &super::windows::Doc) -> Option<(i64, &Uncommitted)> {
        let (layout, record, open) = doc.uncommitted.as_ref()?;
        let session = doc.session.as_ref()?;
        (session.layout == Some(*layout)
            && session
                .current_record()
                .is_none_or(|(_, r)| r.id == *record))
        .then_some((*record, open))
    }

    /// Only show edits on the record the desktop has loaded.
    pub(super) fn uncommitted(&self) -> Option<&Uncommitted> {
        let session = self.w.session.as_ref()?;
        let record = session.current_record()?.1.id;
        self.w
            .uncommitted
            .as_ref()
            .filter(|(l, r, _)| Some(*l) == session.layout && *r == record)
            .map(|(_, _, open)| open)
    }

    /// Put the user's edits of related records made through the current
    /// record (`DocumentState::related_edits`) with what the record keeps
    /// uncommitted, where the worker's commit and revert find them beside
    /// what scripts left: a field the user typed holds the typed value,
    /// one the user typed back to its stored value goes. A record's
    /// related records are committed with it (script-runtime.md 13.24).
    pub(super) fn sync_related_edits(&mut self) {
        let Some(session) = &self.w.session else {
            return;
        };
        let (Some(layout), Some((_, record))) = (session.layout, session.current_record()) else {
            return;
        };
        let parent = record.id;
        if self
            .w
            .uncommitted
            .as_ref()
            .is_some_and(|(l, r, _)| (*l, *r) != (layout, parent))
        {
            // Another record's (a held save): not this record's to change.
            return;
        }
        let edits = self.w.document.related_edits(layout, parent);
        if edits.is_empty() && self.w.uncommitted.is_none() {
            return;
        }
        let mut open = self
            .w
            .uncommitted
            .take()
            .map(|(_, _, open)| open)
            .unwrap_or_default();
        for draft in &mut open.related {
            let Some(record) = draft.record else {
                continue;
            };
            let (table, cells) = (draft.table, &mut draft.cells);
            draft.typed.retain(|cell| {
                let kept = edits.iter().any(|edit| {
                    (edit.field.table, edit.field.row, edit.field.field)
                        == (table, RelatedRow::Record(record), *cell)
                });
                if !kept {
                    if let Some(assigned) = draft.assigned_inputs.get(cell) {
                        cells.insert(*cell, assigned.clone());
                        draft.saved.remove(cell);
                    } else {
                        cells.remove(cell);
                    }
                }
                kept
            });
        }
        // Records begun in creation rows, by the window's id for each: one
        // record to create apiece, holding what the user typed.
        let mut rows: BTreeMap<(u64, u64), Vec<&RelatedEdit>> = BTreeMap::new();
        for edit in &edits {
            if let RelatedRow::New { occurrence, id } = edit.field.row {
                rows.entry((occurrence, id)).or_default().push(edit);
            }
        }
        for draft in open.related.iter_mut().filter(|d| d.begun.is_some()) {
            // What the user no longer has typed goes; what a step set stays
            // (a record no field of which is left goes, below).
            let edits = draft
                .begun
                .and_then(|id| rows.get(&(draft.occurrence, id)))
                .map(Vec::as_slice)
                .unwrap_or_default();
            for cell in draft.typed.clone() {
                if !edits.iter().any(|edit| edit.field.field == cell) {
                    draft.typed.remove(&cell);
                    draft.cells.remove(&cell);
                    draft.first_totals.remove(&cell);
                    draft.assigned_inputs.remove(&cell);
                }
            }
        }
        for ((occurrence, id), edits) in &rows {
            let at = match open
                .related
                .iter()
                .position(|d| d.begun == Some(*id) && d.occurrence == *occurrence)
            {
                Some(at) => at,
                None => {
                    open.related.push(RelatedDraft {
                        first_totals: Default::default(),
                        inserted: Default::default(),
                        line_display: Default::default(),
                        assigned_inputs: Default::default(),
                        key: crate::scripting::DraftKey::fresh(),
                        reserved: None,
                        matched_cells: Default::default(),
                        occurrence: *occurrence,
                        table: edits[0].field.table,
                        record: None,
                        cells: Cells::new(),
                        typed: BTreeSet::new(),
                        version: None,
                        begun: Some(*id),
                        matched: false,
                        initial_number: None,
                        inserted_line: None,
                        creation_parent: None,
                        first_related_key: None,
                        related_self: None,
                        deleted: false,
                        saved: BTreeMap::new(),
                        prepared: None,
                    });
                    open.related.len() - 1
                }
            };
            let draft = &mut open.related[at];
            for edit in edits {
                let value = (!edit.value.is_empty()).then(|| edit.value.clone());
                if draft.cells.get(&edit.field.field) != Some(&value) {
                    // A keystroke starts a new entry even when a total
                    // still uses the value read before typing (13.24).
                    if let Some(readings) = draft.first_totals.get_mut(&edit.field.field) {
                        // A background save can stop in OnObjectSave or
                        // in OnRecordCommit after the field was saved.
                        // Both keep the prepared price and first totals.
                        readings.retyping |= readings.reached_save
                            && !draft.matched
                            && draft
                                .prepared
                                .as_ref()
                                .is_some_and(|p| !p.values.is_empty() && p.over == draft.cells);
                        if readings.keep_on_entry || readings.retyping {
                            readings.assigned = false;
                            readings.reached_save = false;
                        } else {
                            draft.first_totals.remove(&edit.field.field);
                        }
                    }
                }
                draft.cells.insert(edit.field.field, value);
                draft.typed.insert(edit.field.field);
            }
        }
        for edit in edits {
            let RelatedRow::Record(record) = edit.field.row else {
                continue;
            };
            let (table, cell) = (edit.field.table, edit.field.field);
            let value = (!edit.value.is_empty()).then_some(edit.value);
            match open
                .related
                .iter_mut()
                .find(|d| d.table == table && d.record == Some(record))
            {
                // A script deleted the record (Delete Portal Row).
                Some(draft) if draft.deleted => {}
                Some(draft) => {
                    draft.cells.insert(cell, value);
                    draft.typed.insert(cell);
                    draft.version = draft.version.or(edit.version);
                }
                None => open.related.push(RelatedDraft {
                    first_totals: Default::default(),
                    inserted: Default::default(),
                    line_display: Default::default(),
                    assigned_inputs: Default::default(),
                    key: crate::scripting::DraftKey::fresh(),
                    reserved: None,
                    matched_cells: Default::default(),
                    occurrence: edit.occurrence,
                    table,
                    record: Some(record),
                    cells: [(cell, value)].into(),
                    typed: [cell].into(),
                    version: edit.version,
                    begun: None,
                    matched: false,
                    initial_number: None,
                    inserted_line: None,
                    creation_parent: None,
                    first_related_key: None,
                    related_self: None,
                    deleted: false,
                    saved: BTreeMap::new(),
                    prepared: None,
                }),
            }
        }
        // A script's records to create always hold their match fields.
        open.related.retain(|d| d.deleted || !d.cells.is_empty());
        self.w.uncommitted = (!open.is_empty()).then_some((layout, parent, open));
    }

    /// A script starting or resuming after a background click must see
    /// the selected record, or Set Field can use the first match (13.24).
    /// Only a new click can replace a button's or scripted move's target.
    pub(super) fn sync_portal_selection(&mut self, leaving_field: bool) {
        let clicked = self.w.document.row_clicked && !self.script.busy();
        if clicked && (leaving_field || self.w.document.holding_field_exit()) {
            // Track the clicked record through any edit preparation, but
            // let the field's exit run before a script can target that row.
            self.w.portal = None;
            return;
        }
        self.update_portal_selection(clicked);
    }

    fn update_portal_selection(&mut self, clicked: bool) {
        use crate::scripting::{PortalBinding, PortalIdentity, PortalRow};

        let bound = self
            .w
            .portal
            .filter(|(_, _, row)| row.binding == PortalBinding::Selection);
        if bound.is_none() && !clicked {
            return;
        }
        let selection = self
            .selected_portal_row()
            .filter(|_| self.w.mode == Mode::Browse);
        self.w.portal = match (selection, bound) {
            (Some(row), _) => {
                let active = PortalRow {
                    object: row.portal,
                    occurrence: row.occurrence,
                    row: row.number as u64,
                    identity: Some(PortalIdentity::Record(row.record)),
                    binding: PortalBinding::Selection,
                    field: None,
                    repetition: 1,
                };
                self.w
                    .session
                    .as_ref()
                    .and_then(|s| s.layout)
                    .map(|layout| (layout, row.parent, active))
            }
            // The refreshed portal dropped the row from Delete Record's
            // selection. Keep the script's target missing until it moves
            // or ends. A write must fail even if the order is unknown.
            (None, Some((layout, parent, mut row)))
                if (self.w.document.selected_record_gone || row.identity.is_none())
                    && self.script.running
                    && self.w.mode == Mode::Browse
                    && self.current_layout_record() == Some((u64::from(layout), parent))
                    && self.w.document.active.is_none() =>
            {
                row.identity = None;
                Some((layout, parent, row))
            }
            _ => None,
        };
    }

    /// The portal row the user selected on the current record, if any.
    pub(super) fn selected_portal_row(&self) -> Option<SelectedRow> {
        let session = self.w.session.as_ref()?;
        let parent = session.current_record()?.1.id;
        let layout = u64::from(session.layout?);
        self.w
            .document
            .selected_row
            .filter(|row| (row.layout, row.parent) == (layout, parent))
    }

    /// Whether the account may change the file's design (File > Manage,
    /// Layout mode, Script Workspace): every set but the built-in [Data
    /// Entry Only] and [Read-Only Access], whose layouts are view only,
    /// scripts executable only and which may not manage the database
    /// (session-identity.md 2.2, 2.3). A set the host did not verify as
    /// built in is left to the host, which refuses design changes it does
    /// not allow.
    pub(super) fn design_allowed(&self) -> bool {
        self.w
            .calcs
            .schema()
            .and_then(|schema| schema.authenticated_account.set_access.as_ref())
            .is_none_or(om_data::host::security::SetAccess::changes_design)
    }

    /// The actions that change or open the file's design.
    pub(super) fn changes_design(action: &Action) -> bool {
        matches!(
            action,
            Action::ManageDatabase
                | Action::ManageSecurity
                | Action::ManageValueLists
                | Action::ManageLayouts
                | Action::NewLayout
                | Action::CreateLayout(_)
                | Action::DuplicateLayout(_)
                | Action::DeleteLayout(_)
                | Action::LayoutSetup
                | Action::SetUpLayout(_)
                | Action::ConfirmDeleteLayout
                | Action::SaveLayout
                | Action::DeleteLayoutObject
                | Action::ScriptWorkspace
                | Action::SetMode(Mode::Layout)
        )
    }

    /// Whether Delete Record is available: with a portal row selected,
    /// when the portal allows deleting its records (`FMWindowModel`'s
    /// check, layout-model.md 5.3.2), else when the layout's table does.
    pub(super) fn delete_enabled(&self) -> bool {
        !self.w.document.pending
            && match self.selected_portal_row() {
                Some(row) => row.deletes,
                None => self.w.record_capabilities.delete,
            }
    }

    /// Delete Record on portal row `row`: its record is deleted with the
    /// current record's next commit, as Delete Portal Row deletes it
    /// (script-runtime.md 13.24), and Revert Record brings it back; the
    /// user's edits of it go with it.
    pub(super) fn delete_portal_row(&mut self, row: SelectedRow) {
        let Some((layout, _)) = self.delete_target() else {
            return;
        };
        // A refresh can move the selected record while the confirmation
        // is open. Only its display number may have changed.
        let Some(current) = self.selected_portal_row() else {
            return;
        };
        if current
            != (SelectedRow {
                number: current.number,
                ..row
            })
        {
            return;
        }
        self.sync_related_edits();
        if self
            .w
            .uncommitted
            .as_ref()
            .is_some_and(|(l, r, _)| (*l, *r) != (layout, row.parent))
        {
            return;
        }
        let mut open = self
            .w
            .uncommitted
            .take()
            .map(|(_, _, open)| open)
            .unwrap_or_default();
        let key = crate::scripting::DraftKey::fresh();
        open.related.retain_mut(|draft| {
            if draft.table != row.table || draft.record != Some(row.record) {
                return true;
            }
            // The worker checks field types and provider ownership on
            // discard. Keep only possible library references until then.
            draft.cells.retain(|_, value| {
                value
                    .as_deref()
                    .and_then(om_data::containers::reference)
                    .is_some()
            });
            if !draft.cells.is_empty() {
                open.deleted_row_containers
                    .insert(key, std::mem::take(&mut draft.cells));
            }
            false
        });
        open.related.push(RelatedDraft {
            first_totals: Default::default(),
            inserted: Default::default(),
            line_display: Default::default(),
            assigned_inputs: Default::default(),
            key,
            reserved: None,
            matched_cells: Default::default(),
            occurrence: row.occurrence,
            table: row.table,
            record: Some(row.record),
            cells: Cells::new(),
            typed: BTreeSet::new(),
            version: None,
            begun: None,
            matched: false,
            initial_number: None,
            inserted_line: None,
            creation_parent: None,
            first_related_key: None,
            related_self: None,
            deleted: true,
            saved: BTreeMap::new(),
            prepared: None,
        });
        self.w.uncommitted = Some((layout, row.parent, open));
        self.w.document.retain_related(|field| {
            !(field.table == row.table && field.row == RelatedRow::Record(row.record))
        });
        self.w.document.selected_row = None;
    }

    /// Whether the current record has unsaved changes: the user's, or
    /// what scripts left on it.
    pub(super) fn record_modified(&self) -> bool {
        self.w
            .session
            .as_ref()
            .is_some_and(|s| !self.w.document.changes(s).is_empty())
            || self.script_edits().is_some()
    }

    /// The user saves (`Start::Commit`) or reverts (`Start::Revert`) a
    /// record scripts left changes on: the worker does it, with those
    /// changes; the window waits as for its own save.
    pub(super) fn save_on_worker(&mut self, ctx: &egui::Context, start: Start) {
        // Recovery can ask for a revert directly, without a menu action.
        if self.worker_stopped {
            self.fail(&crate::worker::stopped_error());
            return;
        }
        self.w.document.pending = true;
        self.w.in_flight = Some(super::recovery::Write::Scripted);
        self.start_script(ctx, start);
    }

    /// The worker's save or revert ended (with its script job): a
    /// navigation the save waited for goes on when the record kept
    /// nothing unsaved; after a failure (its message shown) it is
    /// dropped.
    fn saved_on_worker(&mut self, ctx: &egui::Context) {
        let Some(id) = self.script.saving.take() else {
            return;
        };
        let saved_record = self.script.saving_record.take();
        self.with_window(id, |app| {
            app.w.document.pending = false;
            app.w.in_flight = None;
            let refusal = app.w.worker_save_failure.take();
            let deferred = app.w.deferred_action.take();
            if app.record_modified() {
                // The save failed: the action it held goes (closing the
                // file stops here); a later one runs its own triggers.
                app.cancel_close(deferred.as_ref().and_then(Action::close_id));
                // Saved in some files but not all: the provider keeps it,
                // and the window shows it frozen until it is settled (#1006).
                if let Some((_, _, error)) = &refusal {
                    let partly = error
                        .commit
                        .iter()
                        .any(|file| file.outcome != om_data::FileOutcome::NotSubmitted);
                    if partly {
                        app.w.unsettled = Some(error.commit.clone());
                        app.refresh_capabilities(ctx);
                    }
                }
                if let Some((layout, record, error)) = refusal {
                    if app.w.retained.contains_key(&(layout, record))
                        && app.recheck_refused_save(ctx, layout, record, &error)
                    {
                        app.error = None;
                    }
                }
                return;
            }
            if let Some((layout, record)) = saved_record {
                app.recovered_record_saved(ctx, layout, record);
            }
            // The commit's page refresh fulfills a deferred Refresh Window.
            if let Some(action) = deferred.filter(|a| *a != Action::Refresh) {
                app.resume_saved_action(ctx, action);
            }
        });
    }

    /// Continue the action a successful save held. Its pre-event triggers
    /// (OnRecordCommit, OnLayoutExit, OnModeExit) already let it go on
    /// before the save; they do not run again.
    pub(super) fn resume_saved_action(&mut self, ctx: &egui::Context, action: Action) {
        self.script.bypass = true;
        self.apply(ctx, action);
        self.script.bypass = false;
    }

    /// Where the window is on the desktop, as it was last drawn (in its
    /// own viewport), else as the current viewport reports it.
    pub(super) fn placement(&self, ctx: &egui::Context) -> crate::desktop::Placement {
        self.w.placement.clone().unwrap_or_else(|| {
            crate::desktop::placement(
                ctx,
                self.w.content_rect,
                self.w.show_toolbar,
                self.w.bars,
                self.w.menu_drawn,
                self.w.menu_height,
            )
        })
    }

    fn session_context(&self) -> SessionContext {
        let target = self.w.session.as_ref().map(|s| &s.target);
        SessionContext {
            host: target.map(|t| t.host.clone()).unwrap_or_default(),
            file: target.map(|t| t.file.clone()).unwrap_or_default(),
            account: self.w.calcs.account.clone(),
            local: target.and_then(|t| t.local.clone()),
        }
    }

    /// Run a script on the worker. Nothing starts once the connection to
    /// the host is lost: the worker would never get the job, and the window
    /// would wait for a script that does not run.
    pub(super) fn start_script(&mut self, ctx: &egui::Context, start: Start) {
        if self.w.session.is_none() || self.w.connection_lost.is_some() {
            return;
        }
        if self.script.busy() {
            // Timers and callbacks wait for the running script.
            self.script.queued.push((self.w.id, start));
            return;
        }
        // A queued save has not started yet. Only this job's completion
        // may finish it, never the preceding trigger's Finished event.
        if matches!(&start, Start::Commit | Start::Revert) {
            self.script.saving = Some(self.w.id);
            self.script.saving_record = self
                .w
                .uncommitted
                .as_ref()
                .map(|(layout, record, _)| (*layout, *record))
                .or_else(|| {
                    let session = self.w.session.as_ref()?;
                    Some((session.layout?, session.current_record()?.1.id))
                });
            self.w.worker_save_failure = None;
        }
        self.start_script_now(ctx, start);
    }

    /// Send the job to the worker at once, also while a script runs: a
    /// web viewer's `FileMaker.PerformScript` applies its option to the
    /// running script there (the worker queues it between steps).
    pub(super) fn start_script_now(&mut self, ctx: &egui::Context, start: Start) {
        if self.w.session.is_none() || self.w.connection_lost.is_some() {
            return;
        }
        if self.worker_stopped {
            self.fail(&crate::worker::stopped_error());
            return;
        }
        // The menus' New Record focus is that job's alone (`Action::NewRecord`).
        self.w.new_record_focus = false;
        // Every dispatch path, including focus triggers and callbacks,
        // queues its accepted draft versions before the job carrying edits.
        self.retain_drafts(ctx);
        self.sync_related_edits();
        let mut window = self.window_state();
        if matches!(&start, Start::Revert) {
            if let Some((layout, record, open)) =
                self.w.uncommitted.as_ref().filter(|(layout, record, _)| {
                    self.w.recovery.as_ref().is_some_and(|r| {
                        r.records
                            .get(&(*layout, *record))
                            .is_some_and(|c| c.hold.is_some())
                    })
                })
            {
                // Discard still belongs to the held record if a peer
                // deleted it and the visible page moved to another row.
                window.layout = Some(*layout);
                window.record = Some(*record);
                window.uncommitted = open.clone();
                window.omitted_edit = None;
                window.drafts = self.record_drafts(*layout, *record);
            }
        }
        window.placement = Some(self.placement(ctx));
        window.modifiers = ctx.input(|i| modifier_keys(i.modifiers));
        if self.script.started.len() < STARTED_KEPT {
            self.script.started.push(described(&start));
        }
        // A queued trigger can run on top as soon as the script pauses.
        // Remember Run until the document can actually show Continue.
        if matches!(start, Start::Script { .. }) {
            self.script.workspace_run = self.workspace_focused(ctx);
        } else if !self.script.running {
            self.script.workspace_run = false;
        }
        let job = ScriptJob {
            start,
            window,
            others: self.other_window_states(),
            peer_windows: self.peer_window_states(),
            context: self.session_context(),
        };
        if !self.script.running {
            self.script.entered_during_exit = None;
            self.script.owner_file = Some(self.w.file_id);
        }
        self.script.running = true;
        // A job started during a pause runs on top of the paused script:
        // the window takes no input (and queues further jobs) until it
        // ends or pauses again.
        self.script.paused = None;
        self.request(ctx, Request::Script(Box::new(job)));
    }

    /// The next job queued while a script ran, in its own window, now that
    /// the window takes jobs again (the script ended, or paused: a queued
    /// save or trigger runs on top of the paused script). A job whose
    /// window closed meanwhile goes with it.
    fn start_queued(&mut self, ctx: &egui::Context) {
        while !self.script.busy() && !self.script.queued.is_empty() {
            let (id, start) = self.script.queued.remove(0);
            self.with_window(id, |app| app.start_script(ctx, start));
        }
    }

    /// The menus' New Record or Duplicate Record: step `id` with the
    /// desktop's first-field focus once it ends (`new_record_focus`), when
    /// it starts now; one queued behind a running script keeps the step's.
    pub(super) fn run_new_record_step(&mut self, ctx: &egui::Context, id: u16) {
        let queued = self.script.queued.len();
        self.run_step(ctx, id, 0);
        self.w.new_record_focus = self.script.queued.len() == queued && self.script.busy();
    }

    /// The field New Record/Request puts the focus in: the first field
    /// object of the layout's stored tab order, of the window's table, as
    /// the step picks it (scripting `focus_first_field`).
    fn first_tab_field(&self) -> Option<String> {
        let RenderState::Loaded(render) = &self.w.session.as_ref()?.render else {
            return None;
        };
        let alias = render.layout.def.as_ref().map_or(0, |d| d.table_alias_key);
        om_data::host::layout_objects::first_in_tab_order(&render.layout)
            .filter(|o| o.field_spec().is_some_and(|s| s.table_key == alias))
            .and_then(|o| render.field_bindings.get(&o.id).cloned())
    }

    /// A single step through the script engine (menu commands, the
    /// Find mode buttons).
    pub(super) fn run_step(&mut self, ctx: &egui::Context, id: u16, flags: u32) {
        use super::steps::{INSERT_AUDIO_VIDEO, INSERT_FILE, INSERT_PDF, INSERT_PICTURE};
        // Relookup's menu item is checked again here: text typed in the
        // frame of the click, or an edit the step was held behind, makes
        // the record one with something to commit, which the step would
        // commit past the field's triggers (#624). It then does nothing.
        if id == om_data::scripts::relookup::STEP_ID && !self.relookup_available() {
            return;
        }
        // The Insert menu fills the selected container only while its
        // object still takes entry (and PDF and Audio/Video only an
        // interactive one), as when the menu offered it.
        if matches!(
            id,
            INSERT_PICTURE | INSERT_FILE | INSERT_PDF | INSERT_AUDIO_VIDEO
        ) {
            let fillable = self.w.session.as_ref().is_some_and(|session| {
                self.w
                    .document
                    .selected_container(session)
                    .is_some_and(|selection| {
                        selection.allows_entry(session)
                            && (matches!(id, INSERT_PICTURE | INSERT_FILE)
                                || selection.is_interactive(session))
                    })
            });
            if !fillable {
                return;
            }
        }
        let step = ScriptStep {
            opcode: id as i16,
            flags,
            ..Default::default()
        };
        // A related container selected in a portal row: the step runs with
        // that row active and its field focused (the Insert menu fills it).
        let row = self.w.session.as_ref().and_then(|session| {
            let selection = self.w.document.selected_container(session)?;
            let row = selection.row?;
            Some(crate::scripting::PortalRow {
                object: row.portal,
                occurrence: row.occurrence,
                row: row.number as u64,
                identity: self.row_identity(row.record, row.unsaved),
                binding: crate::scripting::PortalBinding::Position,
                field: Some(selection.object),
                repetition: 1,
            })
        });
        // A button's step 7 and a command requested while a script runs
        // cannot supply a known empty scope for creation defaults.
        if id == super::steps::NEW_RECORD && !self.script.running {
            self.start_script(ctx, Start::NewRecord { portal: row });
            return;
        }
        if let Some(row) = row {
            self.start_script(
                ctx,
                Start::Button {
                    step: Box::new(step),
                    formula: None,
                    literal: String::new(),
                    portal: Some(row),
                },
            );
            return;
        }
        self.run_command(ctx, step);
    }

    /// The toolbar's Quick Find: Perform Quick Find (150) with `text`, as a
    /// button runs it, so a no-match reports as the step does.
    pub(super) fn quick_find(&mut self, ctx: &egui::Context, text: String) {
        use om_data::formula::{polish, Expr, Text};
        let mut step = ScriptStep::new(super::steps::PERFORM_QUICK_FIND);
        let literal = polish::encode(&Expr::Text(Text::plain(text)));
        step.set_calculation(0, Some(&om_data::Calculation::new(None, literal)));
        self.run_command(ctx, step);
    }

    /// Run a command that is one script step, as a button runs it.
    pub(super) fn run_command(&mut self, ctx: &egui::Context, step: ScriptStep) {
        self.start_script(
            ctx,
            Start::Button {
                step: Box::new(step),
                formula: None,
                literal: String::new(),
                portal: None,
            },
        );
    }

    // ----- triggers of the user's actions ---------------------------------------

    /// The layout's trigger record for `event` (or the object's); a file
    /// event's from the file's document preferences.
    fn trigger_record(
        &self,
        event: TriggerEvent,
        object: Option<u64>,
    ) -> Option<om_layout::ScriptTrigger> {
        if object.is_none() {
            if let Some(trigger) = self.file_trigger(event) {
                return Some(trigger);
            }
        }
        let RenderState::Loaded(render) = &self.w.session.as_ref()?.render else {
            return None;
        };
        match object {
            Some(object) => {
                crate::scripting::object_trigger(&render.layout, object, event).cloned()
            }
            None => crate::scripting::layout_trigger(&render.layout, event).cloned(),
        }
    }

    /// A file trigger as a trigger record: the script of `event` in the
    /// file's document preferences, in this file, in every mode, without a
    /// parameter.
    fn file_trigger(&self, event: TriggerEvent) -> Option<om_layout::ScriptTrigger> {
        let options = self.w.calcs.schema()?.file_options.as_ref()?;
        Some(om_layout::ScriptTrigger {
            event: event.id(),
            script: Some(options.trigger(event.id())?),
            file_reference: None,
            external: false,
            modes: 7,
            option: 0,
            extra: Vec::new(),
            parameter: None,
        })
    }

    /// The layout object that shows `field`.
    fn field_object(&self, field: &str) -> Option<u64> {
        let RenderState::Loaded(render) = &self.w.session.as_ref()?.render else {
            return None;
        };
        crate::scripting::field_object(render, field)
    }

    /// The object a focus change names: the one painted with the focus,
    /// else the first showing its field. Duplicate objects of one field
    /// have their own triggers.
    fn focused_object(&self, (field, object): &Focused) -> Option<u64> {
        object.or_else(|| self.field_object(field))
    }

    /// When `object` is a checkbox or radio button set, the layout and
    /// current record its keystrokes go to.
    fn option_set_keys(&self, object: u64) -> Option<(u64, i64)> {
        let session = self.w.session.as_ref()?;
        let RenderState::Loaded(render) = &session.render else {
            return None;
        };
        render
            .layout
            .objects
            .get(object)?
            .field_obj
            .as_ref()
            .filter(|field| matches!(field.display_type, 3 | 4))?;
        Some((render.layout.id, session.current_record()?.1.id))
    }

    /// Fire `event`'s trigger, holding `held` until its script ends.
    /// Returns whether a trigger fired. None fires once the connection to
    /// the host is lost: what the window still does then happens at once.
    pub(super) fn fire(
        &mut self,
        ctx: &egui::Context,
        event: TriggerEvent,
        object: Option<u64>,
        held: Option<Held>,
        info: TriggerInfo,
    ) -> bool {
        self.fire_with(ctx, event, object, held, info, false)
    }

    /// [`Self::fire`]; `prepare`: the records begun in portals' creation
    /// rows are previewed before the script reads them (an ordinary
    /// commit's OnObjectSave, `Start::Trigger::prepare`, #1047).
    pub(super) fn fire_with(
        &mut self,
        ctx: &egui::Context,
        event: TriggerEvent,
        object: Option<u64>,
        held: Option<Held>,
        info: TriggerInfo,
        prepare: bool,
    ) -> bool {
        // Nor while a reconnect holds edits: a script could save them.
        if self.worker_stopped || self.w.connection_lost.is_some() || self.recovery_holds() {
            return false;
        }
        let Some(record) = self.trigger_record(event, object) else {
            return false;
        };
        let Some(script) = record.script else {
            return false;
        };
        let action = held.map(|held| {
            self.script.next_token += 1;
            let token = UI_TOKEN | self.script.next_token;
            self.script.held.insert(token, (self.w.id, held));
            token
        });
        // A related field the user is in keeps the focus through its
        // trigger's script (`hold_related_focus`).
        if matches!(
            event,
            TriggerEvent::ObjectEnter | TriggerEvent::ObjectModify
        ) {
            self.w.document.hold_related_focus();
        }
        self.start_script(
            ctx,
            Start::Trigger {
                event,
                script,
                file_reference: record.file_reference,
                parameter: record
                    .parameter
                    .as_ref()
                    .map(crate::scripting::host::parameter),
                modes: record.modes,
                action,
                info: Box::new(info),
                prepare,
            },
        );
        true
    }

    /// Start the OnWindowTransaction of the user's commit, if the file has
    /// one ([`Self::window_transaction`]); it waits for a running script.
    pub(super) fn start_transaction(&mut self, ctx: &egui::Context, transaction: Option<Start>) {
        if let Some(start) = transaction {
            self.start_script(ctx, start);
        }
    }

    /// Whether every field of `values` is a global field of the window's
    /// table: typing into one sets the session's value, not the record's.
    pub(super) fn only_globals(&self, values: &om_data::FieldChanges) -> bool {
        let Some(session) = &self.w.session else {
            return false;
        };
        let Some(schema) = self.w.calcs.schema() else {
            return false;
        };
        let Some(table) = crate::calc::layout_occurrence(session).and_then(|o| schema.table_of(o))
        else {
            return false;
        };
        values
            .keys()
            .all(|name| table.fields.values().any(|f| f.global && f.name == *name))
    }

    /// The user committed (created, changed or deleted) `record` of
    /// `layout`'s table: the file's OnWindowTransaction, to run with the
    /// record (script-runtime.md 13.26). `operation` is New, Modified or
    /// Deleted. The caller starts it after the action's own follow-up (a
    /// navigation the save held, its delayed triggers), so it does not
    /// keep them from running.
    pub(super) fn window_transaction(
        &self,
        layout: u32,
        operation: &str,
        record: &om_data::Record,
    ) -> Option<Start> {
        use crate::scripting::host::transaction::{parameter, Operation};
        let session = self
            .w
            .session
            .as_ref()
            .filter(|s| s.layout == Some(layout))?;
        let schema = self.w.calcs.schema()?;
        let options = schema.file_options.as_ref()?;
        let script = options.window_transaction?;
        let table = crate::calc::layout_occurrence(session)
            .and_then(|o| schema.table_of(o))
            .map(|t| t.name.clone())?;
        let field = Some(options.window_transaction_field.trim())
            .filter(|f| !f.is_empty())
            .unwrap_or("OnWindowTransaction");
        let content = session
            .page
            .as_ref()
            .and_then(|p| p.data.fields.iter().position(|f| f.name == field))
            .and_then(|i| record.values.get(i).cloned().flatten())
            .unwrap_or_default();
        let operation = match operation {
            "New" => Operation::New,
            "Deleted" => Operation::Deleted,
            _ => Operation::Modified,
        };
        let file = om_data::file_refs::file_stem(&session.target.file);
        let parameter = parameter(file, &[(table, operation, record.id, content)]);
        Some(Start::WindowTransaction { script, parameter })
    }

    fn record_drafts(&self, layout: u32, record: i64) -> om_data::FieldChanges {
        self.w
            .document
            .drafts()
            .remove(&(layout, record))
            .unwrap_or_default()
            .into_iter()
            .map(|d| (d.name, (!d.value.is_empty()).then_some(d.value)))
            .collect()
    }

    fn pending_edit(&self) -> Option<HiddenEdit> {
        let &(layout, record, _) = self.w.uncommitted.as_ref()?;
        Some(HiddenEdit {
            file: self.w.file_id,
            window: self.w.id,
            key: (layout, record, self.w.script_edit_revision),
        })
    }

    fn can_discard_hidden(&self) -> bool {
        self.w.session.is_some()
            && self.w.connection_lost.is_none()
            && self.w.unsettled.is_none()
            && self.w.unrecreated.is_none()
            && !self.recovery_holds()
            && !self.w.document.pending
            && !self.w.document.preparing_edit()
            && !self.worker_stopped
            && !self.script.running
            && self.script_edits().is_none()
    }

    pub(super) fn discard_hidden_edit(&mut self, ctx: &egui::Context, target: HiddenEdit) {
        if !self
            .script
            .discard_offer
            .take()
            .is_some_and(|(edit, text)| edit == target && self.error.as_ref() == Some(&text))
        {
            return;
        }
        self.error = None;
        self.with_window(target.window, |app| {
            if app.pending_edit() != Some(target) || !app.can_discard_hidden() {
                app.error = Some("The window changed. Check your edits and try again.".into());
                return;
            }
            let Some((layout, record, open)) = &app.w.uncommitted else {
                return;
            };
            let start = Start::DiscardHidden {
                key: target.key,
                open: Box::new(open.clone()),
                drafts: app.record_drafts(*layout, *record),
            };
            app.script.discarding = Some(target);
            app.save_on_worker(ctx, start);
        });
    }

    fn hidden_edit_discarded(&mut self, ctx: &egui::Context, key: (u32, i64, u64)) {
        let Some(target) = self.script.discarding else {
            return;
        };
        if key != target.key
            || self.pending_edit() != Some(target)
            || self.w.connection_lost.is_some()
        {
            return;
        }
        let (layout, record, revision) = key;
        let Some((_, _, open)) = self.w.uncommitted.take() else {
            return;
        };
        self.w.script_edit_revision = revision.wrapping_add(1);
        self.w.document.clear_record(layout, record);
        self.w
            .document
            .retain_related(|f| (f.layout, f.parent) != (u64::from(layout), record));
        self.recovered_record_saved(ctx, layout, record);
        self.w.calcs.forget_results();
        // Only removing a new record can change the visible found set.
        if open.new && !open.saved {
            let page = self.w.session.as_mut().and_then(|s| s.refresh());
            self.request_page(ctx, page);
        }
    }

    fn finish_hidden_discard(&mut self) {
        if let Some(target) = self.script.discarding.take() {
            self.with_window(target.window, |app| {
                app.w.document.pending = false;
                app.w.in_flight = None;
            });
        }
    }

    pub(super) fn unsaved_record_message(
        &self,
        doc: &super::windows::Doc,
        layout: u64,
        record: i64,
    ) -> String {
        let mut text = self.unsaved_record_location(doc, layout, record);
        text.push_str(" Save or revert the changes on that record before continuing.");
        text
    }

    fn unsaved_record_location(
        &self,
        doc: &super::windows::Doc,
        layout: u64,
        record: i64,
    ) -> String {
        let window = self.doc_title(doc);
        let layout = doc
            .session
            .as_ref()
            .and_then(|s| s.layouts.iter().find(|l| u64::from(l.id) == layout))
            .filter(|l| !l.name.is_empty())
            .map_or_else(
                || format!("layout ID {layout}"),
                |l| format!("layout “{}”", l.name),
            );
        let show = if doc.hidden {
            " Choose Window > Show Window to display it."
        } else {
            ""
        };
        format!("Window “{window}” has unsaved changes on {layout} (record ID {record}).{show}")
    }

    fn check_peer_close(&self, file: u64, mut edits: CloseFileEdits) -> Result<(), String> {
        if let Some(message) = self.unsaved_layout_message(Some(file)) {
            return Err(message.into());
        }
        for doc in self.docs().filter(|d| d.file_id == file) {
            let pending = doc.uncommitted.as_ref().map(|&(l, r, _)| (l, r));
            if let Some((layout, record)) = doc.document.unsaved_input_record(pending) {
                return Err(self.unsaved_record_message(doc, layout.into(), record));
            }
            let mut fields = doc.document.edited_related_fields();
            let Some((layout, record, open)) = &doc.uncommitted else {
                if let Some((field, _)) = fields.next() {
                    return Err(self.unsaved_record_message(doc, field.layout, field.parent));
                }
                continue;
            };
            let reason = || self.unsaved_record_message(doc, (*layout).into(), *record);
            if Self::script_edits_in(doc).is_none() {
                return Err(reason());
            }
            let mut worker = edits
                .remove(&(doc.id, *layout, *record))
                .ok_or_else(reason)?;
            // Redraw copies newer typing into the desktop draft. Use its
            // key to find the worker's value, never as proof of the value.
            let mut rows = HashMap::new();
            for draft in open.related.iter().filter(|d| !d.deleted) {
                let row = match (draft.record, draft.begun) {
                    (Some(id), _) => RelatedRow::Record(id),
                    (None, Some(id)) => RelatedRow::New {
                        occurrence: draft.occurrence,
                        id,
                    },
                    (None, None) => continue,
                };
                rows.insert((draft.table, row), draft.key);
            }
            for (field, text) in fields {
                let key = rows.get(&(field.table, field.row)).ok_or_else(reason)?;
                if (field.layout, field.parent) != (u64::from(*layout), *record)
                    || worker.remove(&(*key, field.field)).as_deref() != Some(text)
                {
                    return Err(reason());
                }
            }
            // A user can also have cleared an entry the worker still holds.
            if !worker.is_empty() {
                return Err(reason());
            }
        }
        // The last typed cell may have been cleared, leaving no pending
        // record on the desktop. Don't let the worker put it back.
        if edits.values().any(|cells| !cells.is_empty()) {
            return Err(
                "The file still has earlier portal input. Check its records before closing.".into(),
            );
        }
        Ok(())
    }

    /// A page can replace the current record while a close waits. The
    /// original edit is then absent from the next trigger's window state
    /// and from the save. Stop before either can discard it.
    fn stop_close_for_other_record(&mut self, action: &Action) -> bool {
        let deferred_close = self
            .w
            .deferred_action
            .as_ref()
            .is_some_and(Action::is_close_window);
        let closing = |a: &Action| {
            a.is_close_window()
                || (deferred_close
                    && matches!(a, Action::CommitRecord | Action::ContinueCloseCommit(_)))
        };
        if !closing(action) || self.w.connection_lost.is_some() {
            return false;
        }
        let Some((layout, record, open)) = &self.w.uncommitted else {
            return false;
        };
        if self.script_edits().is_some() {
            return false;
        }
        let offer = self.pending_edit().filter(|_| self.can_discard_hidden());
        let text = if offer.is_some() {
            let location = self.unsaved_record_location(&self.w, (*layout).into(), *record);
            let choice = if open.new && !open.saved {
                "Discard Changes will permanently remove this unsaved new record."
            } else {
                "Return to that record to save your changes, or discard them permanently."
            };
            format!("{location}\n\n{choice} The window will stay open.")
        } else {
            self.unsaved_record_message(&self.w, (*layout).into(), *record)
        };
        self.script.discard_offer = offer.map(|target| (target, text.clone()));
        self.error = Some(text);
        // A standalone Close Window has no close id to invalidate. A trigger
        // can still hold it or have returned it for the end of the job.
        // Neither it nor a layout reply may revive the refused close.
        let keep = |origin: u32, held: &Held| {
            origin != self.w.id || !matches!(held, Held::Action(Action::CloseWindow, _))
        };
        self.script
            .held
            .retain(|_, (origin, held)| keep(*origin, held));
        self.script
            .resumes
            .retain(|(origin, held, ..)| keep(*origin, held));
        if self
            .w
            .after_layout
            .as_ref()
            .is_some_and(|(_, _, a)| closing(a))
        {
            self.w.after_layout = None;
        }
        if deferred_close {
            let id = self.w.deferred_action.take().and_then(|a| a.close_id());
            self.cancel_close(id);
        }
        self.cancel_close(self.scoped_close_action(action.clone()).close_id());
        true
    }

    /// Before the user's `action` happens: a pre-event trigger holds it.
    /// Returns whether it is held.
    pub(super) fn hold_for_trigger(&mut self, ctx: &egui::Context, action: &Action) -> bool {
        let bypass = std::mem::take(&mut self.script.bypass);
        if self.stop_close_for_other_record(action) {
            return true;
        }
        if self.worker_stopped {
            // A new Quit can close a clean window without its triggers.
            // Never wait for a save that cannot run or clear its drafts.
            if *action == Action::CommitRecord
                || (*action == Action::RevertRecord && self.script_edits().is_some())
            {
                self.w.deferred_action = None;
                self.closing = None;
                self.fail(&crate::worker::stopped_error());
                return true;
            }
            return false;
        }
        let pending = self.w.after_layout.as_ref().map(|(_, _, action)| action);
        // The same close can return while its commit waits for the layout,
        // even when a trigger took over and bypassed the close triggers.
        if action.is_close_window()
            && pending
                .and_then(Action::close_id)
                .is_some_and(|id| self.close_is_current(id))
        {
            return true;
        }
        if bypass || self.script.busy() {
            return false;
        }
        // The script's record id is enough to save, but only the layout
        // can tell us whether a trigger gets to refuse the save.
        if let Some((layout, record)) = self.edit_waiting_for_layout() {
            if !self.stages_of(action).is_empty() {
                // Closing saves the record. Never let it override a request
                // to discard that edit, whichever command arrived first.
                let held = self.scoped_close_action(action.clone());
                if pending == Some(&held) {
                    return true;
                }
                if pending == Some(&Action::RevertRecord) {
                    self.cancel_close(held.close_id());
                } else if pending.is_none()
                    || action.is_close_window()
                    || *action == Action::RevertRecord
                {
                    self.resume_after_layout(ctx, None);
                    self.w.after_layout = Some((layout, record, held));
                }
                return true;
            }
        }
        self.action_stages(ctx, action, 0)
    }

    fn edit_waiting_for_layout(&self) -> Option<(u32, i64)> {
        let session = self.w.session.as_ref()?;
        let layout = session.layout?;
        // No render reply comes for a hidden layout or a lost connection.
        if self.w.connection_lost.is_some()
            || !matches!(session.render, RenderState::Loading)
            || !session.shows_layout(layout)
        {
            return None;
        }
        Some((layout, self.script_edits()?.0))
    }

    /// Resume at the first trigger. A different record or a failed layout
    /// read cancels the command just as a trigger veto would.
    pub(super) fn resume_after_layout(&mut self, ctx: &egui::Context, loaded: Option<u32>) {
        let Some((layout, record, action)) = self.w.after_layout.take() else {
            return;
        };
        // Quit or File > Close may still be saving another window. Even
        // if that job prevents Revert, it must not go on to save this edit.
        if action == Action::RevertRecord {
            let stopped = self
                .closing
                .take_if(|close| close.quit || close.windows.contains(&self.w.id));
            if self.script.busy() {
                self.script.closes_blocked_by_revert.insert(self.w.file_id);
                // Quit may have reached another file's OnWindowClose.
                // A later Close File from that trigger would start a new
                // close and run the same trigger again.
                if let Some(close) = stopped {
                    self.script.closes_blocked_by_revert.insert(close.file);
                }
            }
        }
        if loaded == Some(layout) && self.stop_close_for_other_record(&action) {
            return;
        }
        let proceed = loaded == Some(layout)
            && !self.script.busy()
            && self.script_edits().is_some_and(|(id, _)| id == record);
        self.resume_held(ctx, self.w.id, Held::Action(action, 0), proceed, None);
    }

    /// The pre-event triggers of the user's `action`, in FileMaker's order:
    /// OnRecordCommit (or OnRecordRevert) when the record has unsaved
    /// changes, then OnLayoutExit; OnModeExit.
    fn stages_of(&self, action: &Action) -> Vec<TriggerEvent> {
        let modified = self.record_modified();
        let layout = self.w.session.as_ref().and_then(|s| s.layout);
        let commit = modified;
        let mut stages = Vec::new();
        match action {
            Action::SelectLayout(id) if Some(*id) != layout => {
                if commit {
                    stages.push(TriggerEvent::RecordCommit);
                }
                stages.push(TriggerEvent::LayoutExit);
            }
            Action::SetMode(mode) if *mode != self.w.mode => {
                if commit && self.w.mode == Mode::Browse {
                    stages.push(TriggerEvent::RecordCommit);
                }
                stages.push(TriggerEvent::ModeExit);
            }
            Action::CommitRecord
            | Action::ContinueCloseCommit(_)
            | Action::GoToRecord(_)
            | Action::GoToRecordInField(..)
            | Action::ExportRecords
            | Action::SaveRecordsAs(_)
            | Action::ImportRecords
                if commit =>
            {
                stages.push(TriggerEvent::RecordCommit)
            }
            Action::RevertRecord if modified => stages.push(TriggerEvent::RecordRevert),
            // The window closes; the file's last window closes the file
            // (its record is committed after these, with its own
            // OnRecordCommit).
            action if action.is_close_window() && self.w.session.is_some() => {
                stages.push(TriggerEvent::WindowClose);
                if !self.windows.iter().any(|d| d.file_id == self.w.file_id) {
                    stages.push(TriggerEvent::LastWindowClose);
                }
            }
            _ => {}
        }
        stages
    }

    /// Fire `action`'s pre-event triggers from stage `from`; `true` while
    /// one holds it.
    fn action_stages(&mut self, ctx: &egui::Context, action: &Action, from: usize) -> bool {
        let stages = self.stages_of(action);
        for (i, event) in stages.iter().enumerate().skip(from) {
            let held = Some(Held::Action(
                self.scoped_close_action(action.clone()),
                i + 1,
            ));
            if self.fire(ctx, *event, None, held, TriggerInfo::default()) {
                return true;
            }
        }
        false
    }

    /// Whether `action`'s pre-event triggers include OnRecordCommit: then
    /// the save it leads to was approved with it (`stages_of`).
    pub(super) fn commits_first(action: &Action) -> bool {
        matches!(
            action,
            Action::SelectLayout(_)
                | Action::GoToRecord(_)
                | Action::GoToRecordInField(..)
                | Action::SetMode(_)
                | Action::ExportRecords
                | Action::SaveRecordsAs(_)
                | Action::ImportRecords
        )
    }

    /// After the user's `action` happened: its delayed triggers. A script
    /// running now (the trigger that let the action go on, the save's
    /// OnWindowTransaction) does not drop them: they wait for it.
    pub(super) fn after_action(&mut self, ctx: &egui::Context, action: &Action) {
        match action {
            Action::GoToRecord(_) | Action::GoToRecordInField(..) => {
                self.fire(
                    ctx,
                    TriggerEvent::RecordLoad,
                    None,
                    None,
                    TriggerInfo::default(),
                );
            }
            Action::SetMode(_) => {
                self.fire(
                    ctx,
                    TriggerEvent::ModeEnter,
                    None,
                    None,
                    TriggerInfo::default(),
                );
            }
            Action::SetView(_) => {
                self.fire(
                    ctx,
                    TriggerEvent::ViewChange,
                    None,
                    None,
                    TriggerInfo::default(),
                );
            }
            Action::SelectLayout(id) => self.w.pending_enter = Some(*id),
            _ => {}
        }
    }

    /// The layout the user went to has loaded: OnLayoutEnter, then
    /// OnRecordLoad.
    pub(super) fn layout_entered(&mut self, ctx: &egui::Context, layout: u32) {
        if self.w.pending_enter != Some(layout) {
            return;
        }
        self.w.pending_enter = None;
        // Each script waits for the one before (a running script too): the
        // file's window opened, then its layout and record loaded.
        let info = TriggerInfo::default;
        if std::mem::take(&mut self.script.window_opened) {
            self.fire(ctx, TriggerEvent::FirstWindowOpen, None, None, info());
            self.fire(ctx, TriggerEvent::WindowOpen, None, None, info());
        }
        self.fire(ctx, TriggerEvent::LayoutEnter, None, None, info());
        self.fire(ctx, TriggerEvent::RecordLoad, None, None, info());
    }

    /// A typed field can show its measured auto-entry before the record
    /// saves. Whether that changed the field's value, or made a field
    /// typed back to its stored value an edit ([`FieldExit::held`]).
    pub(super) fn apply_auto_entry_on_field_exit(
        &mut self,
        ctx: &egui::Context,
        name: &str,
    ) -> bool {
        if cfg!(any(target_os = "ios", target_os = "android"))
            || self.w.mode != Mode::Browse
            || self.w.document.left_related.is_some()
        {
            return false;
        }
        // Typing while a script paused in its Open Transaction with "Skip
        // auto-enter options" stays as typed: the transaction's save
        // skips the rule too.
        if self
            .script
            .paused
            .is_some_and(|p| p.skips_auto_entry == Some(self.w.file_id))
        {
            return false;
        }
        let Some(session) = self.w.session.as_ref() else {
            return false;
        };
        if !matches!(
            session.destination,
            Some(crate::file_history::SavedFile::Local { .. })
        ) {
            return false;
        }
        let (Some(layout), Some((_, record)), Some(schema)) = (
            session.layout,
            session.current_record(),
            self.w.calcs.schema(),
        ) else {
            return false;
        };
        let Some(table) = crate::calc::layout_occurrence(session).and_then(|o| schema.table_of(o))
        else {
            return false;
        };
        if schema.table_context(table.id).is_some() {
            return false;
        }
        let Some(field) = table.fields.values().find(|field| field.name == name) else {
            return false;
        };
        // The other Dates a limit on this one reads, as the window shows them.
        let dates: BTreeMap<u64, String> =
            om_data::rules::typed_date_limit_inputs(field, &schema.locale)
                .filter_map(|id| {
                    let other = table.fields.get(&id)?;
                    Some((id, self.w.document.value(session, &other.name)?))
                })
                .collect();
        let changed = self
            .w
            .document
            .apply_typed_auto_entry(layout, record.id, name, |proposed| {
                if proposed.is_empty() && field.value_type == om_data::calc::ValueType::Text {
                    let shown = om_data::rules::typed_text_self_default(field)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned);
                    return FieldExit { shown, held: false };
                }
                if schema.locale_unreadable || field.value_type != om_data::calc::ValueType::Date {
                    return FieldExit::default();
                }
                let today = om_data::host::session::today(om_provider::local_utc_offset());
                let locale = &schema.locale;
                let shown = |input: &om_data::host::FieldDef| dates.get(&input.id).cloned();
                let limit =
                    om_data::rules::typed_date_limit(table, field, proposed, locale, today, shown);
                let held = limit == Some(om_data::rules::TypedDate::Held);
                let shown = om_data::rules::typed_date_self_clamp(field, proposed, locale, today)
                    .or(match limit {
                        Some(om_data::rules::TypedDate::Shown(text)) => Some(text),
                        _ => None,
                    });
                FieldExit { shown, held }
            });
        if changed {
            ctx.request_repaint();
        }
        changed
    }

    /// The field with the focus changed from `from` to `to` in the last
    /// frame: OnObjectExit (cancelling gives the focus back), then
    /// OnObjectEnter. A modified field is validated and saved first
    /// (OnObjectValidate, OnObjectSave).
    pub(super) fn focus_changed(
        &mut self,
        ctx: &egui::Context,
        from: Option<Focused>,
        to: Option<Focused>,
        modified: bool,
        button: Option<Action>,
    ) -> bool {
        if self.script.busy() {
            return false;
        }
        // A field entered outside the portal ends its selection. Any
        // editor supersedes a click on a protected field. Neither row
        // should return after the new editor loses focus.
        if to.is_some()
            && self.entered_found_row().is_none()
            && self.w.document.portal_focus.is_none()
            && (self
                .w
                .document
                .active_related
                .is_none_or(|f| f.portal.is_none())
                || self
                    .w
                    .portal
                    .is_some_and(|(_, _, row)| row.protected_click()))
        {
            self.w.portal = None;
        }
        let mut button_held = false;
        let target = to.as_ref().and_then(|field| self.focused_object(field));
        if let Some(from) = from {
            let after = button.map(|action| ButtonAfterExit::capture(self, action));
            let left = self.w.document.left_related.map(|left| {
                let enter = self.w.document.active_related.filter(|next| {
                    left.portal.is_some()
                        && next.portal.is_some()
                        && !left.same_editor(next)
                        && target == Some(next.object)
                });
                let keys = enter.and_then(|_| self.portal_navigation(ctx, left.object));
                Box::new(RelatedExit { left, enter, keys })
            });
            // A focused editor clears the selection. A row selected on
            // leaving it can outlive the click frame while the edit waits.
            let focus = ExitFocus {
                related: left,
                selected: self
                    .selected_portal_row()
                    .map(|row| (row.portal, row.record)),
            };
            let has_button = after.is_some();
            if self.exit_stages(ctx, &from, modified, 0, after.as_ref(), &focus) {
                if focus.related.is_some_and(|exit| exit.enter.is_some()) {
                    return has_button;
                }
                button_held = has_button;
            } else if focus.selected.is_some() {
                self.update_portal_selection(true);
            }
        }
        if let Some(object) = target {
            self.enter_object(ctx, object);
        }
        button_held
    }

    /// Finish a background click or Tab after the last approved exit stage.
    /// A trigger can approve the exit and still ask to stay in the original field.
    fn enter_after_exit(&mut self, ctx: &egui::Context, name: String, focus: &ExitFocus) {
        // A trigger may return no row or the row of the editor it
        // borrowed. A move to another field or row supersedes the click.
        if focus.selected.is_some() {
            if self.w.document.focus.is_none()
                && self.w.document.portal_focus.is_none()
                && self.w.portal.is_none_or(|(_, _, row)| {
                    focus.related.as_ref().is_some_and(|exit| {
                        Some(row.object) == exit.left.portal && row.field == Some(exit.left.object)
                    })
                })
                && focus.still_selected(self)
            {
                self.update_portal_selection(true);
            }
            return;
        }
        let Some(exit) = focus.related.as_deref() else {
            return;
        };
        let Some(next) = exit.enter else { return };
        let doc = &mut self.w.document;
        if doc.focus.is_some()
            || !doc
                .active_related
                .is_some_and(|active| next.same_editor(&active))
        {
            return;
        }
        if let Some(request) = doc.portal_focus {
            if request.targets(exit.left) {
                doc.refocus_related(name, exit.left, exit.enter);
                return;
            }
            if !request.targets(next) {
                return;
            }
        }
        self.enter_object(ctx, next.object);
    }

    fn enter_object(&mut self, ctx: &egui::Context, object: u64) {
        self.fire(
            ctx,
            TriggerEvent::ObjectEnter,
            Some(object),
            None,
            TriggerInfo::default(),
        );
    }

    /// The exit triggers of the field the focus left, from stage `from`;
    /// `focus` tracks the editor and the click that caused the exit.
    fn exit_stages(
        &mut self,
        ctx: &egui::Context,
        field: &Focused,
        modified: bool,
        from: usize,
        after: Option<&ButtonAfterExit>,
        focus: &ExitFocus,
    ) -> bool {
        let Some(object) = self.focused_object(field) else {
            return false;
        };
        // A related field's exit triggers see it active in its row, as
        // its enter and modify triggers do (#1005).
        let left = focus
            .related
            .as_deref()
            .filter(|exit| exit.left.object == object);
        let related = left.map(|exit| exit.left);
        // Later stages run for this object, whichever shows the field first.
        let stages: &[TriggerEvent] = if modified {
            &[
                TriggerEvent::ObjectValidate,
                TriggerEvent::ObjectSave,
                TriggerEvent::ObjectExit,
            ]
        } else {
            &[TriggerEvent::ObjectExit]
        };
        // The related field's edit is saved once its OnObjectSave stage
        // passes (#1040): no trigger held it, or its trigger let the exit
        // go on (the exit resumes after it). One that refused it saved
        // nothing.
        let resumed_after = from.checked_sub(1).and_then(|i| stages.get(i));
        if let (Some(TriggerEvent::ObjectSave), Some(related)) = (resumed_after, related) {
            self.mark_related_saved(&related);
        }
        // The exit of an ordinary commit (a click on the layout's
        // background): its OnObjectSave script reads the records begun in
        // portals' creation rows with what their rules enter (#1047), as
        // FileMaker Pro 26.0.3's did. A Tab or a click into another field
        // does not prepare a creation row [I: unmeasured].
        let commits = after.is_some_and(ButtonAfterExit::commits);
        for (i, event) in stages.iter().enumerate().skip(from) {
            let held = Some(Held::Exit(
                (field.0.clone(), Some(object)),
                modified,
                i + 1,
                after.cloned().map(Box::new),
                self.key_owner(),
                ExitFocus {
                    related: left.cloned().map(Box::new),
                    selected: focus.selected,
                },
            ));
            let prepare = commits && *event == TriggerEvent::ObjectSave;
            let fired = self.as_active(related, &field.0, |app| {
                app.fire_with(
                    ctx,
                    *event,
                    Some(object),
                    held,
                    TriggerInfo::default(),
                    prepare,
                )
            });
            if fired {
                if left.is_some_and(|exit| exit.enter.is_some()) {
                    self.w.document.hold_related_focus();
                }
                return true;
            }
            if let (TriggerEvent::ObjectSave, Some(related)) = (event, related) {
                self.mark_related_saved(&related);
            }
            // No save script will publish a window update. Tab still
            // refreshes the amount before commit (script-runtime 13.24).
            // Returning to the stored or assigned value can undo an
            // earlier field save without counting as another change.
            let refresh = *event == TriggerEvent::ObjectSave
                || (!modified && *event == TriggerEvent::ObjectExit);
            if refresh && !commits {
                if let Some(preview) = related.and_then(|r| self.line_preview(r, modified)) {
                    self.request(ctx, Request::PreviewLine(Box::new(preview)));
                }
            }
        }
        false
    }

    pub(super) fn line_parent(&self) -> Option<crate::worker::LineParent> {
        let session = self.w.session.as_ref()?;
        let open = self.uncommitted()?;
        if self.w.mode != Mode::Browse || session.target.local.is_none() || open.new {
            return None;
        }
        Some(crate::worker::LineParent {
            layout: session.layout?,
            record: session.current_record()?.1.id,
            session: open.session,
            changed_names: self.w.document.changes(session).into_keys().collect(),
            changed_ids: open.cells.keys().copied().collect(),
        })
    }

    fn line_preview(
        &mut self,
        focus: crate::document::RelatedFocus,
        modified: bool,
    ) -> Option<crate::worker::LinePreview> {
        let field = focus.field.field;
        let draft = self.related_draft(&focus)?;
        if draft.occurrence != focus.occurrence
            || !draft.can_preview_line()
            || !(modified
                || draft.assigned_inputs.contains_key(&field)
                || draft.saved.contains_key(&field))
        {
            return None;
        }
        let draft = draft.clone();
        let parent = self.line_parent()?;
        if u64::from(parent.layout) != focus.field.layout || parent.record != focus.field.parent {
            return None;
        }
        Some(crate::worker::LinePreview { parent, draft })
    }

    /// The draft of the record related field `focus` shows, in what the
    /// window's record keeps uncommitted: a stored record's by its table
    /// and record, a begun one's by its row.
    fn related_draft(
        &mut self,
        focus: &crate::document::RelatedFocus,
    ) -> Option<&mut crate::scripting::RelatedDraft> {
        let (_, _, open) = self.w.uncommitted.as_mut()?;
        open.related.iter_mut().find(|draft| match focus.field.row {
            crate::document::RelatedRow::Record(record) => {
                draft.table == focus.field.table && draft.record == Some(record)
            }
            crate::document::RelatedRow::New { id, .. } => draft.begun == Some(id),
        })
    }

    /// Related field `focus`'s value is saved: its OnObjectSave stage
    /// passed (#1040).
    pub(super) fn mark_related_saved(&mut self, focus: &crate::document::RelatedFocus) {
        let cell = focus.field.field;
        if let Some(draft) = self.related_draft(focus) {
            if draft.typed.contains(&cell) {
                let value = draft.cells.get(&cell).cloned().flatten();
                draft.saved.insert(cell, value);
                draft.field_saved();
            }
        }
    }

    /// Whether related field `focus` still holds the value saved last: any
    /// change since, typed or chosen, is unsaved.
    pub(super) fn related_saved(&mut self, focus: &crate::document::RelatedFocus) -> bool {
        let cell = focus.field.field;
        self.related_draft(focus).is_some_and(|draft| {
            draft.saved.get(&cell) == Some(&draft.cells.get(&cell).cloned().flatten())
        })
    }

    /// `run` with the related field `related` (named `name`) the window's
    /// active field. A true result means an exit stage started a script.
    fn as_active(
        &mut self,
        related: Option<crate::document::RelatedFocus>,
        name: &str,
        run: impl FnOnce(&mut Self) -> bool,
    ) -> bool {
        let saved = related.map(|left| {
            let document = &mut self.w.document;
            (
                document.active.replace(name.to_owned()),
                document.active_object.replace(left.object),
                document.active_related.replace(left),
                document.portal_focus.take(),
                std::mem::take(&mut document.portal_field_exit_pending),
                std::mem::take(&mut document.local_field_exit_pending),
                document.scripted_focus.take(),
            )
        });
        let fired = run(self);
        let document = &mut self.w.document;
        if let Some(saved) = saved {
            (
                document.active,
                document.active_object,
                document.active_related,
                document.portal_focus,
                document.portal_field_exit_pending,
                document.local_field_exit_pending,
                document.scripted_focus,
            ) = saved;
        }
        if fired {
            // The user can enter a portal from another row or a local field.
            self.script.entered_during_exit = document
                .active_related
                .filter(|f| f.portal.is_some() && related.is_none_or(|left| !f.same_editor(&left)))
                .map(|to| PortalEntry {
                    window: self.w.id,
                    from: related.and_then(|left| left.portal.map(|portal| (portal, left.object))),
                    to,
                });
        }
        fired
    }

    /// The user changed the field (in `object`, when known): OnObjectModify.
    pub(super) fn field_modified(&mut self, ctx: &egui::Context, field: &str, object: Option<u64>) {
        if self.script.busy() {
            return;
        }
        if let Some(object) = object.or_else(|| self.field_object(field)) {
            self.fire(
                ctx,
                TriggerEvent::ObjectModify,
                Some(object),
                None,
                TriggerInfo::default(),
            );
        }
    }

    // ----- what the worker says ------------------------------------------------

    pub(super) fn on_script_event(&mut self, ctx: &egui::Context, event: ScriptEvent) {
        match event {
            ScriptEvent::FileOpened(_)
            | ScriptEvent::FileClosed(_)
            | ScriptEvent::CheckCloseWindow { .. }
            | ScriptEvent::WindowCloseDone
            | ScriptEvent::FileCloseRefused(_)
            | ScriptEvent::Globals { .. }
            | ScriptEvent::RequestPauseWindow { .. }
            | ScriptEvent::Unsettled { .. } => {}
            ScriptEvent::CheckCloseFile { id, file, edits } => {
                let result = self.check_peer_close(file, edits);
                if result.is_ok() {
                    self.script.closing_peer = Some(file);
                }
                self.answer(ctx, id, Answer::CloseFile(result));
            }
            ScriptEvent::Started => {
                self.script.running = true;
                self.script.end_pause();
            }
            ScriptEvent::HiddenEditDiscarded(key) => self.hidden_edit_discarded(ctx, key),
            ScriptEvent::Window(update) => self.apply_window(ctx, *update),
            ScriptEvent::SaveRefused {
                layout,
                record,
                error,
            } => {
                if self.script.saving == Some(self.w.id) {
                    self.w.worker_save_failure = Some((layout, record, error));
                }
            }
            ScriptEvent::ClosePopover {
                layout,
                popover,
                button,
            } => {
                if self
                    .w
                    .session
                    .as_ref()
                    .and_then(|s| s.layout)
                    .map(u64::from)
                    == Some(layout)
                    && self.w.document.close_popover(layout, popover, button)
                {
                    // The worker already ran the field's exit triggers.
                    // Its disappearance must not fire them again on the UI.
                    self.w.document.active = None;
                }
            }
            ScriptEvent::PaperSettings { file, paper } => {
                for doc in std::iter::once(&mut self.w).chain(&mut self.windows) {
                    if doc.file_id == file {
                        if let Some(session) = &mut doc.session {
                            session.set_paper(paper.clone());
                        }
                    }
                }
            }
            ScriptEvent::Prompt { id, prompt } => {
                let (inputs, text) = match &prompt {
                    Prompt::Dialog(dialog) => (
                        dialog
                            .inputs
                            .iter()
                            .map(|i| {
                                let locale = self
                                    .w
                                    .calcs
                                    .schema()
                                    .map_or_else(om_data::calc::Locale::en_us, |s| {
                                        s.locale.clone()
                                    });
                                let cx = om_data::calc::Ctx::new(
                                    &locale,
                                    om_data::host::session::today(0),
                                );
                                i.value.to_text(&cx).into_string()
                            })
                            .collect(),
                        String::new(),
                    ),
                    Prompt::Alert {
                        message, detail, ..
                    } => (
                        Vec::new(),
                        if detail.is_empty() {
                            message.clone()
                        } else {
                            format!("{message}\n{detail}")
                        },
                    ),
                    Prompt::PluginDialog { dialog, .. } => (Vec::new(), dialog.message.clone()),
                    Prompt::Confirm { .. }
                    | Prompt::Sort { .. }
                    | Prompt::SignIn { .. }
                    | Prompt::Index { .. }
                    | Prompt::Export(_)
                    | Prompt::ImportSource(_)
                    | Prompt::ContainerFile(_)
                    | Prompt::Pdf(_)
                    | Prompt::Print(_)
                    | Prompt::PageSetup(_)
                    | Prompt::Import(_)
                    | Prompt::ImportSummary { .. } => (Vec::new(), String::new()),
                };
                let sort = match &prompt {
                    Prompt::Sort {
                        layout,
                        occurrence,
                        fields,
                        current,
                    } => Some(Box::new(
                        crate::script_workspace::SortOrder::new(
                            current.clone(),
                            self.w.calcs.schema().cloned(),
                        )
                        .browse(
                            layout.clone(),
                            *occurrence,
                            fields.clone(),
                        ),
                    )),
                    _ => None,
                };
                let login = match &prompt {
                    Prompt::SignIn {
                        file,
                        account,
                        error,
                    } => {
                        let mut dialog =
                            crate::open_file::LoginDialog::related(file, account.clone());
                        dialog.error = error.clone();
                        Some(dialog)
                    }
                    _ => None,
                };
                // An Insert command's file comes from the platform's panel
                // where the app has a native window to show one beside.
                let panel = match (&prompt, self.panel_parent) {
                    (Prompt::ContainerFile(dialog), Some(parent)) if !dialog.export => {
                        let ctx = ctx.clone();
                        let message = format!("Into field {}", dialog.field);
                        let request = crate::file_panel::Request::open(&dialog.title, &message);
                        #[cfg(target_os = "windows")]
                        let request = crate::file_panel::Request {
                            pictures: dialog.pictures,
                            ..request
                        };
                        crate::file_panel::FilePanel::show(&request, parent, move || {
                            ctx.request_repaint()
                        })
                    }
                    _ => None,
                };
                self.script.prompt = Some(PromptView {
                    id,
                    prompt,
                    inputs,
                    pick: 0,
                    order_pick: 0,
                    text,
                    login,
                    sort,
                    panel,
                    opened: std::time::Instant::now(),
                });
            }
            ScriptEvent::Paused {
                seconds,
                allow_abort,
                skips_auto_entry,
                message,
            } => {
                self.script.end_pause();
                self.script.paused = Some(PausedScript {
                    owner: self.w.id,
                    seconds,
                    allow_abort,
                    skips_auto_entry,
                });
                if let Some(message) = message {
                    self.error = Some(message);
                }
                // A save the user made while paused ran on top of the
                // paused script, as did a trigger of the user's.
                self.saved_on_worker(ctx);
                self.resume_triggered(ctx);
                self.start_queued(ctx);
            }
            ScriptEvent::Finished {
                window,
                globals,
                message,
            } => {
                self.script.closing_windows.clear();
                self.script.closing_peer = None;
                self.script.running = false;
                self.script.owner_file = None;
                self.script.end_pause();
                self.script.prompt = None;
                if self.w.globals.revision() != globals.revision() {
                    self.w.calcs.forget_results();
                    if let Some(session) = &self.w.session {
                        session.report_data_changed();
                    }
                }
                self.w.globals = *globals;
                if self.script.discarding.is_some() {
                    // The visible snapshot did not participate in the revert.
                    self.finish_hidden_discard();
                } else {
                    self.apply_window(ctx, *window);
                }
                self.script.entered_during_exit = None;
                // The field being left can run an exit script first.
                // Its completion does not end the new portal editor's
                // hold while OnObjectEnter is still waiting to run.
                let entering = self.script.queued.iter().any(|(id, start)| {
                    *id == self.w.id
                        && matches!(
                            start,
                            Start::Trigger {
                                event: TriggerEvent::ObjectEnter,
                                ..
                            }
                        )
                });
                if !entering || !self.w.document.portal_trigger_holds_focus() {
                    self.w.document.release_related_focus();
                }
                // The menus' New Record: while the focus is the step's own
                // first field (no trigger moved it), the desktop's first
                // field instead, which passes over one its hide condition
                // hides.
                if std::mem::take(&mut self.w.new_record_focus)
                    && message.is_none()
                    && self.w.document.focus == self.first_tab_field()
                {
                    self.w.document.focus = None;
                    self.w.document.focus_first = true;
                }
                if let Some(message) = message {
                    self.error = Some(message);
                }
                self.saved_on_worker(ctx);
                self.resume_triggered(ctx);
                self.close_or_quit_after_script(ctx);
                self.start_queued(ctx);
            }
            ScriptEvent::Action {
                token,
                proceed,
                record,
            } => {
                if let Some((origin, held)) = self.script.held.remove(&token) {
                    self.script.resumes.push((origin, held, proceed, record));
                }
            }
            // A lost connection stopped the timer for good.
            ScriptEvent::Timer(_) if self.w.connection_lost.is_some() => {}
            ScriptEvent::Timer(interval) => {
                self.w.timer = interval
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .map(Duration::from_secs_f64)
                    .map(|d| (d, Instant::now() + d));
            }
            // One idle script for the app, as the plug-in keeps one [I]:
            // this window's replaces any other's, and stopping it from any
            // window stops it ("Stops any idle timer").
            ScriptEvent::Idle(_) if self.w.connection_lost.is_some() => {}
            ScriptEvent::Idle(delay) => {
                let now = Instant::now();
                self.script.idle =
                    delay.map(|d| (self.w.id, crate::plugin_ui::IdleClock::new(d, now)));
            }
            ScriptEvent::Callback { id, error, result } => {
                self.start_script(ctx, Start::Callback { id, error, result });
            }
            ScriptEvent::OpenMenu(step) => {
                let action = if step == 88 {
                    Action::ScriptWorkspace
                } else {
                    Action::ManageDatabase
                };
                self.apply(ctx, action);
            }
            ScriptEvent::WebViewer { id, command } => self.web_viewer_command(ctx, id, command),
            ScriptEvent::OpenUrl(url) => ctx.open_url(egui::OpenUrl::new_tab(url)),
            ScriptEvent::Copy(text) => ctx.copy_text(text),
            ScriptEvent::Viewport(command) => {
                if super::windows::sizes(&command) {
                    self.w.fit = None;
                }
                ctx.send_viewport_cmd(command);
            }
            ScriptEvent::Fit(fit) => self.w.fit = Some(fit),
            // app/windows.rs closes the window.
            ScriptEvent::CloseWindow(_) => {}
            ScriptEvent::Beep => eprint!("\x07"),
            // The worker committed its window and halts: the rest closes
            // once its job has ended (Finished). A close trigger's own
            // Exit Application takes over its close, closing its file
            // first.
            ScriptEvent::Quit => {
                // A command waiting for the close goes, as with Quit.
                self.launch_after_close = None;
                self.take_over_close(None, true);
                self.script.quit = true;
            }
            ScriptEvent::SchemaChanged => self.request(ctx, Request::CalcSchema),
            // The script stays busy until it ends (Finished), when the
            // worker has sent every window's last state.
            ScriptEvent::CloseFile => {
                // A close trigger's own Close File takes over its close;
                // any other script's closes the file. Either goes on when
                // the script has ended.
                if !self.take_over_close(Some(self.w.file_id), false) {
                    self.script.close_file = Some(self.w.file_id);
                }
            }
            ScriptEvent::Failed(message) => {
                self.w.document.release_related_focus();
                self.script.entered_during_exit = None;
                self.script.closing_windows.clear();
                self.script.closing_peer = None;
                self.script.running = false;
                self.script.owner_file = None;
                self.script.end_pause();
                self.script.prompt = None;
                self.error = Some(message);
                self.finish_hidden_discard();
                // As at Finished: a save the worker was making for the user
                // ended (failed, the window keeping its edits), and the jobs
                // waiting behind the script run now.
                self.saved_on_worker(ctx);
                self.resume_triggered(ctx);
                self.close_or_quit_after_script(ctx);
                self.start_queued(ctx);
            }
        }
    }

    /// A close trigger ran Close File (of its own file, `file`) or Exit
    /// Application (`file` is `None`): it takes over the close it holds.
    /// The halt's veto then finds nothing to stop, and once the script has
    /// ended ([`Self::close_after_script`]) the trigger's file's windows
    /// close without their close triggers, each committing
    /// (`Closing::quiet`); with `quit`, or in a Quit, the other files close
    /// after as Quit closes them. The trigger's own window may have closed
    /// meanwhile. `false` when no such trigger is running.
    pub(super) fn take_over_close(&mut self, file: Option<u64>, quit: bool) -> bool {
        let held = self.script.held.iter().find_map(|(token, (origin, held))| {
            let closes = matches!(held, Held::Action(action, _) if action.is_close_window()
                && action.close_id().is_none_or(|id| self.close_is_current(id)));
            // The trigger's window, or the file it had if it closed.
            let origin_file = self
                .docs()
                .find(|doc| doc.id == *origin)
                .map(|doc| doc.file_id)
                .or_else(|| self.window_files.get(origin).copied())?;
            (closes && file.is_none_or(|file| file == origin_file)).then_some((*token, origin_file))
        });
        let Some((token, file)) = held else {
            return false;
        };
        self.script.held.remove(&token);
        let quit = quit || self.closing.as_ref().is_some_and(|closing| closing.quit);
        self.closing = Some(super::Closing {
            quiet: true,
            ..self.closing_of(file, quit)
        });
        self.script.taken_over = true;
        true
    }

    /// Whether a close under way still waits on something that will carry
    /// it on or stop it: a script, a trigger's held action, or a save.
    pub(super) fn close_waits(&self) -> bool {
        self.script.running
            || self.script.taken_over
            || self.script.close_file.is_some()
            || self.script.saving.is_some()
            || !self.script.held.is_empty()
            || !self.script.resumes.is_empty()
            || self.docs().any(|doc| {
                doc.document.pending
                    || doc.after_layout.as_ref().is_some_and(|(_, _, action)| {
                        action.is_close_window() || action.close_id().is_some()
                    })
            })
    }

    /// A close a script's Close File asked for, or a close its trigger
    /// took over ([`Self::take_over_close`]), goes on now that the script
    /// has ended: the worker has sent the windows' last states first, a
    /// frozen window's edits included, so each window commits what the
    /// script left. With `quit` (Exit Application, or Quit chosen
    /// meanwhile), the close is a Quit's. Whether it went on.
    fn close_after_script(&mut self, ctx: &egui::Context, quit: bool) -> bool {
        if let Some(file) = self.script.close_file.take() {
            let window = self
                .docs()
                .find(|doc| doc.file_id == file && doc.session.is_some())
                .map(|doc| doc.id);
            if let Some(window) = window {
                self.with_window(window, |app| {
                    if quit {
                        // Close File keeps a Quit under way.
                        app.closing = Some(app.closing_front(true));
                    }
                    app.apply(ctx, Action::CloseFile);
                });
                return true;
            }
        }
        if !std::mem::take(&mut self.script.taken_over) {
            return false;
        }
        if let Some(closing) = self.closing.as_mut().filter(|_| quit) {
            closing.quit = true;
        }
        let Some(next) = self.next_to_close() else {
            return false;
        };
        self.with_window(next, |app| app.close_window(ctx));
        true
    }

    /// A script ended: a close its Close File asked for, or its trigger
    /// took over, goes on, and Exit Application (or Quit chosen while the
    /// close waited) quits after it, or at once with none.
    pub(super) fn close_or_quit_after_script(&mut self, ctx: &egui::Context) {
        // Check the final scope: Exit Application can turn a close of
        // another file into a Quit after the layout reply.
        let blocked = std::mem::take(&mut self.script.closes_blocked_by_revert);
        if !blocked.is_empty() {
            self.script.quit = false;
            self.script.close_file = self.script.close_file.filter(|id| !blocked.contains(id));
            self.closing = self
                .closing
                .take()
                .filter(|close| !close.quit && !blocked.contains(&close.file));
        }
        let quit = std::mem::take(&mut self.script.quit);
        if !self.close_after_script(ctx, quit) && quit {
            self.apply(ctx, Action::Quit);
        }
    }

    /// Quit chosen while a script's Close File waits for its script to end
    /// quits after that close. Whether one was waiting.
    pub(super) fn quit_after_script_close(&mut self) -> bool {
        if self.script.close_file.is_none() {
            return false;
        }
        self.script.quit = true;
        true
    }

    /// The job that ran the user's triggers ended: their held actions go on
    /// (or stop) now.
    fn resume_triggered(&mut self, ctx: &egui::Context) {
        for (origin, held, proceed, record) in std::mem::take(&mut self.script.resumes) {
            self.resume_held(ctx, origin, held, proceed, record);
        }
    }

    /// A trigger let the user's held action go on (`proceed`) or not: it
    /// goes on in window `origin`, where the user acted, whichever window
    /// is in front now. When that window has closed since, the action goes
    /// with it; no other window takes it. `record`: the current record of
    /// the trigger's window as its script left it, `Some(None)` none, when
    /// the worker knows it (`ScriptEvent::Action`). A click held by a field's exit goes only on
    /// the record it was made on: a script that went to another record (a
    /// Show All Records) can leave the window's page showing the old one
    /// until it is read again, so the page alone does not tell (#1073).
    pub(super) fn resume_held(
        &mut self,
        ctx: &egui::Context,
        origin: u32,
        held: Held,
        proceed: bool,
        record: Option<Option<i64>>,
    ) {
        if let Held::Exit(_, _, _, Some(after), ..) = &held {
            let moved = record.is_some_and(|record| after.record != record);
            if moved || !after.is_current(self) {
                self.with_window(origin, |app| app.w.document.cancel_pending_focus());
                return;
            }
        }
        let close_id = match &held {
            Held::Action(action, _) => action.close_id(),
            _ => None,
        };
        if close_id.is_some_and(|id| !self.close_is_current(id)) {
            if let Held::Action(Action::ContinueCloseCommit(id), _) = held {
                self.with_window(origin, |app| {
                    if app.commit_is_for_close(id) {
                        app.w.deferred_action = None;
                    }
                });
            }
            return;
        }
        let closes =
            proceed && matches!(&held, Held::Action(action, _) if action.is_close_window());
        let resumed = self.with_window(origin, |app| match (held, proceed) {
            (Held::Action(Action::ContinueCloseCommit(id), _), _)
                if !app.commit_is_for_close(id) => {}
            (Held::Action(ref action, _), true) if app.stop_close_for_other_record(action) => {}
            (Held::Action(action, stage), true) => {
                if !app.action_stages(ctx, &action, stage) {
                    app.script.bypass = true;
                    app.apply(ctx, action);
                    app.script.bypass = false;
                }
            }
            // Stopped: so is closing the file, the click that began
            // the action, and what a save it vetoed was for (a later
            // save must not run it).
            (Held::Action(..), false) => {
                app.w.document.cancel_pending_focus();
                let deferred = app.w.deferred_action.take();
                // A close a trigger's Close File or Exit Application
                // took over is that script's now, not this action's.
                if !app.script.taken_over {
                    app.cancel_close(close_id);
                    app.cancel_close(deferred.as_ref().and_then(Action::close_id));
                }
            }
            (Held::Exit(_, _, _, _, owner, _), _) if owner != app.key_owner() => {
                app.w.document.cancel_pending_focus();
            }
            (Held::Exit(field, modified, stage, after, _, focus), true) => {
                if !app.exit_stages(ctx, &field, modified, stage, after.as_deref(), &focus) {
                    app.enter_after_exit(ctx, field.0, &focus);
                    if let Some(after) = after.filter(|after| after.is_current(app)) {
                        app.apply(ctx, after.action);
                    }
                }
            }
            (Held::Exit((field, object), .., focus), false) => {
                app.w.document.cancel_pending_focus();
                if focus.still_selected(app) {
                    app.w.document.selected_row = None;
                }
                // A portal row's field: the editor of the row it left
                // (#1050).
                let left = focus.related;
                let related = left
                    .filter(|exit| exit.left.portal.is_some() && Some(exit.left.object) == object);
                if let Some(exit) = related {
                    if let Some(keys) = exit.keys {
                        app.undo_portal_navigation(keys);
                    }
                    app.w.document.refocus_related(field, exit.left, exit.enter);
                } else if let Some(object) = object {
                    if let Some((layout, record)) =
                        app.w.session.as_ref().and_then(|session| {
                            Some((session.layout?, session.current_record()?.1.id))
                        })
                    {
                        app.w
                            .document
                            .restore_object_focus(u64::from(layout), record, object);
                    }
                } else {
                    app.w.document.focus = Some(field);
                }
            }
            (Held::Key(key), proceed) => app.resume_keystroke(ctx, *key, proceed),
        });
        if resumed.is_none() && close_id.is_some() {
            // Its window closed meanwhile. A close of it its triggers let
            // go on (their script's Close Window closed it) goes on with
            // the file's next window; otherwise closing the file stops.
            let began_with = self
                .closing
                .as_ref()
                .is_some_and(|closing| closing.windows.contains(&origin));
            if closes && began_with {
                self.close_next(ctx, origin);
            } else if !self.script.taken_over {
                // A close a trigger took over is that script's now.
                self.cancel_close(close_id);
            }
        }
    }

    /// The reply channel closed. Unlike a lost host connection, no job
    /// will ever finish, even in another file. Do not replay an approved
    /// action or assume a save succeeded without its final window state.
    pub(super) fn stop_worker_scripts(&mut self) {
        self.script = ScriptUi {
            started: std::mem::take(&mut self.script.started),
            ..Default::default()
        };
        self.closing = None;
        self.launch_after_close = None;
        for doc in std::iter::once(&mut self.w).chain(&mut self.windows) {
            doc.timer = None;
            doc.pending_enter = None;
            doc.keys = Keys::default();
            doc.document.release_related_focus();
            doc.deferred_action = None;
            if doc.in_flight == Some(super::recovery::Write::Scripted) {
                doc.in_flight = None;
                doc.document.pending = false;
            }
        }
    }

    /// The connection to the host is gone: no script runs from now on (the
    /// worker stops the one running), so the timer and the scripts waiting
    /// their turn go, and so do the user's actions held for their triggers,
    /// approved or not: one that still works offline (closing a window or
    /// the file) would go on without the save it was to make first, and
    /// discard the record's edits the banner keeps.
    pub(super) fn stop_scripts(&mut self) {
        self.script.discard_offer = None;
        self.script.discarding = None;
        self.w.timer = None;
        self.script.queued.clear();
        self.script.closing_windows.clear();
        self.script.entered_during_exit = None;
        self.script.held.clear();
        self.script.resumes.clear();
        self.script.discard_pending_close();
        for id in self.window_ids() {
            self.with_window(id, |app| {
                app.w.pending_enter = None;
                app.drop_keystrokes();
            });
        }
    }

    /// Show what a script left in the window. Once the connection to the
    /// host is lost the window stays as it is: a layout or records the
    /// script went to could not be read.
    pub(super) fn apply_window(&mut self, ctx: &egui::Context, update: WindowUpdate) {
        if self.w.connection_lost.is_some() {
            return;
        }
        let previous = self.window_state();
        let WindowUpdate {
            file: _,
            state,
            data_changed,
            refreshed,
            objects,
            scroll,
            fronted,
            originals,
            found_set,
            background: _,
        } = update;
        // A pure targeted update (and its unchanged final snapshot) retains
        // completed results outside the requested objects. Other state changes
        // still invalidate all calculation contexts before targets are applied.
        let retain_results = !data_changed
            && !refreshed
            && found_set.is_none()
            && state == previous
            && (!objects.is_empty() || self.w.calcs.retains_targeted_results());
        if !retain_results {
            self.w.calcs.forget_results();
            if let Some(session) = &self.w.session {
                session.report_data_changed();
            }
        }
        if let Some(summary) = found_set {
            self.w.found_set_revision = self.w.found_set_revision.wrapping_add(1);
            self.w.found_set = summary;
        }
        // The tab panels steps brought to the front (Go to Object); the
        // others stay as the window shows them.
        for (layout, control, panel) in fronted {
            self.w.document.panels.insert((layout, control), panel);
        }
        let Some(session) = self.w.session.as_mut() else {
            return;
        };
        let mode = match state.mode {
            RunMode::Browse => Mode::Browse,
            RunMode::Find => Mode::Find,
            RunMode::Preview => Mode::Preview,
            RunMode::Layout => Mode::Layout,
        };
        // An exit runs with the old editor active (as_active), even
        // when the user has tabbed into a different portal. Only that
        // source can stand in for the editor waiting for OnObjectEnter.
        let entered = self.script.entered_during_exit.filter(|entry| {
            entry.window == self.w.id
                && self
                    .w
                    .document
                    .active_related
                    .is_some_and(|active| entry.to.same_editor(&active))
        });
        let same_record = mode == self.w.mode
            && state.layout == session.layout
            && state.record == session.current_record().map(|(_, record)| record.id);
        // The user's related field a trigger held stays held only while
        // the script leaves the focus, the mode, the layout and the record
        // as they were.
        if let Some(object) = self.w.document.held_related_object() {
            let kept = same_record
                && state.focus.is_none()
                && !state.field_focus
                && state.portal.is_some_and(|row| {
                    row.field.is_some_and(|field| {
                        field == object
                            || entered.is_some_and(|entry| {
                                entry.to.object == object && entry.from == Some((row.object, field))
                            })
                    })
                });
            if !kept {
                self.w.document.drop_related_hold();
            }
        }
        if mode != self.w.mode || state.layout != session.layout || state.focus.is_some() {
            if mode != self.w.mode || state.layout != session.layout {
                self.w.layout_workspace.clear_history();
            }
            // A trigger that ends with the focus where the user put it
            // (the option set being entered) keeps the set's waiting
            // change; one that moved the focus or the context does not.
            if mode == self.w.mode
                && state.layout == session.layout
                && !state.field_focus
                && state.focus.is_some()
                && state.focus == self.w.document.active
            {
                self.w.document.cancel_pending_focus_keeping_option();
            } else {
                self.w.document.cancel_pending_focus();
            }
            // A later navigation or field step wins over Close Popover's
            // pending return to the button, even in the same worker slice.
            self.w.document.cancel_popover_focus();
        }
        // Entering Find mode puts the focus in the request's first field.
        let entered_find = mode == Mode::Find && self.w.mode != Mode::Find;
        if mode != self.w.mode {
            if self.w.mode == Mode::Layout {
                self.w.layout_workspace.dismiss_deselected_popovers();
            }
            self.w.mode = mode;
            self.w.calcs.forget_results();
        }
        if let Some(layout) = state.layout.filter(|l| Some(*l) != session.layout) {
            // The table left keeps its record for the window's return; the
            // script's record is the new layout's.
            let schema = self.w.calcs.schema().map(AsRef::as_ref);
            let first = session.layout.is_none();
            // The window's found set size was the table left's; one the
            // script's change left is already the new table's.
            if found_set.is_none() && !session.shares_table(layout, schema) {
                self.w.found_set = None;
            }
            let key = session.select_layout_with_schema(layout, schema);
            // On a layout the account may not see, a window a script
            // opened there (New Window) shows the blank page, and Go to
            // Related Record names it in the toolbar, as FileMaker Pro
            // 26.0.3 does (#696).
            session.blank_start = first && !session.shows_layout(layout);
            session.current = state.index;
            self.request_layout_with_origin(ctx, Some(key), true);
        } else if data_changed || refreshed {
            session.current = state.index;
            let key = session.refresh();
            self.w.calcs.data_changed();
            self.request_page(ctx, key);
        } else if state.index != session.current {
            let key = session.go_to(state.index);
            self.request_page(ctx, key);
        }
        if let Some(session) = &mut self.w.session {
            session.preview_page = state.preview_page;
            // Also when the layout stays: Go to Related Record to the hidden
            // layout the window opened on names it and leaves the blank
            // page; Go to Layout there drops the name (#696).
            let hidden = session.layout.is_some_and(|id| !session.shows_layout(id));
            session.hidden_named = state.hidden_named && hidden;
            if session.hidden_named {
                session.blank_start = false;
            }
        }
        if data_changed {
            self.refresh_other_windows(ctx);
        }
        if !objects.is_empty() {
            if let Some(session) = &self.w.session {
                session.report_data_changed();
            }
        }
        for refresh in &objects {
            if let Some(session) = self.w.session.as_ref() {
                self.w.calcs.refresh_object(refresh, session);
            }
        }
        // The views the script's window has, the ones it set included:
        // added to the window's, so that an entry the window gained since
        // the script's snapshot (another window's script, paused) stays.
        self.w.view = state.view.into();
        self.w
            .views
            .extend(state.views.iter().map(|(l, v)| (*l, ViewMode::from(*v))));
        // Find mode's requests, by field name.
        self.w.find = FindState {
            requests: state.find.clone(),
            current: state.find_index,
            focused_field: if mode == Mode::Find {
                state.focus.clone()
            } else {
                None
            },
            focus_first: self.w.find.focus_first || entered_find,
            focus_object: self.w.find.focus_object,
        };
        if self.w.find.requests.is_empty() {
            self.w.find = FindState::default();
        }
        self.w.find.current = self.w.find.current.min(self.w.find.requests.len() - 1);
        // Even an unchanged script sends its final window. Protect the
        // omitted edit only until the worker publishes one of its own.
        // That edit's Commit or Revert must still clear it.
        let omitted = self
            .w
            .uncommitted
            .as_ref()
            .and_then(|&(layout, record, _)| {
                (state.uncommitted.is_empty()
                    && state.omitted_edit == Some((layout, record, self.w.script_edit_revision)))
                .then_some((layout, record))
            });
        // The worker keeps no drafts of a record it left: it committed or
        // reverted those the window gave it, also behind Freeze Window. A
        // window it has not settled since the window's snapshot is as the
        // user left it (`Uncommitted::ui_input`), and so is what the user
        // put in after the snapshot.
        if let Some((layout, record)) = (previous.layout.zip(previous.record))
            .filter(|left| state.layout.zip(state.record) != Some(*left))
            .filter(|_| !state.uncommitted.ui_input)
        {
            self.w.document.settle_record(layout, record, state.input);
        }
        if let Some((layout, record)) = state
            .layout
            .zip(state.record)
            .filter(|key| Some(*key) != omitted || !state.drafts.is_empty())
        {
            // A Browse commit with later repetitions comes back through
            // the worker. Revert reports a data change only when it
            // discards a new record, which clears the current record.
            if data_changed
                && !self.w.record_capabilities.globals.is_empty()
                && self.script.saving == Some(self.w.id)
                && self.script.saving_record == Some((layout, record))
                && previous.layout == state.layout
                && previous.record == state.record
                && state.drafts.is_empty()
                && state.uncommitted.is_empty()
            {
                if let Some(session) = &self.w.session {
                    self.w.calcs.show_saved_globals(
                        session,
                        record,
                        &previous.drafts,
                        &previous.uncommitted.related,
                    );
                }
            }
            // A refused worker save may have read a newer row. It must not
            // replace the originals of the UI draft whose accepted version
            // is retained: that would turn a real conflict into "unchanged".
            let preserved: HashMap<_, _> = if self.w.retained.contains_key(&(layout, record)) {
                self.w
                    .document
                    .drafts()
                    .remove(&(layout, record))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|draft| (draft.name, draft.original))
                    .collect()
            } else {
                HashMap::new()
            };
            // The user's input the script did not commit or revert.
            let typing =
                (state.uncommitted.ui_input).then(|| self.w.document.take_typing(layout, record));
            self.w.document.clear_record(layout, record);
            for (field, value) in &state.drafts {
                let original = preserved
                    .get(field)
                    .cloned()
                    .unwrap_or_else(|| originals.get(field).cloned().flatten().unwrap_or_default());
                let open = &state.uncommitted;
                let scripted = open
                    .named_cells
                    .get(field)
                    .and_then(|cell| open.cells.get(cell))
                    .map(|text| text.as_deref().unwrap_or_default());
                self.w.document.put_worker_draft(
                    layout,
                    record,
                    field,
                    original,
                    value.clone().unwrap_or_default(),
                    scripted,
                );
            }
            if let Some(typing) = typing {
                self.w.document.keep_typing(layout, record, typing);
            }
        }
        self.w.portal = state
            .layout
            .zip(state.record)
            .zip(state.portal)
            .map(|((layout, record), row)| (layout, record, row));
        // A step put the focus in a field of a portal row (Go to Field, Go
        // to Object, Go to Portal Row): that row's editor takes it. A focus
        // that has not landed yet goes when a later update leaves the
        // focus anywhere else.
        match self.w.portal {
            Some((layout, record, row)) if state.field_focus && row.row > 0 => {
                if let Some(field) = row.field {
                    // A previous field step may still be waiting for its
                    // editor. It must not take focus back from this row.
                    self.w.document.focus = None;
                    self.w.document.focus_first = false;
                    self.w.document.select_all = false;
                    self.w.document.portal_focus = Some(crate::document::PortalFocus {
                        layout: u64::from(layout),
                        parent: record,
                        row: row.row,
                        field,
                        repetition: row.repetition,
                        select: state.select,
                    });
                }
            }
            Some((_, _, row)) if row.field.is_some() => {}
            _ => self.w.document.portal_focus = None,
        }
        // The user may already be in a different row. Its queued enter
        // trigger needs that editor even if the old row's exit script committed.
        let document = &mut self.w.document;
        document.portal_field_exit_pending = mode == Mode::Browse
            && state.portal.is_none_or(|row| row.field.is_none())
            && entered.is_none()
            && document
                .active_related
                .is_some_and(|active| active.portal.is_some());
        // The script left the record's own field the editor shows entered
        // (Go to Field [], a portal row selected) and stayed on the record
        // (#1527).
        document.local_field_exit_pending = mode == Mode::Browse
            && same_record
            && state.focus.is_none()
            && state.portal.is_none_or(|row| row.field.is_none())
            && document.active_related.is_none()
            && document.active.is_some();
        // A field an earlier update put the focus in goes, before its
        // editor takes it, when this one leaves the focus anywhere else.
        if let Some(requested) = document.scripted_focus.take() {
            if document.focus.as_ref() == Some(&requested.field) {
                if state.focus.as_ref() == Some(&requested.field) {
                    document.scripted_focus = Some(requested);
                } else {
                    document.focus = None;
                }
            }
        }
        document.active_object = state.object;
        document.script_focus(state.focus.as_deref());
        // A step moved the selection in the field it focuses: Set
        // Selection, or an Insert step, which puts the insertion point after
        // what it inserted (`None`: after the field's text). A selection
        // only reset, with the field unchanged, leaves the editor's. Its
        // length is the text's as the step left it, a draft's or else the
        // editor's; a field whose editor does not have the focus yet takes
        // it when it does. The same range in a different field also moves.
        if state.selection != previous.selection
            || (state.selection.is_some() && state.focus != previous.focus)
        {
            let at = state
                .layout
                .zip(state.record)
                .map(|(layout, record)| (u64::from(layout), record));
            if let Some((field, at)) = state
                .focus
                .as_deref()
                .filter(|field| {
                    state.selection.is_some()
                        || state.drafts.get(*field) != previous.drafts.get(*field)
                })
                .zip(at)
            {
                let len = state
                    .drafts
                    .get(field)
                    .map(|value| value.as_deref().map_or(0, |value| value.chars().count()));
                self.w
                    .document
                    .place_cursor(ctx, at, field, state.selection, len);
            }
        }
        if omitted.is_none() {
            self.apply_script_edits(&state, &previous);
        }
        if let Some(focus) = &state.focus {
            if state.field_focus || self.w.document.active.as_ref() != Some(focus) {
                self.w.document.focus = Some(focus.clone());
                self.w.document.scripted_focus =
                    (mode == Mode::Browse).then(|| crate::document::ScriptedFocus {
                        field: focus.clone(),
                        layout: state.layout,
                        record: state.record,
                        typing: state.typing.as_ref() == Some(focus),
                    });
                self.w.document.select_all = state.select;
                if state.field_focus {
                    self.w.document.focus_first = false;
                }
            }
        }
        self.w.document.scroll.queue(scroll, &state);
        self.w.hidden = state.hidden;
        self.w.title = state.title;
        self.w.show_toolbar = state.toolbar;
        self.w.toolbar_locked = state.toolbar_locked;
        self.w.formatting_allowed = state.formatting_allowed;
        self.w.touch_keyboard = state.touch_keyboard;
        self.w.menubar = state.menubar;
        self.w.document.zoom.set_percent(state.zoom);
        self.w.zoom_locked = state.zoom_locked;
        self.w.requests = state.requests;
        self.w.uuid = state.uuid;
        self.w.style = state.style;
    }

    fn apply_script_edits(&mut self, state: &WindowState, previous: &WindowState) {
        self.w.script_edit_revision = self.w.script_edit_revision.wrapping_add(1);
        self.w.uncommitted = state
            .layout
            .zip(state.record)
            .filter(|_| !state.uncommitted.is_empty())
            .map(|(layout, record)| (layout, record, state.uncommitted.clone()));
        // The user's edits of related records the record still keeps stay;
        // a commit or a revert ended the others, or a script replaced them.
        // A record begun in a creation row stays while the record keeps it,
        // showing the values the record holds (a script's Set Field too).
        let at = state.layout.zip(state.record);
        self.w.document.settle_related(|field| {
            let open = &state.uncommitted.related;
            if !at.is_some_and(|(layout, record)| {
                (u64::from(layout), record) == (field.layout, field.parent)
            }) {
                return None;
            }
            match field.row {
                RelatedRow::Record(record) => open
                    .iter()
                    .any(|d| {
                        !d.deleted
                            && d.table == field.table
                            && d.record == Some(record)
                            && d.typed.contains(&field.field)
                    })
                    .then_some(None),
                RelatedRow::New { occurrence, id } => open
                    .iter()
                    .find(|d| d.begun == Some(id) && d.occurrence == occurrence)
                    .map(|d| {
                        d.cells
                            .get(&field.field)
                            .map(|v| v.clone().unwrap_or_default())
                    }),
            }
        });
        // Adopt new rows and inserts after settling old edits. The worker
        // does not know the window's new row ids yet, so settling after
        // adoption would immediately discard the new buffers.
        if let Some((layout, parent, open)) = &mut self.w.uncommitted {
            for draft in open.related.iter_mut().filter(|d| !d.deleted) {
                let occurrence = draft.occurrence;
                let (row, inserts_only) = match (draft.record, draft.begun) {
                    (None, None) => {
                        let id = self.w.document.adopt_begun();
                        draft.begun = Some(id);
                        (RelatedRow::New { occurrence, id }, false)
                    }
                    (Some(record), _) if !draft.inserted.is_empty() => {
                        (RelatedRow::Record(record), true)
                    }
                    _ => continue,
                };
                // The first redraw reconciles typed cells with their editor
                // buffers. An Insert left in the field needs a buffer too,
                // or the redraw discards it before the user's save.
                for &cell in &draft.typed {
                    let original = if inserts_only {
                        let Some(entry) = draft.inserted.get(&cell) else {
                            continue;
                        };
                        // A dialog can publish the draft before the insert.
                        // Only skip an insert already shown, so a repeated
                        // update cannot overwrite typing during a pause; a
                        // later insert into the field has its own key.
                        if previous.uncommitted.related.iter().any(|old| {
                            old.key == draft.key && old.inserted.get(&cell) == Some(entry)
                        }) {
                            continue;
                        }
                        entry.original.as_str()
                    } else {
                        ""
                    };
                    let field = crate::document::RelatedField {
                        layout: u64::from(*layout),
                        parent: *parent,
                        table: draft.table,
                        row,
                        field: cell,
                    };
                    let value = draft
                        .cells
                        .get(&cell)
                        .and_then(Option::as_deref)
                        .unwrap_or_default();
                    self.w.document.put_related_edit(
                        field,
                        occurrence,
                        draft.version,
                        original,
                        value,
                    );
                }
            }
        }
    }

    /// The user's input in the viewport being drawn, any window of the
    /// app's, starts the idle script's count again.
    pub(super) fn note_idle_activity(&mut self, ctx: &egui::Context) {
        if let Some((_, clock)) = &mut self.script.idle {
            if crate::plugin_ui::user_active(ctx) {
                clock.note_activity(Instant::now());
            }
        }
    }

    /// The script `FM.RunScriptIdle` scheduled. The app's activity, in any
    /// window, starts its count again (the plug-in counts FileMaker's user
    /// activity, docs/re/mbs-plugin.md 2). Once due, it starts once, when
    /// no script runs, in the window that scheduled it; with that window
    /// closed it is dropped.
    pub(super) fn tick_idle(&mut self, ctx: &egui::Context) {
        let Some((owner, clock)) = &mut self.script.idle else {
            return;
        };
        let owner = *owner;
        let now = Instant::now();
        if crate::plugin_ui::user_active(ctx) {
            clock.note_activity(now);
        }
        let open = self.w.id == owner || self.windows.iter().any(|d| d.id == owner);
        if !open {
            self.script.idle = None;
            return;
        }
        if !clock.due(now) {
            ctx.request_repaint_after(clock.until_due(now));
            return;
        }
        if self.script.running || self.script.prompt.is_some() {
            return;
        }
        self.script.idle = None;
        self.with_window(owner, |app| app.start_script(ctx, Start::Idle));
    }

    /// The time until OnTimer is due; starts it when it is.
    pub(super) fn tick_timer(&mut self, ctx: &egui::Context) {
        let ids: Vec<_> = std::iter::once(&self.w)
            .chain(&self.windows)
            .filter(|d| d.timer.is_some())
            .map(|d| d.id)
            .collect();
        let now = Instant::now();
        for id in ids {
            self.with_window(id, |app| {
                let Some((interval, next)) = app.w.timer else {
                    return;
                };
                if now >= next {
                    app.w.timer = Some((interval, now + interval));
                    if !app.script.running {
                        app.start_script(ctx, Start::Timer);
                    }
                }
                if let Some((_, next)) = app.w.timer {
                    ctx.request_repaint_after(next.saturating_duration_since(now));
                }
            });
        }
    }

    /// Esc / Cmd-period while a script runs; Esc in a pause cancels it.
    pub(super) fn abort_keys(&mut self, ctx: &egui::Context) {
        // The host's message over the window, or its alert that a file was
        // disconnected, takes Escape for itself.
        if !self.script.running
            || self.script.prompt.is_some()
            || self.host_message_shown()
            || self.forced_alert_shown()
        {
            return;
        }
        // So does the app's own alert (a pause's message, a waiting
        // alert): Escape dismisses it, as Return does, while Command-period
        // still stops the script (#859). Only a new press of Escape stops
        // it: the repeats of a held Escape that dismissed an alert do not.
        let alert = self.error.is_some();
        let abort = ctx.input_mut(|input| {
            let mut escape = false;
            if !alert {
                input.events.retain(|event| match event {
                    egui::Event::Key {
                        key: Key::Escape,
                        pressed: true,
                        repeat,
                        modifiers,
                        ..
                    } if modifiers.matches_logically(egui::Modifiers::NONE) => {
                        escape |= !repeat;
                        false
                    }
                    _ => true,
                });
            }
            escape || input.consume_key(egui::Modifiers::COMMAND, Key::Period)
        });
        if !abort {
            return;
        }
        if let Some(PausedScript { owner, .. }) = self.script.paused {
            self.answer_pause_window(ctx, owner, None);
        } else if let Some(pause) = self.script.answered_pause {
            // The pause's answer waits for an edit's preparation
            // (`send_pause_answers`), and the worker still waits in the
            // pause: a stop there would not take the edit. Where the pause
            // allows a stop, Cancel replaces the answer and stops after
            // the worker has taken the window's edits; where it does not,
            // Esc does nothing.
            if pause.allow_abort {
                let cancel = PauseAnswer::Cancel { stopping: true };
                self.script.pause_answers = vec![(pause.owner, cancel)];
                self.send_pause_answers(ctx);
            }
        } else {
            self.worker.abort_script();
        }
    }

    /// Return the paused window's edits on Cancel or at the worker's
    /// request. Otherwise the final update can restore an earlier draft.
    pub(super) fn answer_pause_window(&mut self, ctx: &egui::Context, owner: u32, id: Option<u64>) {
        let answer = match id {
            Some(id) => PauseAnswer::Window(id),
            None => PauseAnswer::Cancel {
                stopping: self.script.paused.is_some_and(|p| p.allow_abort),
            },
        };
        self.answer_pause(ctx, owner, answer);
    }

    /// End the pause with `answer`, from `window`'s state. The window is
    /// the script's from now on, as it is once the answer has gone.
    fn answer_pause(&mut self, ctx: &egui::Context, window: u32, answer: PauseAnswer) {
        if let Some(pause) = self.script.paused.take() {
            self.script.answered_pause = Some(pause);
        }
        self.script.pause_answers.push((window, answer));
        self.send_pause_answers(ctx);
    }

    /// Send the answers to the pause, oldest first, each once its window
    /// waits for no edit preparation. Typed text counts in the window's
    /// state only once its record is locked (the host answered): sent
    /// earlier, the script went on without it, and its final window then
    /// dropped the text
    /// ([#2087](https://github.com/OpenMaker-Dev/openmaker/issues/2087)).
    pub(super) fn send_pause_answers(&mut self, ctx: &egui::Context) {
        while let Some(&(window, answer)) = self.script.pause_answers.first() {
            // `None`: the window closed. A window whose connection is lost
            // waits for nothing: its preparation is not answered.
            let edit = self.with_window(window, |app| {
                // A resumed script can select any window in this file.
                // Wait for every edit its answer will carry. A Cancel
                // takes only the paused window before it stops or asks
                // for a fresh snapshot at the end of the pause.
                let mut preparing = false;
                let mut failed = false;
                for doc in app.docs().filter(|d| d.file_id == app.w.file_id) {
                    if doc.id != window && matches!(answer, PauseAnswer::Cancel { .. }) {
                        continue;
                    }
                    preparing |= doc.document.preparing_edit();
                    failed |= doc.document.failed_edit();
                }
                (app.w.connection_lost.is_none(), preparing, failed)
            });
            match edit {
                Some((true, true, _)) => return,
                Some((true, false, true)) => {
                    // The host refused the edit. Its text stays for the
                    // user to copy or discard (Discard Input), which the
                    // pause, back, lets them do: an answer now would leave
                    // the text out, and the script's window then drop it.
                    // Continue or Cancel is given again; the timer's
                    // request waits.
                    if let Some(pause) = self.script.answered_pause.take() {
                        self.script.paused = Some(pause);
                    }
                    if matches!(answer, PauseAnswer::Window(_)) {
                        return;
                    }
                    self.script.pause_answers.remove(0);
                    continue;
                }
                _ => {}
            }
            self.script.pause_answers.remove(0);
            let live = edit.is_some_and(|(live, ..)| live);
            if answer == PauseAnswer::Resume {
                // Continue goes on in the window it was clicked in.
                let sent = live
                    && self.with_window(window, |app| {
                        let answer =
                            Answer::Resume(Box::new(app.window_state()), app.other_window_states());
                        app.enqueue_request(ctx, Request::Answer { prompt: 0, answer })
                    }) == Some(true);
                if sent {
                    // The pause is over. What else waits would answer the
                    // next one.
                    self.script.end_pause();
                    return;
                }
                // The window closed or lost its connection while its
                // Continue waited, and the script cannot go on in it:
                // answer as Cancel does, from the paused script's window
                // with its edits, so the script does not stay paused.
                let (owner, stopping) = self
                    .script
                    .answered_pause
                    .map_or((window, false), |p| (p.owner, p.allow_abort));
                let cancel = PauseAnswer::Cancel { stopping };
                self.script.pause_answers.insert(0, (owner, cancel));
                continue;
            }
            // Nor is a window whose connection is lost the script's to
            // take: its edits would go to a file that cannot save them.
            let (state, others) = self
                .with_window(window, |app| {
                    if !live {
                        return (None, Vec::new());
                    }
                    // Keep the editor by record identity across the last
                    // redraw. A later user save still needs its
                    // OnObjectSave trigger.
                    if answer == (PauseAnswer::Cancel { stopping: true }) {
                        app.w.document.hold_related_focus();
                    }
                    let others = if matches!(answer, PauseAnswer::Window(_)) {
                        app.other_window_states()
                    } else {
                        Vec::new()
                    };
                    (Some(Box::new(app.window_state())), others)
                })
                .unwrap_or_default();
            // The worker leaves the pause at any answer but a Cancel that
            // may not stop the script: it then asks for the window.
            let ends = answer != (PauseAnswer::Cancel { stopping: false });
            let (prompt, answer) = match answer {
                PauseAnswer::Window(id) => (id, Answer::PauseWindow(state, others)),
                PauseAnswer::Resume | PauseAnswer::Cancel { .. } => (0, Answer::CancelPause(state)),
            };
            self.answer_window(ctx, window, prompt, answer);
            if ends {
                self.script.end_pause();
            } else {
                // With Allow User Abort off the worker still needs its
                // requested window, even if Cancel and the timer coincided.
                self.script.paused = None;
                self.script.answered_pause = None;
            }
        }
    }

    /// A worker waiting for an answer must hear back even if another
    /// file is in front and its window has lost its connection.
    pub(super) fn answer_window(
        &mut self,
        ctx: &egui::Context,
        owner: u32,
        prompt: u64,
        answer: Answer,
    ) {
        let request = Request::Answer { prompt, answer };
        if let Err(err) = self.worker.send(ctx, self.epoch, owner, request) {
            self.fail(&err);
        }
    }

    pub(super) fn answer(&mut self, ctx: &egui::Context, prompt: u64, answer: Answer) {
        self.request(ctx, Request::Answer { prompt, answer });
    }

    // ----- drawing ---------------------------------------------------------------

    /// The pause bar: Continue and Cancel. True when a click on it waits
    /// for an edit preparation (`send_pause_answers`), or did not end the
    /// pause because the host refused the edit: the field typed in stays
    /// entered, as the window was when the answer was given (Continue goes
    /// on from the window as the user left it).
    pub(super) fn pause_bar(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(PausedScript { owner, seconds, .. }) = self.script.paused else {
            return false;
        };
        let ctx = ui.ctx().clone();
        let (mut resume, mut cancel) = (false, false);
        egui::Panel::top("script_paused").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(match seconds {
                    Some(s) => format!("Script paused for {s} seconds"),
                    None => "Script paused".to_owned(),
                }));
                resume = ui.button("Continue").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if resume {
            self.answer_pause(&ctx, self.w.id, PauseAnswer::Resume);
        } else if cancel {
            self.answer_pause_window(&ctx, owner, None);
        } else {
            return false;
        }
        // Waiting, or given again over a refused edit.
        !self.script.pause_answers.is_empty() || self.script.paused.is_some()
    }

    /// The prompt on screen, as a modal.
    pub(super) fn prompt(&mut self, ctx: &egui::Context) {
        // A script's dialog that came while the host's alert that a file was
        // disconnected shows waits for its OK: one dialog takes the keys.
        if self.forced_alert_shown() {
            return;
        }
        let Some(view) = self.script.prompt.as_mut() else {
            return;
        };
        let frame = egui::Frame::new()
            .fill(theme::DIALOG_BG)
            .stroke(egui::Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(12))
            .shadow(ctx.global_style().visuals.window_shadow)
            .inner_margin(egui::Margin::same(16));
        let mut answer = None;
        // A sign-in shows the dialog a layout's sign-in shows.
        if let Some(dialog) = view.login.as_mut() {
            use crate::open_file::LoginAction;
            answer = match dialog.show(ctx) {
                Some(LoginAction::Open) => Some(Answer::SignIn(Some(crate::scripting::SignIn {
                    account: dialog.account.trim().to_owned(),
                    password: std::mem::take(&mut dialog.password),
                }))),
                Some(LoginAction::Cancel) => Some(Answer::SignIn(None)),
                None => None,
            };
        }
        if let Some(dialog) = view.sort.as_mut() {
            answer = dialog.show_browse(ctx).map(Answer::Sort);
        }
        if let (Some(panel), Prompt::ContainerFile(dialog)) = (&view.panel, &view.prompt) {
            use crate::file_panel::Answer as Panel;
            match panel.answer() {
                Some(Panel::Chosen { path, .. }) => {
                    answer = Some(Answer::ContainerFile(Some(
                        crate::scripting::ContainerFileDialog {
                            path: path.display().to_string(),
                            chosen: Some(path),
                            ..dialog.clone()
                        },
                    )));
                }
                Some(Panel::Canceled) => answer = Some(Answer::ContainerFile(None)),
                // No panel after all (no portal): the dialog asks.
                Some(Panel::Unavailable) => view.panel = None,
                None => {}
            }
        }
        if let Some(answer) = answer {
            let id = view.id;
            self.script.prompt = None;
            self.answer(ctx, id, answer);
            return;
        }
        if view.login.is_some() || view.sort.is_some() || view.panel.is_some() {
            return;
        }
        egui::Modal::new(Id::unique(("script_prompt", view.id)))
            .frame(frame)
            .backdrop_color(theme::SCRIM)
            .show(ctx, |ui| {
                ui.set_width(match view.prompt {
                    Prompt::Export(_)
                    | Prompt::ImportSource(_)
                    | Prompt::ContainerFile(_)
                    | Prompt::Import(_)
                    | Prompt::Pdf(_)
                    | Prompt::Print(_)
                    | Prompt::PageSetup(_) => 520.0,
                    _ => 320.0,
                });
                answer = show_prompt(ui, view);
            });
        if let Some(answer) = answer {
            let id = view.id;
            self.script.prompt = None;
            self.answer(ctx, id, answer);
        }
    }
}

/// One prompt's contents; the answer once the user chose.
fn show_prompt(ui: &mut egui::Ui, view: &mut PromptView) -> Option<Answer> {
    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    let escape = ui.input(|i| i.key_pressed(Key::Escape));
    let heading = |ui: &mut egui::Ui, text: &str| {
        ui.add(
            egui::Label::new(
                RichText::new(text)
                    .font(egui::FontId::new(theme::BODY, theme::semibold()))
                    .color(theme::TEXT),
            )
            .wrap(),
        );
    };
    match &view.prompt {
        // Shown as a `LoginDialog` (`prompt`).
        Prompt::SignIn { .. } => None,
        Prompt::Alert {
            message,
            detail,
            confirm,
            can_cancel,
        } => {
            heading(ui, message);
            if !detail.is_empty() {
                ui.label(RichText::new(detail).font(theme::small()));
            }
            ui.add_space(12.0);
            let mut choice = None;
            ui.horizontal(|ui| {
                if *confirm
                    && *can_cancel
                    && widgets::dialog_button(ui, "Cancel", false, true).clicked()
                {
                    choice = Some(AlertChoice::Cancel);
                }
                let label = if *confirm { "Continue" } else { "OK" };
                if widgets::dialog_button(ui, label, true, true).clicked() || enter {
                    choice = Some(AlertChoice::Continue);
                }
            });
            if escape && choice.is_none() {
                choice = Some(if *can_cancel {
                    AlertChoice::Cancel
                } else {
                    AlertChoice::Continue
                });
            }
            choice.map(Answer::Alert)
        }
        Prompt::Confirm {
            title,
            message,
            ok,
            default,
        } => {
            // Without a title, the message is the alert's one line, as
            // FileMaker Pro's alerts show it.
            if title.is_empty() {
                heading(ui, message);
            } else {
                heading(ui, title);
                ui.label(message);
            }
            ui.add_space(12.0);
            let mut answer = None;
            ui.horizontal(|ui| {
                if widgets::dialog_button(ui, "Cancel", false, true).clicked() || escape {
                    answer = Some(Answer::Confirm(false));
                }
                if widgets::dialog_button(ui, ok, *default, true).clicked() || (enter && *default) {
                    answer = Some(Answer::Confirm(true));
                }
            });
            answer
        }
        Prompt::PluginDialog { dialog, deadline } => {
            crate::plugin_ui::alert(ui, dialog, *deadline, enter).map(Answer::PluginDialog)
        }
        Prompt::Dialog(dialog) => {
            // "Close after (seconds)": once the time is up the dialog
            // closes as no button, `Get ( LastMessageChoice )` 0 (Claris).
            let closes = dialog
                .close_after
                .and_then(|seconds| std::time::Duration::try_from_secs_f64(seconds).ok())
                .and_then(|after| view.opened.checked_add(after));
            if let Some(closes) = closes {
                let now = std::time::Instant::now();
                if now >= closes {
                    return Some(Answer::Dialog(DialogResponse {
                        button: 0,
                        inputs: view
                            .inputs
                            .iter()
                            .map(|t| om_data::calc::Value::text(t.clone()))
                            .collect(),
                    }));
                }
                ui.ctx().request_repaint_after(closes - now);
            }
            if !dialog.title.is_empty() {
                heading(ui, &dialog.title);
            }
            if !dialog.message.is_empty() {
                ui.add(egui::Label::new(&dialog.message).wrap());
            }
            for (input, value) in dialog.inputs.iter().zip(view.inputs.iter_mut()) {
                ui.add_space(6.0);
                let label = ui.label(&input.label);
                let edit = ui
                    .add(
                        egui::TextEdit::singleline(value)
                            .password(input.password)
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(label.id);
                // An input method's deletions are counted against it
                // (OpenMaker Go); a password is not copied anywhere.
                if !input.password {
                    crate::document::note_focused_text(ui, edit.id, value);
                }
            }
            ui.add_space(12.0);
            let mut chosen = None;
            ui.horizontal(|ui| {
                // FileMaker puts the default button last (rightmost).
                for (i, button) in dialog.buttons.iter().enumerate().rev() {
                    if widgets::dialog_button(ui, &button.label, i == 0, true).clicked() {
                        chosen = Some(i);
                    }
                }
            });
            if enter && chosen.is_none() {
                chosen = Some(0);
            }
            if escape && chosen.is_none() && dialog.buttons.len() > 1 {
                // Esc chooses the second button, FileMaker's Cancel.
                chosen = Some(1);
            }
            chosen.map(|i| {
                Answer::Dialog(DialogResponse {
                    button: i as u8 + 1,
                    inputs: view
                        .inputs
                        .iter()
                        .map(|t| om_data::calc::Value::text(t.clone()))
                        .collect(),
                })
            })
        }
        // Shown as a `SortOrder` (`prompt`).
        Prompt::Sort { .. } => None,
        Prompt::Export(_) => {
            let PromptView {
                prompt: Prompt::Export(dialog),
                pick,
                order_pick,
                ..
            } = view
            else {
                return None;
            };
            transfer::export(ui, dialog, pick, order_pick)
        }
        Prompt::PageSetup(_) => {
            let Prompt::PageSetup(settings) = &mut view.prompt else {
                return None;
            };
            crate::page_setup::dialog(ui, settings)
        }
        Prompt::Print(_) => {
            let Prompt::Print(dialog) = &mut view.prompt else {
                return None;
            };
            crate::printing::dialog(ui, dialog)
        }
        Prompt::Pdf(_) => {
            let Prompt::Pdf(dialog) = &mut view.prompt else {
                return None;
            };
            transfer::pdf(ui, dialog)
        }
        Prompt::ImportSource(_) => {
            let Prompt::ImportSource(dialog) = &mut view.prompt else {
                return None;
            };
            transfer::import_source(ui, dialog)
        }
        Prompt::ContainerFile(_) => {
            let Prompt::ContainerFile(dialog) = &mut view.prompt else {
                return None;
            };
            transfer::container_file(ui, dialog)
        }
        Prompt::Import(_) => {
            let Prompt::Import(dialog) = &mut view.prompt else {
                return None;
            };
            transfer::import(ui, dialog)
        }
        Prompt::ImportSummary {
            total,
            added,
            updated,
            skipped,
        } => transfer::summary(ui, *total, *added, *updated, *skipped),
        Prompt::Index { field, values } => {
            heading(ui, &format!("View Index for \u{201c}{field}\u{201d}"));
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    for (i, value) in values.iter().enumerate() {
                        ui.selectable_value(&mut view.pick, i, value);
                    }
                });
            ui.add_space(12.0);
            let mut answer = None;
            ui.horizontal(|ui| {
                if widgets::dialog_button(ui, "Cancel", false, true).clicked() || escape {
                    answer = Some(Answer::Index(None));
                }
                let enabled = view.pick < values.len();
                if (widgets::dialog_button(ui, "Paste", true, enabled).clicked()
                    || enter && enabled)
                    && answer.is_none()
                {
                    answer = Some(Answer::Index(values.get(view.pick).cloned()));
                }
            });
            answer
        }
    }
}

/// `Get ( ActiveModifierKeys )`: Shift 1, Caps Lock 2, Control 4, Option or
/// Alt 8, Command 16 (the Claris reference; Caps Lock is not reported by
/// the window system here).
pub(super) fn modifier_keys(modifiers: egui::Modifiers) -> i64 {
    let mut keys = 0;
    if modifiers.shift {
        keys |= 1;
    }
    if modifiers.ctrl {
        keys |= 4;
    }
    if modifiers.alt {
        keys |= 8;
    }
    if modifiers.mac_cmd {
        keys |= 16;
    }
    keys
}

#[cfg(test)]
mod modifier_tests {
    use super::modifier_keys;
    #[test]
    fn control_is_reported_when_egui_aliases_command_to_control() {
        assert_eq!(
            modifier_keys(egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            }),
            4
        );
        assert_eq!(
            modifier_keys(egui::Modifiers {
                ctrl: true,
                ..Default::default()
            }),
            4
        );
        assert_eq!(
            modifier_keys(egui::Modifiers {
                shift: true,
                ctrl: true,
                alt: true,
                mac_cmd: true,
                command: true
            }),
            1 | 4 | 8 | 16
        );
    }
}

#[cfg(test)]
mod queued_window_tests {
    use super::*;
    use crate::{
        app::windows::{Doc, FIRST},
        session::{Session, Target, DEFAULT_PAGE_SIZE},
    };

    #[test]
    fn finishing_a_job_skips_closed_windows_in_the_queue() {
        for paused in [false, true] {
            let ctx = egui::Context::default();
            let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
            app.w.session = Some(Session::new(
                Target {
                    host: "host".into(),
                    file: "Tasks.fmp12".into(),
                    local: None,
                },
                DEFAULT_PAGE_SIZE,
            ));
            app.windows.push(Doc::new(2));
            app.script.running = true;
            app.script.queued = vec![(2, Start::Timer), (FIRST, Start::Timer)];
            // The running script closed window 2 before yielding. Its
            // queued callback/timer goes with it; the front window's job
            // must still start when this script ends or pauses.
            app.remove_window(2);
            let event = if paused {
                ScriptEvent::Paused {
                    seconds: None,
                    allow_abort: true,
                    skips_auto_entry: None,
                    message: None,
                }
            } else {
                ScriptEvent::Finished {
                    window: Box::new(WindowUpdate {
                        file: 0,
                        state: app.window_state(),
                        data_changed: false,
                        refreshed: false,
                        objects: Vec::new(),
                        scroll: Vec::new(),
                        fronted: Vec::new(),
                        originals: Default::default(),
                        found_set: None,
                        background: false,
                    }),
                    globals: Box::default(),
                    message: None,
                }
            };
            app.on_script_event(&ctx, event);
            assert!(
                app.script.busy(),
                "the surviving window's job starts; paused={paused}"
            );
            assert!(
                app.script.queued.is_empty(),
                "no job stays stranded; paused={paused}"
            );
        }
    }

    /// The script `FM.RunScriptIdle` scheduled starts in the window that
    /// scheduled it, not the current one; it waits while a script runs,
    /// and goes with its window.
    #[test]
    fn the_idle_script_starts_only_in_the_window_that_scheduled_it() {
        use std::time::Instant;
        let ctx = egui::Context::default();
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        let session = || {
            let target = Target {
                host: "host".into(),
                file: "Tasks.fmp12".into(),
                local: None,
            };
            Session::new(target, DEFAULT_PAGE_SIZE)
        };
        app.w.session = Some(session());
        // Window 2 shows another file, so the job's file tells its window.
        let mut second = Doc::new(2);
        second.session = Some(session());
        second.file_id = 77;
        app.windows.push(second);
        let due = || crate::plugin_ui::IdleClock::new(0.0, Instant::now());
        // Its window closed: it goes, and nothing starts.
        app.script.idle = Some((9, due()));
        app.tick_idle(&ctx);
        assert!(app.script.idle.is_none() && app.script.started.is_empty());
        // A running script holds it.
        app.script.running = true;
        app.script.idle = Some((2, due()));
        app.tick_idle(&ctx);
        assert!(app.script.idle.is_some() && app.script.started.is_empty());
        // Then it starts once, as window 2's job, window 1 being current.
        app.script.running = false;
        app.tick_idle(&ctx);
        assert!(app.script.idle.is_none());
        assert_eq!(app.script.started, ["Idle"]);
        assert_eq!(app.w.id, FIRST);
        assert_eq!(app.script.owner_file, Some(77), "the job was window 2's");
    }

    /// A record of two, the first current with a draft, in window 1 of
    /// two.
    fn a_dirty_window_of_two() -> OpenMakerApp {
        let mut app = OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()));
        let mut session = Session::new(
            Target {
                host: "host".into(),
                file: "Tasks.fmp12".into(),
                local: None,
            },
            DEFAULT_PAGE_SIZE,
        );
        let key = session.select_layout(1);
        let record = |id: i64, name: &str| om_data::Record {
            id,
            values: vec![Some(name.into())],
        };
        let page = om_data::RecordPage {
            versions: Default::default(),
            fields: vec![om_data::Field {
                name: "Name".into(),
                kind: om_data::FieldKind::Text,
            }],
            records: vec![record(1, "original"), record(2, "second")],
            total: 2,
        };
        session.accept_page(key, Ok(page)).unwrap();
        app.w.session = Some(session);
        app.w.record_capabilities.create = true;
        app.add_window(2);
        app.w
            .document
            .put_draft(1, 1, "Name", "original".into(), "keep".into());
        app
    }

    /// A find that replaces the found set with the same counts is another
    /// context for the window's calculation reads (#987): the reads asked
    /// for the found set before it stop, as after any other find.
    #[test]
    fn a_find_keeping_the_counts_stops_the_reads_before_it() {
        let mut app = a_dirty_window_of_two();
        let find = |app: &mut OpenMakerApp| {
            let state = app.window_state();
            app.apply_window(
                &egui::Context::default(),
                WindowUpdate {
                    file: app.w.file_id,
                    state,
                    data_changed: true,
                    refreshed: false,
                    objects: Vec::new(),
                    scroll: Vec::new(),
                    fronted: Vec::new(),
                    originals: Default::default(),
                    found_set: Some(Some(om_data::found::FoundSet {
                        found: 2,
                        total: 5,
                        sorted: false,
                        partial: true,
                    })),
                    background: false,
                },
            );
        };
        find(&mut app);
        let context = app.w.read_context();
        let reads = app.w.calcs.reads_for(context);
        find(&mut app);
        let after = app.w.read_context();
        app.w.calcs.reads_for(after);
        assert_ne!(after, context, "another found set, the same counts");
        assert!(reads.cancelled(), "the reads for the one before stop");
        // Not only through the page the find reloads: the found set's
        // revision alone is another context.
        let reads = app.w.calcs.reads_for(after);
        app.w.found_set_revision = app.w.found_set_revision.wrapping_add(1);
        app.w.calcs.reads_for(app.w.read_context());
        assert!(reads.cancelled(), "the revision alone stops the reads");
    }

    /// Window 1 paused, with Allow User Abort on, and "typed" in window
    /// `typed_in`'s field, whose record the host has not locked yet (a
    /// fresh keystroke): the app, its requests, and the preparation's.
    fn typed_during_a_pause(
        ctx: &egui::Context,
        typed_in: u32,
    ) -> (
        OpenMakerApp,
        std::sync::mpsc::Receiver<crate::worker::Job>,
        u64,
        om_data::RecordEditRequest,
    ) {
        let mut app = crate::app::tests::two_record_windows();
        let (worker, jobs) = crate::worker::Worker::capture_jobs();
        app.worker = worker;
        app.with_window(typed_in, |app| {
            let doc = &mut app.w.document;
            doc.capabilities.prepare_edit = true;
            doc.set_field(app.w.session.as_ref().unwrap(), "Name", "typed".into())
                .unwrap();
            doc.forget_edit_preparations(1, 1);
            app.prepare_record_edits(ctx, true);
        });
        let Request::PrepareRecordEdit(token, request) = jobs.try_recv().unwrap().request else {
            panic!("expected a preparation request");
        };
        app.script.running = true;
        app.script.paused = Some(PausedScript {
            owner: 1,
            seconds: Some(1.0),
            allow_abort: true,
            skips_auto_entry: None,
        });
        (app, jobs, token, request)
    }

    /// An answer to the pause sent: its prompt, kind, and the window
    /// state it carries, by its window and typed "Name".
    type SentAnswer = (u64, &'static str, Option<(u32, Option<String>)>);

    fn sent_answers(jobs: &std::sync::mpsc::Receiver<crate::worker::Job>) -> Vec<SentAnswer> {
        jobs.try_iter()
            .filter_map(|job| {
                let Request::Answer { prompt, answer } = job.request else {
                    return None;
                };
                let (kind, state) = match answer {
                    Answer::Resume(state, _) => ("Resume", Some(state)),
                    Answer::PauseWindow(state, _) => ("PauseWindow", state),
                    Answer::CancelPause(state) => ("CancelPause", state),
                    _ => return None,
                };
                let state = state.map(|s| (s.id, s.drafts.get("Name").cloned().flatten()));
                Some((prompt, kind, state))
            })
            .collect()
    }

    fn prepared(
        token: u64,
        request: om_data::RecordEditRequest,
        result: Result<om_data::EditPreparation, om_data::DataError>,
    ) -> crate::worker::Reply {
        crate::worker::Reply::RecordEditPrepared(token, request, result)
    }

    /// Deliver the worker's timeout and a keystroke in the same frame,
    /// without relying on the duration of a frame or on a real timer.
    #[test]
    fn a_pause_timeout_takes_the_frames_typing() {
        use crate::worker::{Reply, Response, Worker};
        let ctx = egui::Context::default();
        let mut app = crate::app::tests::two_record_windows();
        let (worker, jobs, replies) = Worker::capture_jobs_with_replies();
        app.worker = worker;
        app.w.record_capabilities.update = true;
        app.w.view = ViewMode::Table;
        app.w.document.focus = Some("Name".into());
        app.w.document.select_all = true;
        app.script.running = true;
        app.script.paused = Some(PausedScript {
            owner: 1,
            seconds: Some(1.0),
            allow_abort: true,
        });
        ctx.run_ui(Default::default(), |ui| app.show(ui))
            .drop_without_applying_deltas();
        assert_eq!(app.w.document.active.as_deref(), Some("Name"));
        replies
            .send(Response {
                epoch: app.epoch,
                window: 1,
                reply: Reply::Script(ScriptEvent::RequestPauseWindow { id: 7 }),
            })
            .unwrap();
        let input = egui::RawInput {
            events: vec![egui::Event::Text("edited".into())],
            ..Default::default()
        };
        ctx.run_ui(input, |ui| app.show(ui))
            .drop_without_applying_deltas();
        let typed = Some((1, Some("edited".to_owned())));
        assert_eq!(sent_answers(&jobs), [(7, "PauseWindow", typed)]);
    }

    /// Continue, and the worker's request for the window when the timer
    /// runs out, wait for the typed edit's preparation. Sent before it was
    /// granted, they left the typed text out of the window, and the script
    /// went on without it (#2087). Continue ends the pause: the request's
    /// answer, behind it, does not go to answer a later pause.
    #[test]
    fn answers_to_a_pause_wait_for_the_typed_edits_preparation() {
        let ctx = egui::Context::default();
        let (mut app, jobs, token, request) = typed_during_a_pause(&ctx, 1);
        app.answer_pause(&ctx, app.w.id, PauseAnswer::Resume);
        app.answer_pause_window(&ctx, app.w.id, Some(7));
        app.send_pause_answers(&ctx);
        assert!(jobs.try_recv().is_err(), "an answer went before the lock");
        assert!(app.script.busy(), "the window is the script's meanwhile");

        let granted = prepared(token, request, Ok(om_data::EditPreparation::Prepared));
        app.on_reply(&ctx, granted);
        app.send_pause_answers(&ctx);
        let typed = Some((1, Some("typed".to_owned())));
        assert_eq!(sent_answers(&jobs), [(0, "Resume", typed.clone())]);
        assert!(app.script.pause_answers.is_empty());

        // The timer's request alone waits too, and its answer carries the
        // typed text.
        let (mut app, jobs, token, request) = typed_during_a_pause(&ctx, 1);
        app.answer_pause_window(&ctx, app.w.id, Some(7));
        app.send_pause_answers(&ctx);
        assert!(jobs.try_recv().is_err(), "the window went before the lock");
        let granted = prepared(token, request, Ok(om_data::EditPreparation::Prepared));
        app.on_reply(&ctx, granted);
        app.send_pause_answers(&ctx);
        assert_eq!(sent_answers(&jobs), [(7, "PauseWindow", typed)]);
    }

    /// A timer resumes in window 1, but the next step could select
    /// window 2 and commit its edits.
    #[test]
    fn a_pause_timeout_waits_for_another_windows_edit() {
        let ctx = egui::Context::default();
        let (mut app, jobs, token, request) = typed_during_a_pause(&ctx, 2);
        app.answer_pause_window(&ctx, 1, Some(7));
        assert!(jobs.try_recv().is_err(), "an answer went before the lock");

        let reply = prepared(token, request, Ok(om_data::EditPreparation::Prepared));
        app.with_window(2, |app| app.on_reply(&ctx, reply));
        app.send_pause_answers(&ctx);
        let Request::Answer {
            prompt: 7,
            answer: Answer::PauseWindow(Some(current), others),
        } = jobs.try_recv().unwrap().request
        else {
            panic!("expected the timer's answer");
        };
        assert_eq!(current.id, 1);
        assert_eq!(others.len(), 1);
        assert_eq!(others[0].id, 2);
        assert_eq!(others[0].drafts["Name"].as_deref(), Some("typed"));
    }

    /// Esc while Continue waits for the preparation cancels the pause in
    /// its place, with the typed edit: the worker takes the window before
    /// it stops. A stop asked of the worker went first, and the script
    /// ended without the edit.
    #[test]
    fn esc_while_continue_waits_stops_with_the_typed_edit() {
        let ctx = egui::Context::default();
        let (mut app, jobs, token, request) = typed_during_a_pause(&ctx, 1);
        app.answer_pause(&ctx, app.w.id, PauseAnswer::Resume);
        let escape = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        ctx.run_ui(escape, |ui| app.abort_keys(ui.ctx()))
            .drop_without_applying_deltas();
        assert!(!app.worker.abort_asked(), "the stop went before the edit");
        assert!(jobs.try_recv().is_err(), "an answer went before the lock");

        let prepared = prepared(token, request, Ok(om_data::EditPreparation::Prepared));
        app.on_reply(&ctx, prepared);
        app.send_pause_answers(&ctx);
        let typed = Some((1, Some("typed".to_owned())));
        assert_eq!(sent_answers(&jobs), [(0, "CancelPause", typed)]);
    }

    /// A refused lock does not end the pause: the typed text stays to copy
    /// or discard, and the pause comes back so the user can. The timer's
    /// request waits until the text is discarded. Answered at once, the
    /// pause left the text out, and the script's window dropped it.
    #[test]
    fn a_refused_lock_keeps_the_pause_and_the_typed_text() {
        let ctx = egui::Context::default();
        let (mut app, jobs, token, request) = typed_during_a_pause(&ctx, 1);
        app.answer_pause(&ctx, app.w.id, PauseAnswer::Resume);
        let held = om_data::DataError::new("Record is in use by another user (301).");
        app.on_reply(&ctx, prepared(token, request, Err(held)));
        app.send_pause_answers(&ctx);
        assert_eq!(sent_answers(&jobs), []);
        assert!(app.script.paused.is_some() && !app.script.busy());
        assert!(app.w.document.failed_edit(), "the typed text stays");

        app.answer_pause_window(&ctx, app.w.id, Some(7));
        assert_eq!(sent_answers(&jobs), []);
        assert!(app.script.paused.is_some());
        app.apply(&ctx, Action::DiscardEntryCandidates);
        app.send_pause_answers(&ctx);
        assert_eq!(sent_answers(&jobs), [(7, "PauseWindow", Some((1, None)))]);
        assert_eq!(app.script.paused, None);
    }

    /// Continue clicked in another file's window whose connection is lost
    /// before its edit is prepared cancels the pause from the paused
    /// script's window, which stays live: nothing goes on in the lost
    /// window, and its typed text stays there. Its Continue was dropped,
    /// and the script stayed paused with no Continue to click.
    #[test]
    fn continue_from_a_window_that_lost_its_connection_cancels_the_pause() {
        let ctx = egui::Context::default();
        let (mut app, jobs, token, request) = typed_during_a_pause(&ctx, 2);
        app.windows[0].file_id = 9;
        app.window_files.insert(2, 9);
        app.answer_pause(&ctx, 2, PauseAnswer::Resume);
        let lost = om_data::DataError::connection_lost("peer lost");
        app.on_response(
            &ctx,
            crate::worker::Response {
                epoch: app.epoch,
                window: 2,
                reply: prepared(token, request, Err(lost)),
            },
        );
        app.send_pause_answers(&ctx);
        assert!(app.windows[0].connection_lost.is_some());
        assert!(app.w.connection_lost.is_none());
        assert_eq!(sent_answers(&jobs), [(0, "CancelPause", Some((1, None)))]);
        assert!(
            app.windows[0].document.failed_edit(),
            "the typed text stays"
        );
    }

    #[test]
    fn refresh_window_reloads_its_page_and_preserves_other_windows_and_drafts() {
        let mut app = a_dirty_window_of_two();
        app.w
            .document
            .put_draft(1, 1, "Name", "original".into(), String::new());
        app.w.document.active = Some("Name".into());
        let old = app.w.session.as_ref().unwrap().page.as_ref().unwrap().key;
        let other_page = app
            .w
            .session
            .as_ref()
            .unwrap()
            .page
            .as_ref()
            .unwrap()
            .data
            .clone();
        app.with_window(2, |a| {
            let session = a.w.session.as_mut().unwrap();
            let key = session.select_layout(1);
            session.accept_page(key, Ok(other_page)).unwrap();
        });
        let mut state = app.window_state();
        state.selection = Some((2, 3));
        let drafts = state.drafts.clone();
        app.apply_window(
            &egui::Context::default(),
            WindowUpdate {
                file: app.w.file_id,
                state,
                data_changed: false,
                refreshed: true,
                objects: Vec::new(),
                scroll: Vec::new(),
                fronted: Vec::new(),
                originals: [("Name".into(), Some("original".into()))].into(),
                found_set: None,
                background: false,
            },
        );
        assert_eq!(app.window_state().drafts, drafts);
        assert_eq!(app.w.document.active.as_deref(), Some("Name"));
        assert!(app.w.session.as_ref().unwrap().is_loading_records());
        assert!(!app
            .with_window(2, |a| a.w.session.as_ref().unwrap().is_loading_records())
            .unwrap());
        let session = app.w.session.as_mut().unwrap();
        assert!(
            session
                .accept_page(
                    old,
                    Ok(om_data::RecordPage {
                        versions: Default::default(),
                        fields: vec![],
                        records: vec![],
                        total: 0,
                    })
                )
                .unwrap()
                .is_none(),
            "a page in flight before refresh cannot replace the new page"
        );
    }

    #[test]
    fn targeted_handoff_retains_unrelated_repetition_through_script_completion() {
        use crate::calc::{Calculations, Evaluator};
        use om_data::calc::{Locale, Value, ValueType};
        use om_data::host::{CalcData, CalcNeed, CalcSchema, FieldDef, RecordValues, SessionInfo};
        use om_layout::{FieldObject, FieldSpec, Layout, LayoutDef, LayoutObject, ObjectStore};
        use std::sync::Arc;
        const TABLE: u64 = 0x8001;
        const OCCURRENCE: u64 = 0xd00001;
        const LAYOUT_OCCURRENCE: u64 = 1065089;
        let mut app = a_dirty_window_of_two();
        app.w.document.clear_record(1, 1);
        app.w.globals.set("$$Context", 1, Value::text("unchanged"));
        let field = |id, repetition| LayoutObject {
            id,
            object_type: 1,
            field_obj: Some(FieldObject {
                field_spec: Some(FieldSpec {
                    table_key: LAYOUT_OCCURRENCE,
                    field_key: 1,
                    repetition,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let target = field(10, 1);
        let other = field(20, 2);
        app.w.session.as_mut().unwrap().render =
            crate::session::RenderState::Loaded(Box::new(om_data::RenderLayout {
                layout: Layout {
                    id: 1,
                    def: Some(LayoutDef {
                        table_alias_key: LAYOUT_OCCURRENCE,
                        ..Default::default()
                    }),
                    objects: ObjectStore {
                        objects: vec![target.clone(), other.clone()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                field_bindings: Default::default(),
            }));
        let mut schema = CalcSchema::new("Review", Locale::en_us());
        schema.add_table(TABLE, "Jobs");
        schema.add_occurrence(OCCURRENCE, "Jobs", TABLE);
        let mut def = FieldDef::data(1, "Title", ValueType::Text);
        def.repetitions = 2;
        schema.add_field(TABLE, def);
        app.w.calcs = Calculations::default();
        app.w.calcs.set_schema(Some(Arc::new(schema)));
        let data = |generation, rep2: &str| {
            let mut data = CalcData {
                generation: Some(generation),
                ..Default::default()
            };
            let mut values = RecordValues::default();
            values.set(1, 1, Value::text("First"));
            values.set(1, 2, Value::text(rep2));
            data.records.insert((TABLE, 1), Some(Arc::new(values)));
            data
        };
        let needs = [CalcNeed::Record {
            table: TABLE,
            record: 1,
        }];
        app.w
            .calcs
            .accept_data(&needs, Ok(data(1, "Old unrelated repetition")));
        let read = |app: &OpenMakerApp| {
            let eval = Evaluator::new(
                &app.w.calcs,
                app.w.session.as_ref().unwrap(),
                &app.w.document,
                SessionInfo::default(),
                &app.w.globals,
            )
            .unwrap();
            eval.field_value_in_portal(other.id, other.field_spec().unwrap(), 1, None)
                .map(|value| eval.display(&value))
        };
        assert_eq!(read(&app).as_deref(), Some("Old unrelated repetition"));
        app.apply_window(
            &egui::Context::default(),
            WindowUpdate {
                file: app.w.file_id,
                state: app.window_state(),
                data_changed: false,
                refreshed: false,
                objects: vec![crate::scripting::ObjectRefresh {
                    layout: 1,
                    objects: vec![10],
                    repetition: 1,
                    join: None,
                    generation: Some(2),
                }],
                scroll: vec![],
                fronted: Vec::new(),
                originals: Default::default(),
                found_set: None,
                background: false,
            },
        );
        app.w
            .calcs
            .accept_data(&needs, Ok(data(2, "New unrelated repetition")));
        assert_eq!(
            read(&app).as_deref(),
            Some("Old unrelated repetition"),
            "GUI handoff must preserve an unrelated object's warm result"
        );
        let ctx = egui::Context::default();
        app.on_response(
            &ctx,
            crate::worker::Response {
                epoch: app.epoch,
                window: app.w.id,
                reply: crate::worker::Reply::Script(ScriptEvent::Globals {
                    file: app.w.file_id,
                    globals: Box::new(app.w.globals.clone()),
                }),
            },
        );
        app.on_script_event(
            &ctx,
            ScriptEvent::Finished {
                window: Box::new(WindowUpdate {
                    file: app.w.file_id,
                    state: app.window_state(),
                    data_changed: false,
                    refreshed: false,
                    objects: vec![],
                    scroll: vec![],
                    fronted: Vec::new(),
                    originals: Default::default(),
                    found_set: None,
                    background: false,
                }),
                globals: Box::new(app.w.globals.clone()),
                message: None,
            },
        );
        assert_eq!(
            read(&app).as_deref(),
            Some("Old unrelated repetition"),
            "unchanged Globals/Finished snapshots retain selective results"
        );
        let mut changed = app.w.globals.clone();
        changed.set("$$Context", 1, Value::text("changed"));
        app.on_response(
            &ctx,
            crate::worker::Response {
                epoch: app.epoch,
                window: app.w.id,
                reply: crate::worker::Reply::Script(ScriptEvent::Globals {
                    file: app.w.file_id,
                    globals: Box::new(changed),
                }),
            },
        );
        app.w
            .calcs
            .accept_data(&needs, Ok(data(2, "New unrelated repetition")));
        assert_eq!(
            read(&app).as_deref(),
            Some("New unrelated repetition"),
            "a changed variable context still invalidates completed results"
        );
    }

    #[test]
    fn targeted_refresh_keeps_pages_drafts_focus_and_other_windows() {
        let mut app = a_dirty_window_of_two();
        app.w.document.active = Some("Name".into());
        let before = app.window_state();
        let key = app.w.session.as_ref().unwrap().page.as_ref().unwrap().key;
        app.apply_window(
            &egui::Context::default(),
            WindowUpdate {
                file: app.w.file_id,
                state: before.clone(),
                data_changed: false,
                refreshed: false,
                objects: vec![crate::scripting::ObjectRefresh {
                    layout: 1,
                    objects: vec![10],
                    repetition: 0,
                    join: None,
                    generation: Some(1),
                }],
                scroll: vec![],
                fronted: Vec::new(),
                originals: [("Name".into(), Some("original".into()))].into(),
                found_set: None,
                background: false,
            },
        );
        assert_eq!(
            app.w.session.as_ref().unwrap().page.as_ref().unwrap().key,
            key
        );
        assert!(!app.w.session.as_ref().unwrap().is_loading_records());
        assert_eq!(app.window_state().drafts, before.drafts);
        assert_eq!(app.window_state().focus, before.focus);
        assert!(!app
            .with_window(2, |a| a.w.session.as_ref().unwrap().is_loading_records())
            .unwrap());
    }

    #[test]
    fn confirming_a_portal_delete_follows_the_record_not_its_old_number() {
        let mut app = a_dirty_window_of_two();
        let asked = SelectedRow {
            layout: 1,
            parent: 1,
            portal: 5,
            occurrence: 2,
            table: 2,
            record: 3,
            number: 2,
            deletes: true,
        };
        // A different record at the old position cannot take the deletion.
        app.w.document.selected_row = Some(SelectedRow { record: 4, ..asked });
        app.delete_portal_row(asked);
        assert!(app.uncommitted().is_none());

        // The selected record moved while the confirmation was open.
        app.w.document.selected_row = Some(SelectedRow { number: 1, ..asked });
        app.delete_portal_row(asked);
        let edits = &app.uncommitted().unwrap().related;
        assert_eq!(edits.len(), 1);
        assert!(edits[0].deleted);
        assert_eq!(edits[0].record, Some(3));
    }

    #[test]
    fn a_second_script_takes_the_new_portal_row_before_the_editor_lands() {
        use crate::document::{RelatedField, RelatedFocus, RelatedRow};
        use crate::scripting::{PortalIdentity, PortalRow};

        let mut app = a_dirty_window_of_two();
        app.w.document.active = Some("Body".into());
        app.w.document.active_related = Some(RelatedFocus {
            object: 4,
            field: RelatedField {
                layout: 1,
                parent: 1,
                table: 2,
                row: RelatedRow::New {
                    occurrence: 2,
                    id: 8,
                },
                field: 3,
            },
            portal: Some(5),
            occurrence: 2,
            row: Some(3),
            repetition: 1,
        });
        let mut state = app.window_state();
        assert_eq!(
            state.portal.unwrap().identity,
            Some(PortalIdentity::Creation)
        );
        let first = PortalRow {
            row: 1,
            identity: Some(PortalIdentity::Record(7)),
            binding: crate::scripting::PortalBinding::Position,
            ..state.portal.unwrap()
        };
        state.portal = Some(first);
        state.object = first.field;
        state.field_focus = true;
        let update = WindowUpdate {
            file: app.w.file_id,
            state,
            data_changed: false,
            refreshed: false,
            objects: Vec::new(),
            scroll: Vec::new(),
            fronted: Vec::new(),
            originals: Default::default(),
            found_set: None,
            background: false,
        };
        let ctx = egui::Context::default();
        app.apply_window(&ctx, update.clone());
        assert_eq!(app.window_state().portal, Some(first));
        let mut info = om_data::host::SessionInfo::default();
        app.window_get_state(app.w.session.as_ref().unwrap(), None, &mut info);
        assert_eq!(info.active_portal_row_number, Some(1));

        // A user click wins again once the editor has taken focus.
        app.w.document.portal_focus = None;
        assert_eq!(app.window_state().portal.unwrap().row, 3);

        // The worker leaves the field while row 3 still has the keyboard.
        app.start_script_now(&ctx, Start::Script { id: 1 });
        let mut left = update.clone();
        let selected = PortalRow {
            field: None,
            ..first
        };
        left.state.portal = Some(selected);
        left.state.object = None;
        left.state.field_focus = false;
        app.apply_window(&ctx, left.clone());
        assert_eq!(app.window_state().portal, Some(selected));
        let mut info = om_data::host::SessionInfo::default();
        app.window_get_state(app.w.session.as_ref().unwrap(), None, &mut info);
        assert_eq!(info.active_portal_row_number, Some(1));
        assert!(info.active_field_name.is_empty());

        // Leaving the portal itself clears the row too.
        left.state.portal = None;
        let finish = |app: &mut OpenMakerApp| {
            app.on_script_event(
                &ctx,
                ScriptEvent::Finished {
                    window: Box::new(left.clone()),
                    globals: Box::default(),
                    message: None,
                },
            );
        };
        finish(&mut app);
        let queued = app.window_state();
        assert_eq!(queued.portal, None);
        assert_eq!(queued.numeric_focus, None);
        assert_eq!(queued.focus, None);
        let mut info = om_data::host::SessionInfo::default();
        app.window_get_state(app.w.session.as_ref().unwrap(), None, &mut info);
        assert_eq!(info.active_portal_row_number, Some(0));
        assert!(info.active_field_name.is_empty());

        // An exit trigger still borrows the field that was just left.
        let editor = app.w.document.active_related;
        app.as_active(editor, "Body", |app| {
            assert_eq!(app.window_state().portal.unwrap().row, 3);
            false
        });
        assert_eq!(app.window_state().portal, None);
        app.w.document.end_frame();
        app.w.document.active_related = editor;
        assert_eq!(app.window_state().portal.unwrap().row, 3);

        // A click outside the portal also supersedes a remembered row.
        app.apply_window(&ctx, update.clone());
        app.w.document.portal_focus = None;
        app.w.document.active_related = None;
        app.w.document.active = Some("Name".into());
        let outside = app.window_state();
        assert_eq!(outside.focus.as_deref(), Some("Name"));
        assert_eq!(outside.portal, None);
        app.focus_changed(
            &egui::Context::default(),
            None,
            Some(("Name".into(), None)),
            false,
            None,
        );
        app.w.document.active = None;
        assert_eq!(app.window_state().portal, None);

        // An exit script on row 3 or a local field commits after the user
        // entered row 5. Its queued enter trigger needs the new editor.
        let mut entered = editor.unwrap();
        entered.row = Some(5);
        entered.field.row = RelatedRow::Record(12);
        for (left, name) in [(editor, "Body"), (None, "Name")] {
            app.w.document.active = Some("Body".into());
            app.w.document.active_related = Some(entered);
            app.as_active(left, name, |app| {
                app.start_script_now(&ctx, Start::Script { id: 2 });
                true
            });
            app.w.document.hold_related_focus();
            finish(&mut app);
            let next = app.window_state();
            assert_eq!(next.portal.map(|p| p.row), Some(5));
            assert_eq!(
                next.portal.unwrap().identity,
                Some(PortalIdentity::Record(12))
            );
            assert_eq!(next.numeric_focus, Some((4, 1)));
        }

        // A field can take the keyboard during the script itself. The
        // final Commit must still leave that row before the next frame.
        app.w.document.active = None;
        app.w.document.active_related = None;
        app.start_script_now(&ctx, Start::Script { id: 3 });
        app.apply_window(&ctx, update);
        entered.row = Some(1);
        entered.field.row = RelatedRow::Record(7);
        app.w.document.active_related = Some(entered);
        app.w.document.active = Some("Body".into());
        app.w.document.portal_focus = None;
        finish(&mut app);
        assert_eq!(app.window_state().portal, None);
        assert_eq!(app.window_state().numeric_focus, None);

        // A script enters the layout's own Name field from a portal field,
        // from no field or from another local field (#1527). The next
        // script starts in Name before its editor draws, as after.
        let mut to_name = left.clone();
        to_name.state.focus = Some("Name".into());
        to_name.state.object = Some(9);
        to_name.state.field_focus = true;
        let finish_with = |app: &mut OpenMakerApp, update: &WindowUpdate| {
            app.start_script_now(&ctx, Start::Script { id: 4 });
            app.on_script_event(
                &ctx,
                ScriptEvent::Finished {
                    window: Box::new(update.clone()),
                    globals: Box::default(),
                    message: None,
                },
            );
        };
        let read = |app: &OpenMakerApp| {
            let state = app.window_state();
            let mut info = om_data::host::SessionInfo::default();
            app.window_get_state(app.w.session.as_ref().unwrap(), None, &mut info);
            let row = info.active_portal_row_number;
            let focus = (state.focus, state.numeric_focus, info.active_field_name);
            (focus, state.portal, row)
        };
        let in_name = ((Some("Name".into()), None, "Name".into()), None, Some(0));
        for (related, active) in [(Some(entered), "Body"), (None, ""), (None, "Code")] {
            app.w.document.active = Some(active.to_owned()).filter(|a| !a.is_empty());
            app.w.document.active_related = related;
            finish_with(&mut app, &to_name);
            assert_eq!(read(&app), in_name, "from {active:?}");
            // The frame releases the old editor, and Name's takes the focus.
            app.w.document.leave_exited_editor(&ctx);
            app.w.document.end_frame();
            app.w.document.focus = None;
            app.w.document.active = Some("Name".into());
            app.w.document.active_object = Some(9);
            assert_eq!(read(&app), in_name, "from {active:?}, redrawn");
        }

        // From Name the script selects just a portal row. Before and after
        // the frame that releases Name's editor, the next script has that
        // row and no field.
        let mut to_row = left.clone();
        to_row.state.portal = Some(selected);
        let on_row = ((None, None, String::new()), Some(selected), Some(1));
        finish_with(&mut app, &to_row);
        assert_eq!(read(&app), on_row);
        app.w.document.leave_exited_editor(&ctx);
        app.w.document.end_frame();
        assert_eq!(app.w.document.active, None);
        assert_eq!(read(&app), on_row, "redrawn");

        // The script made a record, which no page shows yet, and typed
        // into the field it asked for: that typing still counts, so the
        // next script's step leaving the field validates it. A Set Field
        // into it is not typing.
        let mut made = to_name.clone();
        made.data_changed = true;
        made.state.index = 2;
        made.state.record = Some(3);
        made.state.typing = Some("Name".into());
        made.state.drafts = [("Name".to_owned(), Some("abc".to_owned()))].into();
        made.state.uncommitted.new = true;
        finish_with(&mut app, &made);
        assert!(app.w.session.as_ref().unwrap().current_record().is_none());
        assert_eq!(app.window_state().typing.as_deref(), Some("Name"));
        made.state.typing = None;
        finish_with(&mut app, &made);
        assert_eq!(app.window_state().typing, None);
    }

    #[test]
    fn a_script_field_focus_reselects_an_instance_even_when_the_name_is_unchanged() {
        for scripted in [false, true] {
            let mut app = a_dirty_window_of_two();
            app.w.document.active = Some("Name".into());
            app.w.document.focus = None;
            let mut state = app.window_state();
            assert!(
                !state.field_focus,
                "UI snapshots represent the actual clicked object"
            );
            app.w.document.focus_first = scripted;
            state.field_focus = scripted;
            app.apply_window(
                &egui::Context::default(),
                WindowUpdate {
                    file: app.w.file_id,
                    state,
                    data_changed: false,
                    refreshed: false,
                    objects: Vec::new(),
                    scroll: Vec::new(),
                    fronted: Vec::new(),
                    originals: Default::default(),
                    found_set: None,
                    background: false,
                },
            );
            assert!(
                !app.w.document.focus_first,
                "an explicit focus request must take priority over a pending default first field"
            );
            assert_eq!(app.w.document.focus.as_deref(), scripted.then_some("Name"),
                "new scripted focus must be painted, while an unchanged captured focus stays on its object");
        }
    }

    #[test]
    fn a_button_held_for_field_exit_requires_its_original_document_context() {
        for change in [
            "none",
            "epoch",
            "window",
            "layout",
            "record",
            "closed",
            "mode",
            "view",
            "order",
            "worker",
            "worker-empty",
        ] {
            let mut app = a_dirty_window_of_two();
            let origin = app.w.id;
            let visible = app.w.show_toolbar;
            // The record the worker says the trigger's script left current:
            // another than the page still shows (#1073).
            let shown = app
                .w
                .session
                .as_ref()
                .and_then(|s| s.current_record())
                .map(|(_, r)| r.id);
            // Or none at all: the script left an empty found set.
            let worker = match change {
                "worker" => Some(Some(shown.unwrap_or_default() + 1)),
                "worker-empty" => Some(None),
                _ => None,
            };
            let after = ButtonAfterExit::capture(&app, Action::ToggleToolbar);
            let owner = app.key_owner();
            match change {
                "epoch" => app.epoch += 1,
                "mode" => app.w.mode = Mode::Find,
                "view" => app.w.view = ViewMode::List,
                "order" => {
                    let state = app.window_state();
                    app.apply_window(
                        &egui::Context::default(),
                        WindowUpdate {
                            file: app.w.file_id,
                            state,
                            data_changed: true,
                            refreshed: false,
                            objects: Vec::new(),
                            scroll: Vec::new(),
                            fronted: Vec::new(),
                            originals: Default::default(),
                            found_set: Some(Some(om_data::found::FoundSet {
                                found: 2,
                                total: 2,
                                sorted: true,
                                partial: false,
                            })),
                            background: false,
                        },
                    );
                    assert!(app.w.session.as_ref().unwrap().is_loading_records());
                }
                "window" => {
                    app.bring_to_front(2);
                }
                "layout" => app.w.session.as_mut().unwrap().layout = Some(2),
                "record" => app.w.session.as_mut().unwrap().current = 1,
                "closed" => app.w.session = None,
                _ => {}
            }
            app.resume_held(
                &egui::Context::default(),
                origin,
                Held::Exit(
                    ("Name".into(), None),
                    true,
                    3,
                    Some(Box::new(after)),
                    owner,
                    Default::default(),
                ),
                true,
                worker,
            );
            let expected = if change == "none" { !visible } else { visible };
            assert_eq!(
                app.with_window(origin, |a| a.w.show_toolbar),
                Some(expected),
                "{change}"
            );
            if change == "window" {
                assert_eq!(app.w.id, 2);
                assert_eq!(
                    app.w.show_toolbar, visible,
                    "the other window takes no click"
                );
            }
        }
    }

    #[test]
    fn a_held_list_button_checks_the_clicked_record_after_a_page_refresh() {
        let mut app = a_dirty_window_of_two();
        let page = |second, third| om_data::RecordPage {
            versions: Default::default(),
            fields: vec![om_data::Field {
                name: "Name".into(),
                kind: om_data::FieldKind::Text,
            }],
            records: [1, second, third]
                .into_iter()
                .map(|id| om_data::Record {
                    id,
                    values: vec![Some(id.to_string())],
                })
                .collect(),
            total: 3,
        };
        let session = app.w.session.as_mut().unwrap();
        let key = session.refresh().unwrap();
        session.accept_page(key, Ok(page(22, 33))).unwrap();
        let after = ButtonAfterExit::capture(
            &app,
            Action::RunButton {
                object_id: 7,
                record_index: 1,
                portal: None,
            },
        );
        assert!(after.is_current(&app));
        let session = app.w.session.as_mut().unwrap();
        let key = session.refresh().unwrap();
        session.accept_page(key, Ok(page(33, 22))).unwrap();
        assert_eq!(
            app.w
                .session
                .as_ref()
                .unwrap()
                .current_record()
                .unwrap()
                .1
                .id,
            1
        );
        assert!(
            !after.is_current(&app),
            "the target row changed while the current record did not"
        );
    }

    /// An edit published by this script on the same record is its own.
    /// Revert must clear it even though the script started on another row.
    #[test]
    fn a_reverted_script_edit_does_not_take_the_place_of_an_omitted_edit() {
        let mut app = crate::app::tests::two_record_windows();
        let ctx = egui::Context::default();
        let mut open = Uncommitted::default();
        open.cells.insert(1, Some("original".into()));
        app.w.uncommitted = Some((1, 17, open));
        let mut window = crate::scripting::window::Window::default();
        window.adopt(app.window_state());
        assert_eq!(window.state.record, Some(1));
        window.state.record = Some(17);
        window
            .state
            .uncommitted
            .cells
            .insert(1, Some("later".into()));
        window.touch();
        app.apply_window(&ctx, window.take_update(false).unwrap());
        assert_eq!(
            app.w.uncommitted.as_ref().unwrap().2.cells[&1].as_deref(),
            Some("later")
        );
        window
            .revert(&mut om_data::mock::MockProvider::new())
            .unwrap();
        app.apply_window(&ctx, window.take_update(true).unwrap());
        assert!(app.w.uncommitted.is_none());
    }

    /// A script can finish after changing layouts but before the desktop
    /// has the new page. Quit must save the script's record unless the user
    /// has requested Revert while the layout is loading.
    #[test]
    fn quit_saves_the_script_edit_while_its_page_is_loading() {
        use Action::{CloseWindow, Quit, RevertRecord};
        let ctx = egui::Context::default();
        let loading = || {
            let mut app = crate::app::tests::two_record_windows();
            app.w.session.as_mut().unwrap().select_layout(3);
            let mut open = Uncommitted::default();
            open.cells.insert(1, Some("edited".into()));
            app.w.uncommitted = Some((3, 17, open));
            app
        };
        let loaded = |app: &mut OpenMakerApp| {
            app.on_reply(
                &ctx,
                crate::worker::Reply::RenderLayout {
                    layout_id: app.w.session.as_ref().unwrap().layout.unwrap(),
                    result: Box::new(Ok(None)),
                },
            );
        };
        for (actions, expected) in [
            (vec![Quit], "Commit"),
            (vec![RevertRecord, Quit], "Revert"),
            (vec![Quit, RevertRecord], "Revert"),
            (vec![Quit, CloseWindow], "Commit"),
        ] {
            let mut app = loading();
            for action in actions {
                app.apply(&ctx, action);
            }
            assert_eq!(app.close_waits(), expected == "Commit");
            assert!(app.script.saving_record.is_none());
            loaded(&mut app);
            assert_eq!(app.script.started, [expected]);
            assert_eq!(app.script.saving_record, Some((3, 17)));
            assert_eq!(app.window_ids(), [FIRST, 2]);
            if expected == "Revert" {
                assert!(app.closing.is_none());
                assert!(app.w.deferred_action.is_none());
            }
        }

        // A different record can arrive while closing waits for the
        // layout or a trigger. A repeated close must still protect 17.
        for waiting in ["layout", "close trigger", "commit trigger", "repeat close"] {
            let mut app = loading();
            let repeat = waiting == "repeat close";
            app.apply(&ctx, if repeat { CloseWindow } else { Quit });
            let held = matches!(waiting, "close trigger" | "commit trigger").then(|| {
                let close = app.w.after_layout.take().unwrap().2;
                loaded(&mut app);
                if waiting == "commit trigger" {
                    app.w.deferred_action = Some(close);
                    app.scoped_close_action(Action::CommitRecord)
                } else {
                    close
                }
            });
            let session = app.w.session.as_mut().unwrap();
            session.layouts.push(om_data::LayoutInfo {
                id: 3,
                name: "Invoices".into(),
            });
            let key = session.refresh().unwrap();
            let page = om_data::RecordPage {
                versions: Default::default(),
                fields: vec![],
                records: [18, 17]
                    .map(|id| om_data::Record { id, values: vec![] })
                    .into(),
                total: 2,
            };
            session.accept_page(key, Ok(page)).unwrap();
            if repeat {
                app.apply(&ctx, CloseWindow);
            } else if let Some(action) = held {
                app.resume_held(&ctx, FIRST, Held::Action(action, 1), true, None);
            } else {
                loaded(&mut app);
            }
            assert_eq!(app.window_ids(), [FIRST, 2]);
            assert!(app.closing.is_none());
            assert!(app.w.deferred_action.is_none());
            let message = app.error().unwrap();
            assert!(
                message.contains("17")
                    && message.contains("Invoices")
                    && message.contains(&app.window_title()),
                "{waiting}: {message}"
            );
            assert!(app.script_edits().is_none());
            app.error = None;
            if waiting == "layout" {
                // Even a script that changes nothing sends its window
                // back. Its empty reply must leave 17's edits alone.
                let related = crate::document::RelatedField {
                    layout: 3,
                    parent: 17,
                    table: 2,
                    row: RelatedRow::Record(8),
                    field: 1,
                };
                app.w
                    .document
                    .put_related_edit(related, 2, None, "old", "typed");
                let mut window = crate::scripting::window::Window::default();
                window.adopt(app.window_state());
                let update = window.take_update(true).unwrap();
                assert_eq!(update.state.record, Some(18));
                assert!(update.state.uncommitted.is_empty());
                app.script.running = true;
                app.on_script_event(
                    &ctx,
                    ScriptEvent::Finished {
                        window: Box::new(update),
                        globals: Box::default(),
                        message: None,
                    },
                );
                let (layout, record, edit) = app.w.uncommitted.as_ref().unwrap();
                assert_eq!((*layout, *record), (3, 17));
                assert_eq!(edit.cells[&1].as_deref(), Some("edited"));
                assert_eq!(app.w.document.related_edits(3, 17)[0].value, "typed");
            }
            app.apply(&ctx, Quit);
            assert_eq!(app.window_ids(), [FIRST, 2]);
            assert!(app.error().is_some_and(|s| s.contains("17")));
            assert!(app.closing.is_none());
            assert!(app.script.started.is_empty());
            app.error = None;
            app.apply(&ctx, Action::GoToRecord(1));
            if repeat {
                // Going back before the layout arrives must not revive
                // the Close Window that the alert stopped.
                loaded(&mut app);
                assert!(app.script.started.is_empty());
                assert_eq!(app.window_ids(), [FIRST, 2]);
            }
            assert_eq!(
                app.script_edits().unwrap().1.cells[&1].as_deref(),
                Some("edited")
            );
            app.apply(&ctx, Quit);
            assert_eq!(app.script.saving_record, Some((3, 17)));
        }

        // Quit starts saving the other window before this layout arrives.
        // If that save prevents Revert, Quit must stop too.
        let mut app = loading();
        app.apply(&ctx, RevertRecord);
        assert!(app.bring_to_front(2));
        loaded(&mut app);
        let mut open = Uncommitted::default();
        open.cells.insert(1, Some("other".into()));
        app.w.uncommitted = Some((1, 1, open));
        app.apply(&ctx, Quit);
        assert_eq!(app.script.saving_record, Some((1, 1)));
        assert!(app.closing.is_some());
        app.with_window(FIRST, loaded).unwrap();
        assert!(app.closing.is_none());
        assert_eq!(app.script.started, ["Commit"]);

        // A close trigger may ask to quit before or after this reply,
        // including when only the other file was closing at first.
        for (quit, exit_first) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut app = loading();
            app.apply(&ctx, RevertRecord);
            assert!(app.bring_to_front(2));
            loaded(&mut app);
            if !quit {
                app.w.file_id = 2;
            }
            app.closing = Some(app.closing_front(quit));
            let close = app.scoped_close_action(CloseWindow);
            app.script.held.insert(7, (2, Held::Action(close, 1)));
            app.script.running = true;
            if exit_first {
                app.on_script_event(&ctx, ScriptEvent::Quit);
            }
            app.with_window(FIRST, loaded).unwrap();
            if !exit_first {
                app.on_script_event(&ctx, ScriptEvent::Quit);
            }
            app.script.running = false;
            app.close_or_quit_after_script(&ctx);
            assert!(
                app.script.started.is_empty(),
                "Quit: {quit}, Exit first: {exit_first}"
            );
            assert_eq!(app.window_ids(), [2, FIRST]);
            assert!(app.windows[0].uncommitted.is_some());
            assert!(app.closing.is_none());
        }

        // Another file's OnWindowClose runs Close File. Revert stops
        // Quit, but leaves a separate File > Close alone. Neither order
        // of the layout reply and Close File should run the trigger twice.
        for (quit, close_first) in [(true, true), (true, false), (false, false)] {
            let mut app = loading();
            app.apply(&ctx, RevertRecord);
            assert!(app.bring_to_front(2));
            loaded(&mut app);
            app.w.file_id = 2;
            let mut schema =
                om_data::host::CalcSchema::new("Other", om_data::calc::Locale::en_us());
            schema.file_options = Some(om_data::meta::FileOptions {
                window_close: Some(79),
                ..Default::default()
            });
            app.w.calcs.set_schema(Some(std::sync::Arc::new(schema)));
            app.apply(&ctx, if quit { Quit } else { Action::CloseFile });
            assert_eq!(app.script.started, ["WindowClose 79"]);
            let token = *app.script.held.keys().next().unwrap();
            if close_first {
                app.on_script_event(&ctx, ScriptEvent::CloseFile);
            }
            app.with_window(FIRST, loaded).unwrap();
            if !close_first {
                app.on_script_event(&ctx, ScriptEvent::CloseFile);
            }
            app.on_script_event(
                &ctx,
                ScriptEvent::Action {
                    token,
                    proceed: false,
                    record: None,
                },
            );
            let mut window = crate::scripting::window::Window::default();
            window.adopt(app.window_state());
            app.on_script_event(
                &ctx,
                ScriptEvent::Finished {
                    window: Box::new(window.take_update(true).unwrap()),
                    globals: Box::default(),
                    message: None,
                },
            );
            if quit {
                assert_eq!(app.script.started, ["WindowClose 79"]);
                assert_eq!(app.window_ids(), [2, FIRST]);
            } else {
                assert_eq!(app.window_ids(), [FIRST]);
            }
            assert!(app.closing.is_none());
            let original = app.docs().find(|doc| doc.id == FIRST).unwrap();
            let (layout, record, edit) = original.uncommitted.as_ref().unwrap();
            assert_eq!((*layout, *record), (3, 17));
            assert_eq!(edit.cells[&1].as_deref(), Some("edited"));
        }

        // A quiet close can already be waiting for OnRecordCommit.
        for quiet in [true, false] {
            let mut app = loading();
            let mut close = app.closing_front(true);
            close.quiet = true;
            app.closing = Some(close);
            app.close_window(&ctx);
            if quiet {
                app.close_window(&ctx);
            } else {
                app.apply(&ctx, CloseWindow);
            }
            loaded(&mut app);
            assert_eq!(app.script.started, ["Commit"], "quiet: {quiet}");
        }
    }

    #[test]
    fn discarding_an_unreachable_edit_requires_confirmation_for_that_edit() {
        let ctx = egui::Context::default();
        let mut app = crate::app::tests::two_record_windows();
        let mut open = Uncommitted::default();
        open.cells.insert(1, Some("pending".into()));
        app.w.uncommitted = Some((1, 17, open));
        app.w
            .document
            .put_draft(1, 1, "Name", "Ada".into(), "keep".into());
        app.w
            .document
            .put_draft(1, 17, "Name", "old".into(), "pending".into());

        let confirm = |app: &mut OpenMakerApp| {
            let target = app.script.discard_offer.as_ref().unwrap().0;
            app.apply(&ctx, Action::DiscardHiddenEdit(target));
        };
        app.apply(&ctx, Action::CloseWindow);
        app.apply(&ctx, Action::DismissAlert);
        assert_eq!(app.w.uncommitted.as_ref().unwrap().1, 17);

        // A different edit on the same record superseded the offer.
        app.apply(&ctx, Action::CloseWindow);
        app.w.script_edit_revision += 1;
        confirm(&mut app);
        assert!(app.script.started.is_empty());
        assert_eq!(app.w.uncommitted.as_ref().unwrap().1, 17);
        app.apply(&ctx, Action::DismissAlert);

        app.apply(&ctx, Action::CloseWindow);
        confirm(&mut app);
        assert!(app.w.document.pending && app.w.uncommitted.is_some());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.script.running {
            assert!(Instant::now() < deadline, "discard did not finish");
            app.poll_worker(&ctx);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!app.w.document.pending && app.w.uncommitted.is_none());
        let drafts = app.w.document.drafts();
        assert!(!drafts.contains_key(&(1, 17)));
        assert_eq!(drafts[&(1, 1)][0].value, "keep");
        assert_eq!(app.window_ids(), [1, 2]);
        assert!(app.closing.is_none());
    }

    #[test]
    fn closing_a_peer_checks_the_record_edit_in_its_hidden_window() {
        let ctx = egui::Context::default();
        let mut app = crate::app::tests::two_record_windows();
        let (worker, jobs) = crate::worker::Worker::capture_jobs();
        app.worker = worker;
        let peer = &mut app.windows[0];
        peer.file_id = 22;
        peer.hidden = true;
        peer.title = Some("Invoices".into());
        let mut open = Uncommitted::default();
        open.cells.insert(1, Some("original".into()));
        peer.uncommitted = Some((1, 2, open));
        let check = |app: &mut OpenMakerApp, edits| {
            app.on_script_event(
                &ctx,
                ScriptEvent::CheckCloseFile {
                    id: 5,
                    file: 22,
                    edits,
                },
            );
            let Request::Answer {
                prompt: 5,
                answer: Answer::CloseFile(result),
            } = jobs.try_recv().unwrap().request
            else {
                panic!("expected the Close File answer");
            };
            result
        };
        let reason = check(&mut app, CloseFileEdits::new()).unwrap_err();
        assert!(reason.contains("Invoices") && reason.contains("record ID 2"));
        assert_eq!(app.script.closing_peer, None);
        assert_eq!(app.w.id, FIRST);
        let edit = app.windows[0].uncommitted.as_ref().unwrap();
        assert_eq!(edit.2.cells[&1].as_deref(), Some("original"));

        let matching = CloseFileEdits::from([((2, 1, 2), HashMap::new())]);
        assert!(check(&mut app, matching.clone()).is_err());
        // The user returns to record 2 before the worker picks up its edit.
        let session = app.windows[0].session.as_mut().unwrap();
        session.current = 1;
        assert!(check(&mut app, CloseFileEdits::new()).is_err());
        assert!(check(
            &mut app,
            CloseFileEdits::from([((FIRST, 1, 2), HashMap::new())])
        )
        .is_err());

        // The worker has the script's value but not what the user typed over it.
        for value in ["typed", "Cy"] {
            let peer = &mut app.windows[0];
            peer.document
                .put_draft(1, 2, "Name", "Cy".into(), "original".into());
            peer.document
                .set_field(peer.session.as_ref().unwrap(), "Name", value.into())
                .unwrap();
            let reason = check(&mut app, matching.clone()).unwrap_err();
            assert!(reason.contains("Show Window"));
        }
        let peer = &mut app.windows[0];
        peer.document
            .put_draft(1, 2, "Name", "Cy".into(), "original".into());
        check(&mut app, matching.clone()).unwrap();
        app.script.closing_peer = None;

        // The worker may have entered a portal value itself. Only the
        // same entry can close, even after a redraw updates the UI draft.
        let field = crate::document::RelatedField {
            layout: 1,
            parent: 2,
            table: 2,
            row: RelatedRow::Record(8),
            field: 1,
        };
        let enter = |app: &mut OpenMakerApp, value| {
            app.with_window(2, |app| {
                app.w
                    .document
                    .put_related_edit(field, 2, None, "old", value);
                app.sync_related_edits();
                app.w.uncommitted.as_ref().unwrap().2.related_input()
            })
            .unwrap()
        };
        let original = enter(&mut app, "inserted");
        assert!(check(&mut app, matching).is_err());
        let worker = CloseFileEdits::from([((2, 1, 2), original)]);
        enter(&mut app, "later");
        assert!(check(&mut app, worker.clone()).is_err());
        enter(&mut app, "inserted");
        check(&mut app, worker).unwrap();
        assert_eq!(app.script.closing_peer, Some(22));
    }

    /// A script's Close File closes the file once the script has ended,
    /// when the worker has sent every window's last state: the script
    /// stays busy until then, and a Quit chosen meanwhile, or the script's
    /// own Exit Application, quits after the close.
    #[test]
    fn a_script_close_file_waits_for_the_script_and_quits_after() {
        for exit_application in [false, true] {
            let ctx = egui::Context::default();
            let mut app = crate::app::tests::two_record_windows();
            app.windows[0].file_id = app.w.file_id;
            app.script.running = true;
            app.on_script_event(&ctx, ScriptEvent::CloseFile);
            if exit_application {
                app.on_script_event(&ctx, ScriptEvent::Quit);
            } else {
                app.apply(&ctx, Action::Quit);
            }
            assert_eq!(app.window_ids(), [FIRST, 2], "{exit_application}");
            assert!(app.script.busy(), "{exit_application}");
            let update = WindowUpdate {
                file: 0,
                state: app.window_state(),
                data_changed: false,
                refreshed: false,
                objects: Vec::new(),
                scroll: Vec::new(),
                fronted: Vec::new(),
                originals: Default::default(),
                found_set: None,
                background: false,
            };
            app.on_script_event(
                &ctx,
                ScriptEvent::Finished {
                    window: Box::new(update),
                    globals: Box::default(),
                    message: None,
                },
            );
            assert!(
                app.docs().all(|doc| doc.session.is_none()),
                "{exit_application}"
            );
            assert!(
                app.quit_ready || app.quit_waiting.is_some(),
                "{exit_application}"
            );
        }
    }

    /// No Finished event follows a disconnected reply channel. Don't
    /// continue the old Quit or leave a new one waiting for its script.
    #[test]
    fn quit_after_the_worker_stops_during_a_script() {
        let ctx = egui::Context::default();
        for saving in [true, false] {
            let mut app = crate::app::tests::two_record_windows();
            let (worker, jobs, replies) = crate::worker::Worker::capture_jobs_with_replies();
            app.worker = worker;
            app.w.session.as_mut().unwrap().render = RenderState::Unavailable;
            app.windows[0].session.as_mut().unwrap().render = RenderState::Unavailable;
            if saving {
                let mut edit = Uncommitted::default();
                edit.cells.insert(1, Some("keep".into()));
                app.w.uncommitted = Some((1, 1, edit));
            } else {
                let mut schema =
                    om_data::host::CalcSchema::new("Tasks", om_data::calc::Locale::en_us());
                schema.file_options = Some(om_data::meta::FileOptions {
                    window_close: Some(7),
                    ..Default::default()
                });
                app.w.calcs.set_schema(Some(std::sync::Arc::new(schema)));
            }
            app.apply(&ctx, Action::Quit);
            assert!(app.script.busy() && app.close_waits());
            assert_eq!(app.w.document.pending, saving);
            drop(jobs);
            drop(replies);
            app.poll_worker(&ctx);
            assert_eq!(app.window_ids(), [FIRST, 2]);
            assert!(!app.close_waits() && app.closing.is_none());
            assert!(app.w.deferred_action.is_none());
            assert!(app.lifecycle_blocked_by_alert());
            assert_eq!(app.error, Some(crate::worker::stopped_error().message));

            app.error = None;
            app.apply(&ctx, Action::Quit);
            if saving {
                assert_eq!(app.window_ids(), [FIRST, 2]);
                assert_eq!(
                    app.script_edits().unwrap().1.cells[&1].as_deref(),
                    Some("keep")
                );
                assert_eq!(app.error, Some(crate::worker::stopped_error().message));
                assert!(!app.close_waits() && app.closing.is_none());
            } else {
                assert!(!app.is_open() && app.quit_ready);
            }
        }
    }

    #[test]
    fn refusing_a_repeated_close_stops_the_first_close_after_its_trigger() {
        let ctx = egui::Context::default();
        for approved in [false, true] {
            let mut app = a_dirty_window_of_two();
            let (worker, _jobs) = crate::worker::Worker::capture_jobs();
            app.worker = worker;
            let mut schema =
                om_data::host::CalcSchema::new("Tasks", om_data::calc::Locale::en_us());
            schema.file_options = Some(om_data::meta::FileOptions {
                window_close: Some(7),
                ..Default::default()
            });
            app.w.calcs.set_schema(Some(std::sync::Arc::new(schema)));
            app.on_reply(
                &ctx,
                crate::worker::Reply::RenderLayout {
                    layout_id: 1,
                    result: Box::new(Ok(None)),
                },
            );
            let mut edit = Uncommitted::default();
            edit.cells.insert(1, Some("keep".into()));
            app.w.uncommitted = Some((1, 1, edit));
            app.apply(&ctx, Action::CloseWindow);
            let token = *app.script.held.keys().next().unwrap();
            let mut window = crate::scripting::window::Window::default();
            window.adopt(app.window_state());
            app.on_script_event(
                &ctx,
                ScriptEvent::Paused {
                    seconds: None,
                    allow_abort: true,
                    skips_auto_entry: None,
                    message: None,
                },
            );
            let approval = || ScriptEvent::Action {
                token,
                proceed: true,
                record: None,
            };
            if approved {
                app.on_script_event(&ctx, approval());
            }
            // The page moves off the edited record while OnWindowClose waits.
            app.w.session.as_mut().unwrap().current = 1;
            app.apply(&ctx, Action::CloseWindow);
            assert!(app.error().is_some_and(|s| s.contains("record ID 1")));
            app.error = None;
            app.w.session.as_mut().unwrap().current = 0;
            app.script.paused = None;
            if !approved {
                app.on_script_event(&ctx, approval());
            }
            app.on_script_event(
                &ctx,
                ScriptEvent::Finished {
                    window: Box::new(window.take_update(true).unwrap()),
                    globals: Box::default(),
                    message: None,
                },
            );
            assert!(app.script.saving_record.is_none(), "approved: {approved}");
            assert!(app.w.deferred_action.is_none());
            assert_eq!(
                app.script_edits().unwrap().1.cells[&1].as_deref(),
                Some("keep")
            );
            assert_eq!(app.window_ids(), [FIRST, 2]);
            app.apply(&ctx, Action::CloseWindow);
            assert_eq!(app.script.held.len(), 1, "a new close runs its own trigger");
        }
    }

    /// A close trigger's Close File or Exit Application takes over the close
    /// it holds even after its script closed the trigger's window, and
    /// another held action's veto (the halt's, say) leaves it.
    #[test]
    fn a_close_takeover_survives_its_window_and_other_vetoes() {
        let ctx = egui::Context::default();
        let mut app = a_dirty_window_of_two();
        app.script
            .held
            .insert(7, (FIRST, Held::Action(Action::CloseWindow, 1)));
        app.remove_window(FIRST);
        assert!(app.take_over_close(None, true));
        let closing = app.closing.clone().expect("taken over");
        assert!(closing.quiet && closing.quit);
        assert_eq!(closing.windows, [2]);
        assert!(app.script.held.is_empty() && app.script.taken_over);
        app.resume_held(&ctx, 2, Held::Action(Action::GoToRecord(1), 1), false, None);
        assert_eq!(app.closing.as_ref(), Some(&closing));
        // A veto from a window that has closed since leaves it too.
        app.resume_held(
            &ctx,
            FIRST,
            Held::Action(Action::GoToRecord(1), 1),
            false,
            None,
        );
        assert_eq!(app.closing, Some(closing));
    }

    /// An action of the user's held for its trigger script does not go on
    /// once the connection is lost, whether the trigger let it before or
    /// after the loss: closing (a window's close box, File > Close, Quit)
    /// would close the window without its save and discard its edit, and
    /// the others are refused offline.
    #[test]
    fn a_lost_connection_drops_the_actions_held_for_triggers() {
        let closing = |quit| (Action::CloseWindow, quit);
        for (action, quit) in [
            closing(None),
            closing(Some(false)),
            closing(Some(true)),
            (Action::GoToRecord(1), None),
            (Action::SelectLayout(2), None),
            (Action::NewRecord, None),
        ] {
            for approved_before_loss in [true, false] {
                let what = format!("{action:?}, closing {quit:?}, before {approved_before_loss}");
                let ctx = egui::Context::default();
                let mut app = a_dirty_window_of_two();
                app.script.running = true;
                app.closing = quit.map(|quit| app.closing_front(quit));
                app.script
                    .held
                    .insert(1, (FIRST, Held::Action(action.clone(), 1)));
                let approve = ScriptEvent::Action {
                    token: 1,
                    proceed: true,
                    record: None,
                };
                if approved_before_loss {
                    app.on_script_event(&ctx, approve);
                    app.lose_connection(&om_data::DataError::connection_lost("gone"));
                } else {
                    app.lose_connection(&om_data::DataError::connection_lost("gone"));
                    app.on_script_event(&ctx, approve);
                }
                // The trigger script ends, stopped by the loss.
                let update = WindowUpdate {
                    file: 0,
                    state: app.window_state(),
                    data_changed: false,
                    refreshed: false,
                    objects: Vec::new(),
                    scroll: Vec::new(),
                    fronted: Vec::new(),
                    originals: Default::default(),
                    found_set: None,
                    background: false,
                };
                app.on_script_event(
                    &ctx,
                    ScriptEvent::Finished {
                        window: Box::new(update),
                        globals: Box::default(),
                        message: None,
                    },
                );
                assert_eq!(app.window_ids(), [FIRST, 2], "{what}");
                assert!(!app.quit_ready, "{what}");
                let session = app.w.session.as_ref().expect("the file is open");
                assert_eq!((session.layout, session.current), (Some(1), 0), "{what}");
                assert_eq!(app.w.document.unsaved(), 1, "the edit went; {what}");
            }
        }
    }
}
