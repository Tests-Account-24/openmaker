//! File > Open: choosing a `.fmp12` file on this computer, and the account
//! dialog a file that needs one shows ("Open “file”", as FileMaker Pro
//! asks). The file opens through the provider's `open_local`; nothing here
//! reads or sends a client license. Also the chooser of a file to save
//! (`SaveChooser`), which a step's save dialog embeds.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use egui::{Key, RichText};
use zeroize::Zeroizing;

use crate::theme;
use crate::widgets::dialog_button;

/// One folder entry the chooser lists.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    /// The name on disk, which need not be UTF-8: every path the chooser
    /// opens, saves to or goes to is made from it (#670).
    file_name: OsString,
    /// The name as shown: bytes that are not UTF-8 become U+FFFD, so two
    /// entries can show the same name.
    name: String,
    folder: bool,
}

/// What the chooser asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChooserAction {
    Open(PathBuf),
    Cancel,
}

/// The Open dialog: a folder's subfolders and FileMaker files, and a path
/// that can also be typed.
pub(crate) struct OpenFileDialog {
    folder: PathBuf,
    /// The path field: the chosen file, or a folder to show.
    pub path: String,
    /// The path the path field was last filled with (the folder shown, or
    /// a row clicked), until the field is edited. Its text is lossy for a
    /// name that is not UTF-8, so while the field is unedited this path is
    /// the one meant. Any edit drops it, even one back to the same text:
    /// typed text means what it says (#670).
    filled: Option<PathBuf>,
    entries: Vec<Entry>,
    error: Option<String>,
}

impl OpenFileDialog {
    /// The system's open panel in the chooser's place: FileMaker files, in
    /// the same folder.
    pub fn panel_request() -> crate::file_panel::Request {
        crate::file_panel::Request::open("Open File", "")
            .of_kind("fmp12")
            .in_folder(documents())
            .reporting_modifiers()
    }

    /// The chooser, showing the user's Documents folder (or home).
    pub fn new() -> Self {
        Self::in_folder(documents())
    }

    pub fn in_folder(folder: PathBuf) -> Self {
        let mut dialog = Self {
            folder: PathBuf::new(),
            path: String::new(),
            filled: None,
            entries: Vec::new(),
            error: None,
        };
        dialog.show_folder(folder);
        dialog
    }

    fn show_folder(&mut self, folder: PathBuf) {
        match list(&folder, "fmp12") {
            Ok(entries) => {
                self.entries = entries;
                self.error = None;
            }
            Err(e) => {
                self.entries.clear();
                self.error = Some(format!("This folder cannot be read: {e}"));
            }
        }
        self.fill(folder.clone());
        self.folder = folder;
    }

    fn fill(&mut self, path: PathBuf) {
        self.path = path.display().to_string();
        self.filled = Some(path);
    }

    /// The path the path field names: the one it was filled with while it
    /// is unedited (and still shows that), or else its text, relative to
    /// the folder shown.
    fn typed(&self) -> Option<PathBuf> {
        if let Some(filled) = &self.filled {
            if self.path == filled.display().to_string() {
                return Some(filled.clone());
            }
        }
        let path = PathBuf::from(self.path.trim());
        if path.as_os_str().is_empty() {
            None
        } else if path.is_absolute() {
            Some(path)
        } else {
            Some(self.folder.join(path))
        }
    }

    /// The path field's choice: a folder is shown, a file opens.
    fn choose(&mut self) -> Option<ChooserAction> {
        let path = self.typed()?;
        if path.is_dir() {
            self.show_folder(path);
            None
        } else {
            Some(ChooserAction::Open(path))
        }
    }

    /// Row `index` clicked: its path fills the path field.
    fn click(&mut self, index: usize) {
        if let Some(entry) = self.entries.get(index) {
            self.fill(self.folder.join(&entry.file_name));
        }
    }

    /// Row `index` double-clicked: a folder is shown, a file opens.
    fn double_click(&mut self, index: usize) -> Option<ChooserAction> {
        let entry = self.entries.get(index)?;
        let path = self.folder.join(&entry.file_name);
        if entry.folder {
            self.show_folder(path);
            None
        } else {
            Some(ChooserAction::Open(path))
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<ChooserAction> {
        let mut action = None;
        egui::Modal::new(egui::Id::unique("open_local_file")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("Open File");
            ui.label("Choose a FileMaker Pro file (.fmp12) on this computer.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let label = ui.label("Path");
                let (field, edited) = text_field(ui, &mut self.path, 400.0, label.id);
                if edited {
                    self.filled = None;
                }
                if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    action = self.choose();
                }
                let up = self.folder.parent().map(Path::to_path_buf);
                if ui
                    .add_enabled(up.is_some(), egui::Button::new("Enclosing Folder"))
                    .clicked()
                {
                    if let Some(up) = up {
                        self.show_folder(up);
                    }
                }
            });
            ui.add_space(4.0);
            let current = self.typed();
            let (mut clicked, mut double_clicked) = (None, None);
            egui::Frame::new()
                .fill(theme::CONTROL_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE))
                .inner_margin(4.0)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .min_scrolled_height(260.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if let Some(error) = &self.error {
                                ui.label(RichText::new(error).color(theme::CAPTION));
                            } else if self.entries.is_empty() {
                                ui.label(
                                    RichText::new("No folders or FileMaker files here.")
                                        .color(theme::CAPTION),
                                );
                            }
                            for (index, entry) in self.entries.iter().enumerate() {
                                let path = self.folder.join(&entry.file_name);
                                let selected = current.as_ref() == Some(&path);
                                let text = if entry.folder {
                                    format!("{}/", entry.name)
                                } else {
                                    entry.name.clone()
                                };
                                let row = ui.selectable_label(selected, text);
                                if row.double_clicked() {
                                    double_clicked = Some(index);
                                } else if row.clicked() {
                                    clicked = Some(index);
                                }
                            }
                        });
                });
            if let Some(index) = clicked {
                self.click(index);
            }
            if let Some(open) = double_clicked.and_then(|index| self.double_click(index)) {
                action = Some(open);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if dialog_button(ui, "Cancel", false, true).clicked() {
                    action = Some(ChooserAction::Cancel);
                }
                let ready = !self.path.trim().is_empty();
                if dialog_button(ui, "Open", true, ready).clicked() {
                    action = self.choose();
                }
            });
        });
        action
    }
}

/// The user's Documents folder, or home without one: where the choosers
/// and panels of Open and Create New start.
pub(crate) fn documents() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let documents = home.join("Documents");
    if documents.is_dir() {
        documents
    } else {
        home
    }
}

/// The subfolders and the files with `extension` of `folder`, folders
/// first, each by name in any case; hidden entries are left out.
fn list(folder: &Path, extension: &str) -> std::io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = std::fs::read_dir(folder)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let folder = entry.path().is_dir();
            let kind = Path::new(&file_name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(extension));
            (folder || kind).then_some(Entry {
                file_name,
                name,
                folder,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.folder
            .cmp(&a.folder)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    Ok(entries)
}

/// The chooser of a file to save, as a save panel offers it: the file's
/// name ("Save As") and its folder ("Where", which also takes a typed
/// folder), with the folder's subfolders and its files of the same kind.
/// A name may also be a whole path; the chosen file is a native path.
#[derive(Clone, Debug)]
pub(crate) struct SaveChooser {
    folder: PathBuf,
    /// The Where field: the folder shown, or one typed to go to.
    place: String,
    /// Where has not been edited since it was filled with the folder shown,
    /// whose path it shows lossily when that is not UTF-8: until then it
    /// stands for that folder, afterwards for its text, even when that is
    /// the same (#670).
    place_unedited: bool,
    /// The Save As field.
    pub name: String,
    /// The real name of the file row last clicked, until Save As is edited:
    /// until then this name is the one meant, as it is (not trimmed or
    /// otherwise read as typed text). Save As shows it lossily when it is
    /// not UTF-8, and then it is meant only in the folder it was picked in:
    /// it is dropped when another folder is shown, and names no file while
    /// Where names another one.
    picked: Option<OsString>,
    extension: &'static str,
    entries: Vec<Entry>,
    error: Option<String>,
}

impl SaveChooser {
    /// File `name` in `folder`, listing the folder's files with
    /// `extension`. A folder that does not exist (a home without
    /// Documents) opens on its nearest existing enclosing folder.
    pub fn new(folder: PathBuf, name: String, extension: &'static str) -> Self {
        let folder = folder
            .ancestors()
            .find(|ancestor| ancestor.is_dir())
            .map_or(folder.clone(), Path::to_path_buf);
        let mut chooser = Self {
            folder: PathBuf::new(),
            place: String::new(),
            place_unedited: false,
            name,
            picked: None,
            extension,
            entries: Vec::new(),
            error: None,
        };
        chooser.show_folder(folder);
        chooser
    }

    fn show_folder(&mut self, folder: PathBuf) {
        match list(&folder, self.extension) {
            Ok(entries) => {
                self.entries = entries;
                self.error = None;
            }
            Err(e) => {
                self.entries.clear();
                self.error = Some(format!("This folder cannot be read: {e}"));
            }
        }
        self.place = folder.display().to_string();
        self.place_unedited = true;
        // A row's name whose text is lossy is cleared rather than kept to
        // name a file in another folder, where the text could be a
        // lookalike's; an ordinary name stays, as picked.
        if folder != self.folder && self.picked.as_ref().is_some_and(|p| p.to_str().is_none()) {
            self.picked = None;
            self.name.clear();
        }
        self.folder = folder;
    }

    /// Show `message` above the folder's list, until another folder is
    /// shown: why the file chosen cannot be saved.
    pub fn show_error(&mut self, message: String) {
        self.error = Some(message);
    }

    /// The file chosen: the name in the folder the Where field names, or
    /// the name itself when it is an absolute path. `None` without a name,
    /// or while Where names no existing folder: Save never writes to a
    /// folder other than the one the field shows. `None` too for a row's
    /// name that is not UTF-8 while Where names a folder other than the one
    /// shown, until another name or row is chosen.
    pub fn chosen(&self) -> Option<PathBuf> {
        let folder = self.place_folder()?;
        if folder != self.folder
            && self
                .picked()
                .is_some_and(|picked| picked.to_str().is_none())
        {
            return None;
        }
        Some(folder.join(self.file_name()?))
    }

    /// The row's name while Save As is unedited (and still shows it).
    fn picked(&self) -> Option<&OsString> {
        self.picked
            .as_ref()
            .filter(|picked| picked.to_string_lossy() == self.name)
    }

    /// The Save As name: the row clicked while the field is unedited, or
    /// else the text typed.
    fn file_name(&self) -> Option<PathBuf> {
        match self.picked() {
            Some(picked) => Some(PathBuf::from(picked)),
            None => self.typed_name(),
        }
    }

    /// The Save As text, as typed.
    fn typed_name(&self) -> Option<PathBuf> {
        let name = self.name.trim();
        (!name.is_empty()).then(|| home_relative(name))
    }

    /// The folder the Where field names: the one shown (by its real path
    /// while the field is unedited), or one typed there (Enter not pressed
    /// yet) that exists.
    fn place_folder(&self) -> Option<PathBuf> {
        let typed = self.place.trim();
        let unedited = self.place_unedited && self.place == self.folder.display().to_string();
        if unedited || Path::new(typed) == self.folder {
            return Some(self.folder.clone());
        }
        let folder = self.folder.join(home_relative(typed));
        folder.is_dir().then_some(folder)
    }

    /// Row `index` clicked: a file's name fills Save As.
    fn click(&mut self, index: usize) {
        if let Some(entry) = self.entries.get(index).filter(|entry| !entry.folder) {
            self.name = entry.name.clone();
            self.picked = Some(entry.file_name.clone());
        }
    }

    /// The chooser's fields and the folder's list. Enter in the Save As
    /// field asks to save (`true`).
    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let mut save = false;
        let mut go = None;
        egui::Grid::new("save_chooser")
            .num_columns(2)
            .show(ui, |ui| {
                let label = ui.label("Save As:");
                let (field, edited) = text_field(ui, &mut self.name, 380.0, label.id);
                if edited {
                    self.picked = None;
                }
                if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    save = true;
                }
                ui.end_row();
                let label = ui.label("Where:");
                ui.horizontal(|ui| {
                    let (field, edited) = text_field(ui, &mut self.place, 260.0, label.id);
                    if edited {
                        self.place_unedited = false;
                    }
                    if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        match self.place_folder() {
                            Some(folder) => go = Some(folder),
                            None => {
                                let typed = self.folder.join(home_relative(self.place.trim()));
                                self.error =
                                    Some(format!("“{}” is not a folder.", typed.display()));
                            }
                        }
                    }
                    let up = self.folder.parent().map(Path::to_path_buf);
                    if ui
                        .add_enabled(up.is_some(), egui::Button::new("Enclosing Folder"))
                        .clicked()
                    {
                        go = up;
                    }
                });
                ui.end_row();
            });
        ui.add_space(4.0);
        let current = self.file_name();
        let mut clicked = None;
        egui::Frame::new()
            .fill(theme::CONTROL_BG)
            .stroke(egui::Stroke::new(1.0, theme::HAIRLINE))
            .inner_margin(4.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(180.0)
                    .min_scrolled_height(180.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(error) = &self.error {
                            ui.label(RichText::new(error).color(theme::CAPTION));
                        }
                        for (index, entry) in self.entries.iter().enumerate() {
                            let text = if entry.folder {
                                format!("{}/", entry.name)
                            } else {
                                entry.name.clone()
                            };
                            let selected = !entry.folder
                                && current.as_deref() == Some(Path::new(&entry.file_name));
                            let row = ui.selectable_label(selected, text);
                            if entry.folder && row.double_clicked() {
                                go = Some(self.folder.join(&entry.file_name));
                            } else if !entry.folder && row.clicked() {
                                clicked = Some(index);
                            }
                        }
                    });
            });
        if let Some(index) = clicked {
            self.click(index);
        }
        if let Some(folder) = go {
            self.show_folder(folder);
        }
        save
    }
}

/// A one-line text field over `text`, and whether the input it handled
/// this frame inserted or deleted any text. egui's `changed()` is no such
/// test: it is also set by an edit that changes nothing, such as Delete at
/// the end of the text (second review of #670). An edit that deletes and
/// inserts back the same text does count: typed text means what it says.
fn text_field(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    label: egui::Id,
) -> (egui::Response, bool) {
    let mut edits = Edits {
        text,
        edited: false,
    };
    let field = ui
        .add(egui::TextEdit::singleline(&mut edits).desired_width(width))
        .labelled_by(label);
    (field, edits.edited)
}

/// A field's text as its editor changes it, noting whether any insertion
/// or deletion changed it.
struct Edits<'a> {
    text: &'a mut String,
    edited: bool,
}

/// [`Edits`]'s `TextBuffer::type_id`, which needs a `'static` type.
struct EditsBuffer;

impl egui::TextBuffer for Edits<'_> {
    fn is_mutable(&self) -> bool {
        true
    }

    fn as_str(&self) -> &str {
        self.text
    }

    fn insert_text(&mut self, text: &str, char_index: egui::text::CharIndex) -> usize {
        let inserted = self.text.insert_text(text, char_index);
        self.edited |= inserted > 0;
        inserted
    }

    fn delete_char_range(&mut self, char_range: std::ops::Range<egui::text::CharIndex>) {
        let before = self.text.len();
        self.text.delete_char_range(char_range);
        self.edited |= self.text.len() != before;
    }

    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<EditsBuffer>()
    }
}

/// `~/...` in the user's home folder; other text as typed.
fn home_relative(text: &str) -> PathBuf {
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    match text.strip_prefix("~/").or((text == "~").then_some("")) {
        Some(rest) => home().map_or_else(
            || PathBuf::from(text),
            |home| PathBuf::from(home).join(rest),
        ),
        None => PathBuf::from(text),
    }
}

/// Forget what egui keeps of the text field `id`: its undo history holds
/// earlier text in the clear, a password field's too.
pub(crate) fn forget_field(ctx: &egui::Context, id: egui::Id) {
    ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(id));
}

/// What the account dialog asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoginAction {
    Open,
    Cancel,
}

/// "Open “file”": the account and password a local file asks for, or a
/// related file that refused the account its file was opened with (#214).
pub(crate) struct LoginDialog {
    pub path: PathBuf,
    /// A related file's: FileMaker Pro's text for it, reported by a
    /// FileMaker Pro 26 run on a local pair (#214).
    pub related: bool,
    pub account: String,
    pub password: Zeroizing<String>,
    /// Why the last attempt failed.
    pub error: Option<String>,
    /// Waiting for the provider's answer.
    pub pending: bool,
}

impl LoginDialog {
    pub fn new(path: PathBuf, account: String) -> Self {
        Self {
            path,
            related: false,
            account,
            password: Zeroizing::new(String::new()),
            error: None,
            pending: false,
        }
    }

    /// For related file `name`, suggesting `account`.
    pub fn related(name: &str, account: String) -> Self {
        Self {
            related: true,
            ..Self::new(PathBuf::from(name), account)
        }
    }

    fn file_name(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        om_data::file_refs::file_stem(&name).to_owned()
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<LoginAction> {
        let mut action = None;
        let name = self.file_name();
        egui::Modal::new(egui::Id::unique("open_local_login")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(format!("Open “{name}”"));
            ui.label(if self.related {
                format!("Sign in to open “{name}”.")
            } else {
                format!("Sign in to “{name}” with:")
            });
            ui.add_space(6.0);
            ui.add_enabled_ui(!self.pending, |ui| {
                egui::Grid::new("open_local_login_fields")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        let label = ui.label("Account Name");
                        ui.add(egui::TextEdit::singleline(&mut self.account).desired_width(220.0))
                            .labelled_by(label.id);
                        ui.end_row();
                        let label = ui.label("Password");
                        let field = ui
                            .add(
                                egui::TextEdit::singleline(&mut *self.password)
                                    .id(egui::Id::unique("open_local_login_password"))
                                    .password(true)
                                    .desired_width(220.0),
                            )
                            .labelled_by(label.id);
                        if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            action = Some(LoginAction::Open);
                        }
                        ui.end_row();
                    });
            });
            if let Some(error) = &self.error {
                ui.add_space(4.0);
                ui.label(RichText::new(error).color(theme::TEXT));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if self.pending {
                    ui.spinner();
                }
                if dialog_button(ui, "Cancel", false, true).clicked() {
                    action = Some(LoginAction::Cancel);
                }
                let ok = if self.related { "Sign in" } else { "OK" };
                if dialog_button(ui, ok, true, !self.pending).clicked() {
                    action = Some(LoginAction::Open);
                }
            });
        });
        if action.is_some() {
            forget_field(ctx, egui::Id::unique("open_local_login_password"));
        }
        action
    }
}

/// What the change-password dialog asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChangeAction {
    Change,
    Cancel,
}

/// A new password for the account a local file's Login refused because its
/// password must be changed first (211, #157), or, with the old password
/// asked too, for the account a file is open with (File > Change
/// Password…, #830). Its wording is OpenMaker's [I: FileMaker Pro's dialogs
/// for these are not measured yet].
pub(crate) struct ChangePasswordDialog {
    pub path: PathBuf,
    pub account: String,
    /// The old password, asked for File > Change Password….
    pub old: Option<Zeroizing<String>>,
    pub new: Zeroizing<String>,
    pub confirm: Zeroizing<String>,
    /// Why the last attempt failed.
    pub error: Option<String>,
    /// Waiting for the provider's answer.
    pub pending: bool,
}

impl ChangePasswordDialog {
    pub fn new(path: PathBuf, account: String) -> Self {
        Self {
            path,
            account,
            old: None,
            new: password_buffer(),
            confirm: password_buffer(),
            error: None,
            pending: false,
        }
    }

    /// For File > Change Password… of the account `account` the file at
    /// `path` is open with: the old password is asked too.
    pub fn own(path: PathBuf, account: String) -> Self {
        Self {
            old: Some(password_buffer()),
            ..Self::new(path, account)
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<ChangeAction> {
        let mut action = None;
        let name = self
            .path
            .file_name()
            .map(|n| om_data::file_refs::file_stem(&n.to_string_lossy()).to_owned())
            .unwrap_or_default();
        egui::Modal::new(egui::Id::unique("change_due_password")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Change Password");
            ui.label(match self.old {
                Some(_) => format!("Change the password of “{}” in “{name}”.", self.account),
                None => format!(
                    "The password of “{}” must be changed before “{name}” opens.",
                    self.account
                ),
            });
            ui.add_space(6.0);
            ui.add_enabled_ui(!self.pending, |ui| {
                egui::Grid::new("change_due_password_fields")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        let mut fields = Vec::new();
                        if let Some(old) = &mut self.old {
                            fields.push(("Old Password", old, CHANGE_OLD));
                        }
                        fields.push(("New Password", &mut self.new, CHANGE_NEW));
                        fields.push(("Confirm New Password", &mut self.confirm, CHANGE_CONFIRM));
                        for (label, text, id) in fields {
                            let label = ui.label(label);
                            let field = ui
                                .add(
                                    egui::TextEdit::singleline(&mut **text)
                                        .id(egui::Id::unique(id))
                                        .password(true)
                                        .desired_width(220.0),
                                )
                                .labelled_by(label.id);
                            if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                action = Some(ChangeAction::Change);
                            }
                            ui.end_row();
                        }
                    });
            });
            if let Some(error) = &self.error {
                ui.add_space(4.0);
                ui.label(RichText::new(error).color(theme::TEXT));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if self.pending {
                    ui.spinner();
                }
                if dialog_button(ui, "Cancel", false, true).clicked() {
                    action = Some(ChangeAction::Cancel);
                }
                if dialog_button(ui, "OK", true, !self.pending).clicked() {
                    action = Some(ChangeAction::Change);
                }
            });
        });
        // No undo history is kept for these fields at all, and none once
        // the dialog is answered.
        for id in [CHANGE_OLD, CHANGE_NEW, CHANGE_CONFIRM] {
            if action.is_some() {
                forget_field(ctx, egui::Id::unique(id));
            } else {
                clear_undo(ctx, egui::Id::unique(id));
            }
        }
        action
    }
}

/// An empty password buffer large enough that typing a password (at most
/// 100 characters) does not reallocate it, leaving the text it held in
/// freed memory.
fn password_buffer() -> Zeroizing<String> {
    Zeroizing::new(String::with_capacity(512))
}

/// Drop the undo history egui keeps for the text field `id`, which holds
/// earlier text in the clear.
fn clear_undo(ctx: &egui::Context, id: egui::Id) {
    if let Some(mut state) = egui::text_edit::TextEditState::load(ctx, id) {
        state.clear_undoer();
        state.store(ctx, id);
    }
}

/// The change-password dialog's fields.
const CHANGE_OLD: &str = "change_password_old";
const CHANGE_NEW: &str = "change_due_password_new";
const CHANGE_CONFIRM: &str = "change_due_password_confirm";

#[cfg(test)]
mod tests {
    use super::*;

    /// Save takes the folder Where names even before Enter, and nothing
    /// while it names no folder (review of #570: the folder shown before
    /// was used, replacing a file there).
    #[test]
    fn the_save_chooser_saves_where_its_where_field_says() {
        let dir = std::env::temp_dir().join(format!("om-gui-save-chooser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Reports")).unwrap();
        let mut chooser = SaveChooser::new(dir.clone(), "report.pdf".into(), "pdf");
        assert_eq!(chooser.chosen(), Some(dir.join("report.pdf")));
        chooser.place = dir.join("Reports").display().to_string();
        assert_eq!(
            chooser.chosen(),
            Some(dir.join("Reports").join("report.pdf"))
        );
        chooser.place = "Reports".into();
        assert_eq!(
            chooser.chosen(),
            Some(dir.join("Reports").join("report.pdf"))
        );
        chooser.place = dir.join("Missing").display().to_string();
        assert_eq!(chooser.chosen(), None);
        // A folder that does not exist opens on its nearest existing one.
        let missing = SaveChooser::new(dir.join("No").join("Such"), "a.pdf".into(), "pdf");
        assert_eq!(missing.chosen(), Some(dir.join("a.pdf")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_chooser_lists_folders_then_filemaker_files() {
        let dir = std::env::temp_dir().join(format!("om-gui-open-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        for name in ["b.fmp12", "A.FMP12", "notes.txt", ".hidden.fmp12"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let names: Vec<(String, bool)> = list(&dir, "fmp12")
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.folder))
            .collect();
        assert_eq!(
            names,
            [
                ("Sub".to_owned(), true),
                ("A.FMP12".to_owned(), false),
                ("b.fmp12".to_owned(), false)
            ]
        );
        let mut dialog = OpenFileDialog::in_folder(dir.clone());
        dialog.path = "Sub".into();
        assert_eq!(dialog.choose(), None);
        assert_eq!(dialog.folder, dir.join("Sub"));
        dialog.path = dir.join("b.fmp12").display().to_string();
        assert_eq!(
            dialog.choose(),
            Some(ChooserAction::Open(dir.join("b.fmp12")))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A name that is not UTF-8 is shown with U+FFFD, as is a sibling's
    /// that has that character; choosing either row means that file, and a
    /// folder so named can be saved to (#670: the shown name was joined to
    /// the folder, naming the sibling).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_chooses_its_own_file_when_its_name_is_not_utf8() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("om-gui-open-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bad = dir.join(OsStr::from_bytes(b"Bad\xff.fmp12"));
        let lookalike = dir.join("Bad\u{FFFD}.fmp12");
        let sub = dir.join(OsStr::from_bytes(b"Sub\xff"));
        std::fs::create_dir_all(&sub).unwrap();
        for path in [&bad, &lookalike] {
            std::fs::write(path, b"").unwrap();
        }
        // Both rows show "Bad\u{FFFD}.fmp12"; the sibling's bytes sort first.
        let mut dialog = OpenFileDialog::in_folder(dir.clone());
        assert_eq!(
            [dialog.double_click(1), dialog.double_click(2)],
            [
                Some(ChooserAction::Open(lookalike.clone())),
                Some(ChooserAction::Open(bad.clone()))
            ]
        );
        dialog.click(2);
        assert_eq!(dialog.choose(), Some(ChooserAction::Open(bad.clone())));
        let mut chooser = SaveChooser::new(dir.clone(), String::new(), "fmp12");
        chooser.click(2);
        assert_eq!(chooser.chosen(), Some(bad.clone()));
        chooser.click(1);
        assert_eq!(chooser.chosen(), Some(lookalike.clone()));
        // A row's name is its folder's: in another folder a lossy one is
        // cleared, not taken there, and an ordinary one stays as typed.
        chooser.click(2);
        chooser.show_folder(sub.clone());
        assert_eq!((chooser.name.as_str(), chooser.chosen()), ("", None));
        chooser.show_folder(dir.clone());
        chooser.click(1);
        chooser.show_folder(sub.clone());
        assert_eq!(
            chooser.chosen(),
            Some(sub.join(lookalike.file_name().unwrap()))
        );
        // The folder row, and Save into it while Where shows it.
        assert_eq!(dialog.double_click(0), None);
        assert_eq!(dialog.folder, sub);
        let chooser = SaveChooser::new(sub.clone(), "a.fmp12".into(), "fmp12");
        assert_eq!(chooser.chosen(), Some(sub.join("a.fmp12")));
        // Where naming another folder, before Enter: a row's ordinary name
        // is kept as it is, and a lossy one names no file there (second
        // review of #670: the row's text was taken as typed, dropping the
        // leading space, or naming a lookalike that a PDF could replace).
        let a = dir.join("A");
        std::fs::create_dir_all(a.join("B")).unwrap();
        for name in [
            OsStr::new(" Report.fmp12"),
            OsStr::from_bytes(b"Bad\xff.fmp12"),
        ] {
            std::fs::write(a.join(name), b"").unwrap();
        }
        // Rows: B/, " Report.fmp12", "Bad\u{FFFD}.fmp12".
        let mut chooser = SaveChooser::new(a.clone(), String::new(), "fmp12");
        for (row, place, chosen) in [
            (1, "B", Some(a.join("B/ Report.fmp12"))),
            (1, "B/..", Some(a.join("B/../ Report.fmp12"))),
            (2, "B", None),
            (2, "B/..", None),
            (2, "", Some(a.join(OsStr::from_bytes(b"Bad\xff.fmp12")))),
        ] {
            chooser.show_folder(a.clone());
            chooser.click(row);
            if !place.is_empty() {
                chooser.place = place.into();
            }
            assert_eq!(chooser.chosen(), chosen, "row {row}, Where {place:?}");
        }
        // And once that folder is shown.
        chooser.click(1);
        chooser.show_folder(a.join("B"));
        assert_eq!(chooser.chosen(), Some(a.join("B/ Report.fmp12")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A field filled from a row, or with the folder shown, means its text
    /// once edited, even when the edit ends with the same text: pasting,
    /// retyping or undoing back to the shown `Bad\u{FFFD}.fmp12` names that
    /// file, not the row's `Bad\xff.fmp12` (review of #670: the row's path
    /// was used while the text matched). Delete at the end of the text
    /// removes nothing and is no edit, though egui reports it as a change
    /// (second review of #670: it named the lookalike).
    #[cfg(target_os = "linux")]
    #[test]
    fn an_edited_field_means_its_text_even_when_it_reads_the_same() {
        use egui::{Event, Modifiers};
        use egui_kittest::{kittest::Queryable, Harness};
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        /// Put `text` back in the field `label` by `how`, all of it
        /// selected first, or press End then Delete in it.
        fn edit<S>(app: &mut Harness<'_, S>, label: &str, text: &str, how: &str) {
            app.get_by_label(label).click();
            app.run_steps(2);
            if how == "End, Delete" {
                app.key_press(Key::End);
                app.run_steps(1);
                app.key_press(Key::Delete);
                app.run_steps(2);
                return;
            }
            app.key_press_modifiers(Modifiers::COMMAND, Key::A);
            match how {
                "paste" => app.event(Event::Paste(text.into())),
                "retype" => app.event(Event::Text(text.into())),
                _ => {
                    app.event(Event::Text("x".into()));
                    app.run_steps(1);
                    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
                }
            }
            app.run_steps(2);
        }
        let dir = std::env::temp_dir().join(format!("om-gui-open-edits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bad = dir.join(OsStr::from_bytes(b"Bad\xff.fmp12"));
        let lookalike = dir.join("Bad\u{FFFD}.fmp12");
        let sub = dir.join(OsStr::from_bytes(b"Sub\xff"));
        let sub_lookalike = dir.join("Sub\u{FFFD}");
        for folder in [&sub, &sub_lookalike] {
            std::fs::create_dir_all(folder).unwrap();
        }
        for path in [&bad, &lookalike] {
            std::fs::write(path, b"").unwrap();
        }
        let shown = lookalike.display().to_string();
        assert_eq!(shown, bad.display().to_string());
        // Rows: the two folders, then the files; the lookalikes sort first.
        // The bundled fonts have no U+FFFD: it is drawn as a box.
        let mut open = Harness::builder()
            .with_context_setup(crate::theme::install)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, (dialog, action): &mut (OpenFileDialog, Option<ChooserAction>)| {
                    if let Some(chosen) = dialog.show(ui.ctx()) {
                        *action = Some(chosen);
                    }
                },
                (OpenFileDialog::in_folder(dir.clone()), None),
            );
        let mut save = Harness::builder()
            .with_context_setup(crate::theme::install)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, chooser: &mut SaveChooser| {
                    chooser.show(ui);
                },
                SaveChooser::new(dir.clone(), String::new(), "fmp12"),
            );
        // Each way, and whether it edits the field: an edited one means its
        // text, an unedited one the row's file or the folder shown.
        for (how, edited) in [
            ("paste", true),
            ("retype", true),
            ("undo", true),
            ("End, Delete", false),
        ] {
            let pick =
                |native: &PathBuf, text: &PathBuf| if edited { text } else { native }.clone();
            open.state_mut().0.click(3);
            open.run_steps(1);
            assert_eq!(open.state().0.typed(), Some(bad.clone()));
            edit(&mut open, "Path", &shown, how);
            open.key_press(Key::Enter);
            open.run_steps(2);
            let action = open.state_mut().1.take();
            assert_eq!(
                action,
                Some(ChooserAction::Open(pick(&bad, &lookalike))),
                "{how}"
            );

            let chooser = save.state_mut();
            chooser.show_folder(dir.clone());
            chooser.click(3);
            save.run_steps(1);
            assert_eq!(save.state().chosen(), Some(bad.clone()));
            edit(&mut save, "Save As:", "Bad\u{FFFD}.fmp12", how);
            assert_eq!(save.state().chosen(), Some(pick(&bad, &lookalike)), "{how}");

            let chooser = save.state_mut();
            chooser.show_folder(sub.clone());
            chooser.name = "a.fmp12".into();
            save.run_steps(1);
            assert_eq!(save.state().chosen(), Some(sub.join("a.fmp12")));
            edit(&mut save, "Where:", &sub.display().to_string(), how);
            assert_eq!(
                save.state().chosen(),
                Some(pick(&sub, &sub_lookalike).join("a.fmp12")),
                "{how}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
