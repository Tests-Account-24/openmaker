//! Opening a FileMaker file from this computer through the desktop window,
//! end to end with no server and no license: File > Open (or the Hosts
//! dialog's Browse), the chooser, the account the file asks for (refusals
//! keeping the file unchanged), Browse mode's edit and save, Close, and
//! opening the file again to find the edit saved in it. The file is a disposable copy of the synthetic Tasks file
//! of `om-server/tests/fixtures/tasks.rs`, with stored passwords; the
//! native provider opens it through its private embedded host. The license
//! store fails the test if anything reads it.
mod common;
#[path = "../../om-server/tests/fixtures/tasks.rs"]
mod fixture;

use std::path::{Path, PathBuf};

use common::App;
use egui_kittest::kittest::{NodeT as _, Queryable};
use egui_kittest::Harness;
use om_data::{DataError, DataProvider};
use om_gui::licensing::{LicenseKey, LicenseStore};
use om_gui::OpenMakerApp;
use om_protocol::MachineInfo;
use om_provider::{NativeConfig, NativeProvider};

/// A credential store no local file may touch.
struct Untouchable;

impl LicenseStore for Untouchable {
    fn load(&mut self) -> Result<Option<LicenseKey>, DataError> {
        panic!("a local file read the license store");
    }
    fn save(&mut self, _: &LicenseKey) -> Result<(), DataError> {
        panic!("a local file wrote the license store");
    }
    fn remove(&mut self) -> Result<(), DataError> {
        panic!("a local file changed the license store");
    }
}

/// A clean client: a fresh TLS identity, no CA, no license.
fn clean_provider() -> NativeProvider {
    let client = rcgen::generate_simple_self_signed(vec!["OpenMaker".into()]).unwrap();
    NativeProvider::new(NativeConfig {
        client_cert_pem: client.cert.pem().into_bytes(),
        client_key_pem: client.key_pair.serialize_pem().into_bytes(),
        additional_ca_pem: Vec::new(),
        callback_host: "127.0.0.1".into(),
        machine: MachineInfo::default(),
    })
}

fn app() -> App {
    common::use_svg_worker();
    Harness::builder()
        .with_size(egui::vec2(1060.0, 760.0))
        .build_eframe(|_cc| {
            OpenMakerApp::with_license_store(Box::new(clean_provider()), Box::new(Untouchable))
        })
}

/// A minimal protobuf writer for the layout's object store
/// (layout-model.md 5; `docs/re/protobuf/LayoutObject.proto`).
fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn uint(number: u32, v: u64, out: &mut Vec<u8>) {
    varint(u64::from(number) << 3, out);
    varint(v, out);
}

fn double(number: u32, v: f64, out: &mut Vec<u8>) {
    varint(u64::from(number) << 3 | 1, out);
    out.extend_from_slice(&v.to_le_bytes());
}

fn bytes(number: u32, b: &[u8], out: &mut Vec<u8>) {
    varint(u64::from(number) << 3 | 2, out);
    varint(b.len() as u64, out);
    out.extend_from_slice(b);
}

/// Layout 1 "Tasks" drawing Tasks::Name in a 200-point Body part.
fn add_name_field(root: &mut om_hbam::OwnedNode) {
    add_name_repetitions(root, 1);
}

fn add_name_repetitions(root: &mut om_hbam::OwnedNode, shown: u16) {
    use om_hbam::serial;
    use om_hbam::slot::uint_segment;
    const NAME_OBJECT: u64 = 1;
    let alias = serial::decode(&uint_segment(fixture::OCCURRENCE)).unwrap();
    let mut bounds = Vec::new();
    let bottom = 20.0 + 20.0 * f64::from(shown);
    for (number, value) in [(1, 20.0), (2, 10.0), (3, bottom), (4, 210.0)] {
        double(number, value, &mut bounds);
    }
    let mut spec = Vec::new();
    uint(1, alias, &mut spec);
    uint(2, fixture::NAME, &mut spec);
    let mut field = Vec::new();
    bytes(2, &spec, &mut field);
    if shown > 1 {
        uint(3, u64::from(shown), &mut field);
    }
    let mut object = Vec::new();
    uint(1, 1, &mut object);
    uint(2, NAME_OBJECT, &mut object);
    bytes(4, &bounds, &mut object);
    bytes(8, &field, &mut object);
    let mut store = Vec::new();
    uint(1, NAME_OBJECT, &mut store);
    bytes(2, &object, &mut store);
    put_tasks_layout(root, store);
}

/// Layout 1 "Tasks" with a 200-point Body part and object store `store`.
fn put_tasks_layout(root: &mut om_hbam::OwnedNode, store: Vec<u8>) {
    use om_hbam::slot::uint_segment;
    use om_hbam::{serial, OwnedNode};
    let alias = serial::decode(&uint_segment(fixture::OCCURRENCE)).unwrap();
    let layout = uint_segment(fixture::LAYOUT);
    let mut def = Vec::new();
    uint(2, alias, &mut def);
    double(8, 480.0, &mut def);
    root.put(
        &[&[4], &[5], &layout, &[2]],
        OwnedNode::leaf(Vec::new(), def),
    );
    let mut body = Vec::new();
    uint(1, 4, &mut body);
    double(4, 0.0, &mut body);
    double(5, 200.0, &mut body);
    root.put(
        &[&[4], &[5], &layout, &[3], &[1], &[2]],
        OwnedNode::leaf(Vec::new(), body),
    );
    root.put(
        &[&[4], &[5], &layout, &[7]],
        OwnedNode::leaf(Vec::new(), store),
    );
}

/// A folder of its own holding the Tasks file, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        Self::with_script(tag, fixture::script(1, "Greet", Vec::new()))
    }

    fn with_script(tag: &str, script: om_scripts::Script) -> Self {
        let dir = std::env::temp_dir().join(format!("om-gui-local-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Real files always have a script catalog: one script.
        let mut root = fixture::tree(&[script], true);
        fixture::add_local_accounts(&mut root);
        add_name_field(&mut root);
        fixture::write_tree(&dir.join(fixture::FILE), &root);
        Self(dir)
    }

    fn file(&self) -> PathBuf {
        self.0.join(fixture::FILE)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Replace the text of the field labelled `label`.
fn replace(app: &mut App, label: &str, text: &str) {
    common::text_field(app, label).focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.event(egui::Event::Text(text.into()));
    app.run_steps(2);
}

/// Choose `path` in the Open dialog, already showing.
fn choose(app: &mut App, path: &Path) {
    use egui_kittest::kittest::NodeT as _;
    common::wait_for_label(app, "Open File");
    replace(app, "Path", &path.display().to_string());
    // Started from Home, Home's own Open shows, disabled, behind the dialog.
    app.query_all_by_label("Open")
        .find(|node| !node.accesskit_node().is_disabled())
        .expect("the dialog's Open button")
        .click();
    app.run_steps(2);
}

/// Answer the account dialog with `password` for the suggested account.
fn sign_in(app: &mut App, password: &str) {
    common::wait_for_label(app, "Open “Tasks”");
    assert_eq!(
        common::text_field(app, "Account Name").value().as_deref(),
        Some(fixture::ACCOUNT)
    );
    common::fill(app, "Password", password);
    common::click(app, "OK");
}

fn wait_open(app: &mut App) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        app.step();
        if app.state().is_settled() && common::find_text_field(app, "Name").is_some() {
            app.run_steps(3);
            return;
        }
        if std::time::Instant::now() > deadline {
            eprintln!(
                "open {} settled {} error {:?}",
                app.state().is_open(),
                app.state().is_settled(),
                app.state().error()
            );
            eprintln!("{:#?}", app.root());
            panic!("timed out waiting for the file's first layout");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn a_file_on_this_computer_opens_saves_an_edit_and_reopens_with_it() {
    let propose = fixture::script(
        1,
        "Propose name",
        vec![fixture::set_field(fixture::NAME, r#""earlier script""#)],
    );
    let folder = Folder::with_script("edit", propose);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    // A file on this computer has no host in its title.
    assert_eq!(app.state().window_name(), "Tasks");
    assert_eq!(
        common::text_field(&app, "Name").value().as_deref(),
        Some("Write tests")
    );
    replace(&mut app, "Name", "Edited in the window");
    common::save_record(&mut app);
    common::wait_until(&mut app, "the save", |app| {
        app.state().is_settled() && !common::editing(app)
    });
    let reopen = |app: &mut App| {
        common::open_menu(app, "File");
        common::click(app, "Close");
        common::wait_until(app, "the file to close", |app| !app.state().is_open());

        // File > Open... opens the same chooser.
        common::show_open_file(app);
        choose(app, &folder.file());
        sign_in(app, fixture::PASSWORD);
        wait_open(app);
        assert_eq!(
            common::text_field(app, "Name").value().as_deref(),
            Some("Edited in the window")
        );
        assert!(app.state().error().is_none(), "{:?}", app.state().error());
    };
    reopen(&mut app);

    // Typing the saved text back must override a pending Set Field, even
    // though the editor now agrees with the page on disk.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Propose name");
    common::wait_until(&mut app, "the script's draft", |app| {
        app.state().is_settled()
            && common::text_field(app, "Name").value().as_deref() == Some("earlier script")
    });
    replace(&mut app, "Name", "Edited in the window");
    assert_eq!(
        common::text_field(&app, "Name").value().as_deref(),
        Some("Edited in the window")
    );
    common::save_edited_record(&mut app);
    reopen(&mut app);
}

#[test]
fn home_remembers_a_local_file_and_its_favorite_across_app_instances() {
    use egui_kittest::kittest::NodeT as _;

    let folder = Folder::new("home");
    let settings = folder.0.join("settings.json");
    let start = || {
        let settings = settings.clone();
        Harness::builder()
            .with_size(egui::vec2(720.0, 480.0))
            .renderer(common::renderer())
            .build_eframe(move |_| {
                OpenMakerApp::with_license_store(Box::new(clean_provider()), Box::new(Untouchable))
                    .with_settings_file(settings)
                    .with_home()
            })
    };
    let mut app = start();
    common::wait_for_label(&mut app, "No recent files");
    common::click(&mut app, "Open");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    // Closing returns to Home, where Recent lists the file. Its open
    // context menu takes the keys before the list: Return opens nothing.
    common::right_click(&mut app, "Tasks");
    app.key_press(egui::Key::Enter);
    app.run_steps(2);
    assert!(app.query_by_label("Add to Favorites").is_some());
    common::click(&mut app, "Add to Favorites");
    common::click(&mut app, "Favorites");
    common::wait_for_label(&mut app, "Tasks");
    drop(app);

    // Home opens on the list it showed last. With the keyboard focus in
    // the list, as Tab leaves it, Down selects the file and Return opens it.
    let mut app = start();
    common::wait_for_label(&mut app, "Tasks");
    let toggled = |app: &App, label: &str| app.get_by_label(label).accesskit_node().toggled();
    assert_eq!(
        toggled(&app, "Favorites"),
        Some(egui::accesskit::Toggled::True)
    );
    app.get_by_label("Favorite files").focus();
    app.run_steps(2);
    app.key_press(egui::Key::ArrowDown);
    app.run_steps(2);
    assert_eq!(toggled(&app, "Tasks"), Some(egui::accesskit::Toggled::True));
    app.key_press(egui::Key::Enter);
    app.run_steps(2);
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
}

/// New Script in a file on this computer, through the window: named in
/// the scripts pane, given a step and saved, the script is in the file on
/// disk once the window closes it, and in the Scripts menu when the file
/// is opened again, where it runs. Then a deleted script is gone from the
/// file.
#[test]
fn a_new_script_is_saved_in_a_file_on_this_computer_and_runs_after_reopening() {
    use common::workspace::{add_script_index, create_script, scripts_on_disk};
    let folder = Folder::new("new-script");
    let scripts = [fixture::script(1, "Greet", Vec::new())];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    add_script_index(&mut root, &scripts, 1);
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    create_script(
        &mut app,
        "Say Built",
        "Show Custom Dialog [ Title: \"Built\" ; Message: \"Made on this computer\" ]\n",
        "Show Custom Dialog",
    );
    common::click(&mut app, "Close Window");
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());

    let saved = scripts_on_disk(&folder.file());
    let names: Vec<(u64, &str)> = saved
        .scripts
        .iter()
        .map(|s| (s.id, s.name.as_str()))
        .collect();
    assert_eq!(names, [(1, "Greet"), (2, "Say Built")]);
    assert_eq!(
        saved
            .script(2)
            .unwrap()
            .steps
            .iter()
            .map(|s| s.opcode)
            .collect::<Vec<_>>(),
        [87]
    );

    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Say Built");
    common::wait_for_label(&mut app, "Made on this computer");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "Say Built finished", |app| {
        !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());

    // Deleting a script empties it in the file.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Script Workspace...");
    common::wait_for_label(&mut app, "Greet");
    for _ in 0..20 {
        app.step();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    app.get_by_label("Greet").click_secondary();
    common::wait_until(&mut app, "the context menu", |app| {
        app.query_by_label("Delete").is_some()
    });
    common::click(&mut app, "Delete");
    common::wait_for_label(
        &mut app,
        "Are you sure you want to permanently delete “Greet”?",
    );
    app.get_by_role_and_label(egui::Role::Button, "Delete")
        .click();
    common::wait_until(&mut app, "the deletion", |app| {
        app.query_by_label("Greet").is_none()
    });
    common::click(&mut app, "Close Window");
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());
    let saved = scripts_on_disk(&folder.file());
    let names: Vec<(u64, &str)> = saved
        .scripts
        .iter()
        .map(|s| (s.id, s.name.as_str()))
        .collect();
    assert_eq!(names, [(2, "Say Built")]);
}

/// A copy of a FileMaker Pro starter solution opens in the window with no
/// sign-in dialog, as FileMaker Pro opens it (File Options, local-files.md
/// 3.1). With `OM_STARTER_SHOT` naming a PNG, the opened window is saved.
#[test]
#[ignore = "requires OM_STARTER_FILE, a writable copy of a FileMaker Pro starter solution"]
fn a_starter_solution_opens_with_no_sign_in_dialog() {
    let path = PathBuf::from(std::env::var_os("OM_STARTER_FILE").expect("a file"));
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &path);
    common::wait_until(&mut app, "the file to open", |app| {
        assert!(
            app.query_by_label("Account Name").is_none(),
            "asked for an account"
        );
        app.state().is_open() && app.state().is_settled()
    });
    app.run_steps(10);
    // SVG icons are drawn on a background thread.
    common::wait_until(&mut app, "the icons", |app| !app.ctx.has_pending_images());
    if let Some(shot) = std::env::var_os("OM_STARTER_SHOT") {
        app.set_render_cursor(false);
        app.render().unwrap().save(shot).unwrap();
    }
}

/// An account whose password must be changed (211) is asked for a new one
/// (#157): a confirmation that does not match is caught in the dialog; the
/// new password, written as FileMaker writes it, opens the file, and opens
/// it again after it is closed, while the old one no longer does. With
/// `OM_CHANGE_SHOTS` naming a directory, the dialog is saved there.
#[test]
fn an_account_due_a_change_is_asked_for_a_new_password() {
    const NEW: &str = "fresh secret";
    let shots = std::env::var_os("OM_CHANGE_SHOTS").map(PathBuf::from);
    let folder = Folder::new("change");
    let mut app = app();
    let open_as = |app: &mut App, password: &str| {
        common::show_open_file(app);
        choose(app, &folder.file());
        common::wait_for_label(app, "Open “Tasks”");
        replace(app, "Account Name", fixture::NEWCOMER);
        common::fill(app, "Password", password);
        common::click(app, "OK");
    };
    open_as(&mut app, fixture::NEWCOMER_PASSWORD);
    common::wait_for_label(&mut app, "Change Password");
    if let Some(dir) = &shots {
        app.render()
            .unwrap()
            .save(dir.join("change-password-dialog.png"))
            .unwrap();
    }
    common::fill(&mut app, "New Password", NEW);
    common::fill(&mut app, "Confirm New Password", "something else");
    common::click(&mut app, "OK");
    common::wait_for_label(
        &mut app,
        "The new password and its confirmation do not match.",
    );
    assert!(!app.state().is_open());
    replace(&mut app, "Confirm New Password", NEW);
    common::click(&mut app, "OK");
    wait_open(&mut app);
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());

    // The old password is refused now; the new one opens the file.
    open_as(&mut app, fixture::NEWCOMER_PASSWORD);
    common::wait_for_label(
        &mut app,
        "The account name and password you entered cannot be used to access this file.",
    );
    replace(&mut app, "Password", NEW);
    common::click(&mut app, "OK");
    wait_open(&mut app);
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// File > Change Password… changes the open file's account's password
/// (#830): a wrong old password is refused in the dialog, the right one
/// changes it, and after the file is closed the old password no longer
/// opens it while the new one does. With `OM_CHANGE_MENU_SHOT` naming a
/// PNG, the dialog is saved.
#[test]
fn file_change_password_changes_the_accounts_password() {
    const NEW: &str = "a new secret";
    let folder = Folder::new("change-menu");
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Change Password...");
    common::wait_for_label(&mut app, "Old Password");
    if let Some(shot) = std::env::var_os("OM_CHANGE_MENU_SHOT") {
        app.render().unwrap().save(shot).unwrap();
    }
    common::fill(&mut app, "Old Password", "not it");
    common::fill(&mut app, "New Password", NEW);
    common::fill(&mut app, "Confirm New Password", NEW);
    common::click(&mut app, "OK");
    common::wait_for_label(
        &mut app,
        "The account name and password you entered cannot be used to access this file.",
    );
    replace(&mut app, "Old Password", fixture::PASSWORD);
    replace(&mut app, "New Password", NEW);
    replace(&mut app, "Confirm New Password", NEW);
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the dialog to close", |app| {
        app.query_by_label("Old Password").is_none()
    });
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());

    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    common::wait_for_label(
        &mut app,
        "The account name and password you entered cannot be used to access this file.",
    );
    replace(&mut app, "Password", NEW);
    common::click(&mut app, "OK");
    wait_open(&mut app);
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

#[test]
fn a_refused_password_asks_again_and_cancel_lets_the_file_go() {
    let folder = Folder::new("refused");
    let before = std::fs::read(folder.file()).unwrap();
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, "not the password");
    common::wait_for_label(
        &mut app,
        "The account name and password you entered cannot be used to access this file.",
    );
    assert!(!app.state().is_open());
    // The right password of an account in [Data Entry Only]: refused too,
    // saying why, and the dialog asks again.
    replace(&mut app, "Account Name", fixture::CLERK);
    common::fill(&mut app, "Password", fixture::CLERK_PASSWORD);
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the privilege refusal", |app| {
        app.query_by_label_contains("has a limit OpenMaker does not enforce yet")
            .is_some()
    });
    // An inactive account's right password: refused as FileMaker does.
    replace(&mut app, "Account Name", fixture::FORMER);
    common::fill(&mut app, "Password", fixture::FORMER_PASSWORD);
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the inactive account's refusal", |app| {
        app.query_by_label_contains("is inactive in this file")
            .is_some()
    });
    assert!(!app.state().is_open());
    assert_eq!(std::fs::read(folder.file()).unwrap(), before);
    // The file waits for an account; Cancel closes it for everyone else.
    common::click(&mut app, "Cancel");
    common::wait_until(&mut app, "the dialog to close", |app| {
        app.query_by_label("Open “Tasks”").is_none()
    });
    let mut other = clean_provider();
    let file = om_data::LocalFile {
        path: folder.file(),
        credentials: Some((fixture::ACCOUNT.into(), fixture::PASSWORD.to_owned().into())),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        app.step();
        match other.open_local(&file) {
            Ok(_) => break,
            Err(error) if error.code == Some(300) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the window kept the file"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => panic!("{error:?}"),
        }
    }
    other.close();
    assert_eq!(std::fs::read(folder.file()).unwrap(), before);
}

#[test]
fn a_file_that_is_not_a_filemaker_file_is_refused_unchanged() {
    let folder = Folder::new("not-fmp12");
    let path = folder.0.join("notes.fmp12");
    std::fs::write(&path, b"plain text, not a database").unwrap();
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &path);
    common::wait_until(&mut app, "the refusal", |app| app.state().error().is_some());
    let error = app.state().error().unwrap().to_owned();
    assert!(error.contains("not a FileMaker Pro 12 file"), "{error}");
    assert!(!app.state().is_open());
    assert_eq!(std::fs::read(&path).unwrap(), b"plain text, not a database");
}

/// Show Custom Dialog ["File routing"; text] with an OK button.
fn show(text: &str) -> om_scripts::ScriptStep {
    let mut step = om_scripts::ScriptStep::new(87);
    step.set_calculation(0, Some(&fixture::calc("\"File routing\"")));
    step.set_calculation(1, Some(&fixture::calc(text)));
    step.set_text(0, Some("OK"));
    step
}

/// Get File Exists at 65537 replaces the first value. A negative index
/// leaves both typed and scripted edits intact and gives 408 before
/// Revert, 102 after (script-runtime.md 13.6).
#[test]
fn a_local_data_file_result_wraps_to_the_first_stored_repetition() {
    use om_scripts::{flag, ScriptStep, StepData};

    let folder = Folder::new("wrapped-result");
    let exists = |field, index: &str| {
        let mut exists = ScriptStep::new(188);
        exists.flags |= flag::FILE_PATH;
        exists.set_data_leaf(
            StepData::PATH_STRING,
            Some(om_scripts::text_node(&[StepData::PATH_STRING], "$path")),
        );
        exists.set_field_spec(
            0,
            Some(om_scripts::FieldSpec::new(
                om_scripts::StoredKey::from_id(fixture::OCCURRENCE).unwrap(),
                om_scripts::StoredKey::from_id(field).unwrap(),
                0,
            )),
        );
        exists.set_calculation(10, Some(&fixture::calc(index)));
        exists
    };
    let negative = exists(fixture::NAME, "-65535");
    let mut revert = ScriptStep::new(51);
    revert.set_flag(flag::NO_INTERACT, true);
    let scripts = [fixture::script(
        1,
        "Check file",
        vec![
            fixture::on(86, true),
            fixture::set_variable("$path", "Get ( FilePath )"),
            // OpenMaker's Scripts menu leaves the editor. The Pro
            // trial used AppleScript and kept the editor active (13.6).
            fixture::set_variable(
                "$open",
                r#"Get ( ActiveRepetitionNumber ) & "/" & Get ( RecordOpenState )"#,
            ),
            exists(fixture::COUNT, "-1"),
            fixture::set_variable("$typed", r#"$open & "/" & Get ( LastError ) & "/" & Tasks::Name[2]"#),
            revert.clone(),
            exists(fixture::NAME, "65537"),
            fixture::set_variable("$result", "Get ( LastError ) & \"/\" & Tasks::Name"),
            fixture::set_field(fixture::NAME, "\"kept\""),
            negative.clone(),
            fixture::set_variable("$error", "Get ( LastError ) & \"/\" & Tasks::Name"),
            revert,
            negative,
            show("$typed & \"/\" & $result & \"/\" & $error & \"/\" & Get ( LastError ) & \"/\" & Tasks::Name"),
        ],
    )];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    fixture::set_field_repetitions(&mut root, fixture::TABLE, fixture::NAME, 2);
    add_name_repetitions(&mut root, 2);
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    // Only the later repetition uses the qualified editor label.
    common::fill(&mut app, "Tasks::Name", "7");
    run_and_read(
        &mut app,
        "Check file",
        "0/2/408/7/0/1/408/kept/102/Write tests",
    );
}

/// Save a Copy as [ `path` ; `kind` ] (37), the path a variable's.
#[cfg(target_os = "linux")]
fn save_a_copy(variable: &str, kind: u16) -> om_scripts::ScriptStep {
    use om_scripts::{flag, StepData};
    let mut step = om_scripts::ScriptStep::new(37);
    step.value = kind;
    step.flags |= flag::FILE_PATH;
    step.set_data_leaf(
        StepData::PATH_STRING,
        Some(om_scripts::text_node(&[StepData::PATH_STRING], variable)),
    );
    step
}

/// Save a Copy as from a local file's script: a copy and a compacted copy
/// of the file, each a file that opens, while a copy over an existing file
/// fails with 800. A missing destination folder leaves the draft unsaved
/// even with Create folders enabled. A clone stops the script.
#[cfg(target_os = "linux")]
#[test]
fn a_local_files_script_saves_copies_of_it() {
    use std::os::unix::fs::PermissionsExt;

    let folder = Folder::new("save-copy");
    std::fs::set_permissions(&folder.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    let made = |name: &str| folder.0.join(format!("{name}.fmp12"));
    let output = |name: &str| format!("\"file:{}\"", made(name).display());
    let mut missing = save_a_copy("$missing", 1);
    missing.flags |= om_scripts::flag::OPTION2; // Create folders
    let mut clone = save_a_copy("$clone", 3);
    clone.flags |= om_scripts::flag::OPTION2;
    let scripts = [fixture::script(
        1,
        "Copy",
        vec![
            fixture::on(86, true), // Set Error Capture [ On ]
            fixture::set_variable("$copy", &output("Copy")),
            fixture::set_variable("$compacted", &output("Compacted")),
            fixture::set_variable("$clone", &output("Clone/Clone")),
            fixture::set_variable("$missing", &output("Missing/Copy")),
            fixture::set_field(fixture::NAME, "\"pending\""),
            fixture::set_variable("$e", "Get ( LastError )"),
            missing,
            show("$e & \",\" & Get ( LastError )"),
            save_a_copy("$copy", 1),
            fixture::set_variable("$e", "Get ( LastError )"),
            save_a_copy("$compacted", 2),
            fixture::set_variable("$e", "$e & \",\" & Get ( LastError )"),
            save_a_copy("$copy", 2),
            show("$e & \",\" & Get ( LastError )"),
            clone,
        ],
    )];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::write_tree(&folder.file(), &root);
    let cert = rcgen::generate_simple_self_signed(vec!["OpenMaker".into()]).unwrap();
    let host = om_server::LocalHost::open(&folder.file(), cert.cert.pem().as_bytes()).unwrap();
    // Reads through views are answered through the test view too, and
    // checked against the file engine's (docs/server-storage.md 5, "Views").
    #[cfg(debug_assertions)]
    let host = host.checking_reads();
    let can_publish = match host.prepare_copy(&made("Copy"), om_data::CopyKind::Copy) {
        Ok(_) => true,
        Err(err)
            if err.kind() == std::io::ErrorKind::Unsupported
                && err
                    .to_string()
                    .starts_with("copy destinations require ext2") =>
        {
            false
        }
        Err(err) => panic!("prepare copy: {err}"),
    };
    assert!(host.close());
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    let before = std::fs::read(folder.file()).unwrap();
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Copy");
    common::wait_for_label(&mut app, "0,800");
    assert_eq!(std::fs::read(folder.file()).unwrap(), before);
    assert!(!folder.0.join("Missing").exists());
    common::click(&mut app, "OK");
    if !can_publish {
        common::wait_until(&mut app, "unsupported copy to stop", |a| {
            !a.state().script_running()
        });
        let stopped = app.state().error().unwrap_or_default();
        assert!(
            stopped.contains("Save a Copy as") && stopped.contains("not supported"),
            "{stopped}"
        );
        assert!(!made("Copy").exists() && !made("Compacted").exists());
        assert_eq!(std::fs::read(folder.file()).unwrap(), before);
        return;
    }
    common::wait_for_label(&mut app, "0,0,800");
    let decode = |name: &str| om_hbam::HbamFile::open(made(name)).map(|_| ());
    let copies = [decode("Copy"), decode("Compacted")];
    let copy_bytes = std::fs::read(made("Copy"));
    assert!(copies.iter().all(Result::is_ok), "{copies:?}");
    let saved = std::fs::read(folder.file()).unwrap();
    assert_ne!(saved, before);
    assert_eq!(saved, copy_bytes.unwrap());
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script to stop", |a| {
        !a.state().script_running()
    });
    let stopped = app.state().error().unwrap_or_default();
    assert!(
        stopped.contains("Save a Copy as") && stopped.contains("not supported"),
        "{stopped}"
    );
    assert!(!folder.0.join("Clone").exists());
}

/// A local file opens on the found set and record FileMaker Pro saved for
/// the layout's occurrence (file-metadata.md 11), and its OnFirstWindowOpen
/// script runs there: the window is on the record before its triggers run.
#[test]
fn a_local_files_opening_script_runs_on_the_record_it_was_closed_on() {
    use om_hbam::OwnedNode;
    let folder = Folder::new("saved-record");
    // The script then goes to Notes, which it has not shown, and to the
    // next record: Next counts from Notes' saved record.
    let opening = [fixture::script(
        1,
        "Opening",
        vec![
            show("Get ( RecordID ) & \":\" & Get ( FoundCount )"),
            fixture::go_to_layout(fixture::NOTES_LAYOUT),
            fixture::go_to_record(4),
            show("\"Notes \" & Get ( RecordID )"),
        ],
    )];
    let mut root = fixture::tree(&opening, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::add_tasks(&mut root, 3..=3);
    // Records 1 and 3 found, record 3 current.
    let mut found = om_hbam::RidList::new();
    found.insert(1);
    found.insert(3);
    let occurrence = om_hbam::slot::uint_segment(fixture::OCCURRENCE);
    root.put(
        &[&occurrence, &[7], &[1]],
        OwnedNode::list(
            Vec::new(),
            vec![
                OwnedNode::leaf([0x03], vec![1, 3]),
                found.to_node(vec![0x05]),
            ],
        ),
    );
    // Notes records 2 and 3, every record found, record 2 current.
    let notes = om_hbam::slot::uint_segment(fixture::NOTES);
    let mut ids = om_hbam::RidList::new();
    for id in 1..=3u64 {
        ids.insert(id);
        if id > 1 {
            root.put(
                &[
                    &notes,
                    &[5],
                    &om_hbam::serial::encode(id),
                    &om_hbam::slot::uint_segment(fixture::BODY),
                ],
                om_scripts::text_node(&[], &format!("Note {id}")),
            );
        }
    }
    root.put(&[&notes, &[0x0d]], ids.to_node(Vec::new()));
    root.put(&[&notes, &[0]], OwnedNode::leaf(Vec::new(), vec![1, 3]));
    let occurrence = om_hbam::slot::uint_segment(fixture::NOTES_OCCURRENCE);
    root.put(
        &[&occurrence, &[7], &[1]],
        OwnedNode::list(
            Vec::new(),
            vec![
                OwnedNode::leaf([0x03], vec![1, 2]),
                OwnedNode::list([0x05], Vec::new()),
                OwnedNode::leaf([0xff], Vec::new()),
            ],
        ),
    );
    // OnFirstWindowOpen runs script 1 (file-metadata.md 3.1; the members
    // after the default layout are optional).
    root.put(
        &[&[2], &[0x18]],
        OwnedNode::leaf(Vec::new(), vec![0, 0, 4, 3, 0, 0, 2, 1, 1, 0, 0]),
    );
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    common::wait_for_label(&mut app, "3:2");
    common::click(&mut app, "OK");
    common::wait_for_label(&mut app, "Notes 3");
    common::click(&mut app, "OK");
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// The walkthrough's sequence (#642) in OpenMaker alone: a window omits a
/// record, edits the next one and saves, the file closes and opens again on
/// that found set and record, which the window kept in the file
/// (file-metadata.md 11).
#[test]
fn a_local_file_reopens_on_the_found_set_and_record_it_was_closed_on() {
    use om_hbam::OwnedNode;
    let folder = Folder::new("kept-found");
    let scripts = [fixture::script(1, "Greet", Vec::new())];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::add_tasks(&mut root, 3..=3);
    // The table's data version, as every file has it.
    let table = om_hbam::slot::uint_segment(fixture::TABLE);
    root.put(
        &[&[3], &[0x10], &[5], &table, &[0xfb]],
        OwnedNode::leaf(Vec::new(), 1u32.to_be_bytes().to_vec()),
    );
    fixture::write_tree(&folder.file(), &root);
    let open = |app: &mut App| {
        common::open_menu(app, "File");
        common::click(app, "Open...");
        choose(app, &folder.file());
        sign_in(app, fixture::PASSWORD);
        wait_open(app);
    };
    let name = |app: &App| common::text_field(app, "Name").value();
    let mut app = app();
    open(&mut app);
    common::open_menu(&mut app, "Records");
    common::click(&mut app, "Omit Record");
    common::wait_until(&mut app, "Ship", |app| name(app).as_deref() == Some("Ship"));
    common::click(&mut app, "Next");
    common::wait_until(&mut app, "Task 3", |app| {
        name(app).as_deref() == Some("Task 3")
    });
    replace(&mut app, "Name", "Kept task");
    common::save_record(&mut app);
    common::wait_until(&mut app, "the save", |app| {
        app.state().is_settled() && !common::editing(app)
    });
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());

    open(&mut app);
    common::wait_until(&mut app, "the kept record", |app| {
        name(app).as_deref() == Some("Kept task")
    });
    assert_eq!(common::record_number(&app), "2");
    app.get_by_label("Found (Unsorted)");
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// The walkthrough's Quick Find route (#536) in OpenMaker alone: a first
/// Quick Find, for which the host builds the field's index, then File >
/// Close. The file opens again on that found set and record, as FileMaker
/// Pro 26.0.3 reopened a fresh Tasks copy by File > Close as by the close
/// button (#642's table, 2026-11-14).
#[test]
fn a_local_file_reopens_on_a_quick_finds_found_set_after_file_close() {
    use om_hbam::OwnedNode;
    let folder = Folder::new("quick-found");
    let scripts = [fixture::script(1, "Greet", Vec::new())];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::add_tasks(&mut root, 3..=5);
    let table = om_hbam::slot::uint_segment(fixture::TABLE);
    root.put(
        &[&[3], &[0x10], &[5], &table, &[0xfb]],
        OwnedNode::leaf(Vec::new(), 1u32.to_be_bytes().to_vec()),
    );
    fixture::write_tree(&folder.file(), &root);
    let open = |app: &mut App| {
        common::open_menu(app, "File");
        common::click(app, "Open...");
        choose(app, &folder.file());
        sign_in(app, fixture::PASSWORD);
        wait_open(app);
    };
    let name = |app: &App| common::text_field(app, "Name").value();
    let mut app = app();
    open(&mut app);
    replace(&mut app, "Quick Find", "Task");
    app.key_press(egui::Key::Enter);
    common::wait_until(&mut app, "the found set", |app| {
        app.query_by_label("Found (Unsorted)").is_some() && name(app).as_deref() == Some("Task 3")
    });
    common::click(&mut app, "Next");
    common::wait_until(&mut app, "Task 4", |app| {
        name(app).as_deref() == Some("Task 4")
    });
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());

    open(&mut app);
    common::wait_until(&mut app, "the kept record", |app| {
        name(app).as_deref() == Some("Task 4")
    });
    assert_eq!(common::record_number(&app), "2");
    app.get_by_label("Found (Unsorted)");
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// Several field placements stay in the layout draft, independently editable,
/// until explicit Save. Revert drops all additions without changing the file.
#[test]
fn consecutive_fields_are_drafts_until_save_and_survive_reopen() {
    use egui_kittest::kittest::NodeT as _;
    let folder = Folder::new("field-drafts");
    let path = folder.0.join("Drafts.fmp12");
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Create New...");
    common::click(&mut app, "Create");
    common::wait_for_label(&mut app, "Save As:");
    replace(&mut app, "Save As:", "Drafts.fmp12");
    replace(&mut app, "Where:", &folder.0.display().to_string());
    common::click(&mut app, "Save");
    common::wait_for_label(&mut app, "5 fields");
    for (name, count) in [("First", "6 fields"), ("Second", "7 fields")] {
        replace(&mut app, "Field Name", name);
        common::click(&mut app, "Create");
        common::wait_for_label(&mut app, count);
    }
    // Another base table deliberately reuses PrimaryKey's numeric field ID.
    common::click(&mut app, "Tables");
    replace(&mut app, "Table Name", "Auxiliary");
    common::click(&mut app, "Create");
    common::wait_for_label(&mut app, "2 tables defined in this file");
    common::click(&mut app, "Auxiliary");
    app.get_all_by_label("Fields").last().unwrap().click();
    app.run_steps(3);
    replace(&mut app, "Field Name", "Auxiliary Key");
    common::click(&mut app, "Create");
    common::wait_for_label(&mut app, "1 field");
    common::click(&mut app, "OK");
    // is_settled describes the loaded document, not the modal's asynchronous
    // schema commit. Until OK's reply closes Manage Database, its overlay
    // blocks Edit Layout even when the old document is already settled.
    common::wait_until(&mut app, "the schema committed and dialog closed", |app| {
        app.query_by_label("Database Table").is_none() && app.state().is_settled()
    });
    common::click(&mut app, "Edit Layout");
    common::wait_for_label(&mut app, "Layout canvas");
    common::click(&mut app, "Objects");
    common::click(&mut app, "New Layout / Report");
    common::wait_for_label(&mut app, "New Layout/Report");
    common::click(&mut app, "Show records from");
    app.get_all_by_label("Drafts").last().unwrap().click();
    app.run_steps(3);
    replace(&mut app, "Layout Name", "Entry Layout");
    common::click(&mut app, "Finish");
    // Finish closes the dialog at once and the new layout opens only after
    // the host's answer; until then the old layout is still settled on the
    // canvas, so wait for the layout bar to name the new one.
    common::wait_until(&mut app, "the new own-table layout", |app| {
        app.query_by_role_and_label(egui::Role::ComboBox, "Layout")
            .and_then(|layout| layout.value())
            .as_deref()
            == Some("Entry Layout")
            && app.state().is_settled()
            && app.query_by_label("Layout canvas").is_some()
    });
    common::click(&mut app, "Fields");
    app.get_by_label("Table: Drafts");
    assert!(app
        .query_by_role_and_label(egui::Role::Button, "Auxiliary Key")
        .is_none());
    // A later schema commit must refresh the visible field list without reopening.
    app.key_press_modifiers(
        egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
        egui::Key::D,
    );
    common::wait_for_label(&mut app, "Database Table");
    common::click(&mut app, "Database Table");
    app.get_all_by_label("Drafts").last().unwrap().click();
    app.run_steps(3);
    replace(&mut app, "Field Name", "Fresh");
    common::click(&mut app, "Create");
    common::wait_for_label(&mut app, "8 fields");
    common::click(&mut app, "OK");
    // Manage Database lists Fresh as a button too: until OK's reply closes
    // it, that row satisfies the sidebar check while the dialog's overlay
    // still takes the Field Tools click.
    common::wait_until(&mut app, "fresh sidebar definitions", |app| {
        app.query_by_label("Database Table").is_none()
            && app.state().is_settled()
            && app
                .query_by_role_and_label(egui::Role::Button, "Fresh")
                .is_some()
    });
    let saved = std::fs::read(&path).unwrap();
    let place = |app: &mut App, name: &str, top: f32| {
        common::click(app, "Field Tools");
        let origin = app.get_by_label("Layout canvas").rect().min + egui::vec2(22.0, 0.0);
        let from = origin + egui::vec2(115.0, top);
        let to = origin + egui::vec2(285.0, top + 24.0);
        app.event(egui::Event::PointerMoved(from));
        app.event(egui::Event::PointerButton {
            pos: from,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        app.step();
        for step in 1..=4 {
            app.event(egui::Event::PointerMoved(
                from + (to - from) * (step as f32 / 4.0),
            ));
            app.step();
        }
        app.event(egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        app.run_steps(3);
        common::click(app, "Field to Place");
        app.get_all_by_label(name).last().unwrap().click();
        app.run_steps(3);
        app.get_by_label(&format!("New field {name}"));
    };
    let sidebar_place = |app: &mut App, name: &str, top: f32| {
        common::click(app, "Fields");
        let from = app
            .get_by_role_and_label(egui::Role::Button, name)
            .rect()
            .center();
        let to = app.get_by_label("Layout canvas").rect().min + egui::vec2(22.0 + 115.0, top);
        app.event(egui::Event::PointerMoved(from));
        app.event(egui::Event::PointerButton {
            pos: from,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        app.step();
        for step in 1..=4 {
            app.event(egui::Event::PointerMoved(
                from + (to - from) * (step as f32 / 4.0),
            ));
            app.step();
        }
        app.event(egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        app.run_steps(3);
        app.get_by_label(&format!("New field {name}"));
    };
    for discarded in [true, false] {
        if discarded {
            place(&mut app, "First", 45.0);
            place(&mut app, "Second", 105.0);
        } else {
            sidebar_place(&mut app, "First", 45.0);
            sidebar_place(&mut app, "Second", 105.0);
            sidebar_place(&mut app, "PrimaryKey", 165.0);
        }
        app.get_all_by_label("Objects").last().unwrap().click();
        app.run_steps(3);
        app.get_by_label("New field First");
        app.get_by_label("New field Second");
        // Select and resize the earlier addition through the Inspector.
        common::click(&mut app, "Field - First (unsaved)");
        app.get_by_label("New Field Width")
            .set_value_accesskit(190.0);
        app.run_steps(3);
        assert_eq!(
            app.get_by_label("New Field Width")
                .accesskit_node()
                .numeric_value(),
            Some(190.0)
        );
        common::click(&mut app, "Field - Second (unsaved)");
        assert_eq!(
            app.get_by_label("New Field Width")
                .accesskit_node()
                .numeric_value(),
            Some(if discarded { 170.0 } else { 120.0 })
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            saved,
            "drawing and binding must not write"
        );
        if discarded {
            // Both commands must reach a selected draft, without touching its peer.
            common::open_menu(&mut app, "Edit");
            common::click(&mut app, "Clear");
            assert!(app.query_by_label("New field Second").is_none());
            app.get_by_label("New field First");
            place(&mut app, "Second", 105.0);
            common::click(&mut app, "Field - Second (unsaved)");
            app.key_press(egui::Key::Delete);
            app.run_steps(3);
            assert!(app.query_by_label("New field Second").is_none());
            app.get_by_label("New field First");
            place(&mut app, "Second", 105.0);
        }
        if discarded {
            common::open_menu(&mut app, "Layouts");
            common::click(&mut app, "Revert Layout");
            assert!(app.query_by_label("New field First").is_none());
            assert!(app.query_by_label("New field Second").is_none());
            assert_eq!(std::fs::read(&path).unwrap(), saved);
        }
    }
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::S);
    // Save Layout places the fields one at a time, rereading the layout
    // before sending the next: First and Second can show while PrimaryKey's
    // placement is still with the host, and Exit Layout would be refused.
    common::wait_until(&mut app, "all three fields saved", |app| {
        assert!(app.state().error().is_none(), "{:?}", app.state().error());
        !app.state().layout_unsaved()
            && app.state().is_settled()
            && app.query_by_label("New field First").is_none()
            && app.query_by_label("Field - First").is_some()
            && app.query_by_label("Field - Second").is_some()
    });
    common::click(&mut app, "Exit Layout");
    common::wait_until(&mut app, "Browse fields", |app| {
        common::find_text_field(app, "First").is_some()
            && common::find_text_field(app, "Second").is_some()
    });
    replace(&mut app, "First", "one");
    replace(&mut app, "Second", "two");
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    common::wait_until(&mut app, "record saved", |app| app.state().is_settled());
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "closed", |app| !app.state().is_open());
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::O);
    choose(&mut app, &path);
    common::wait_until(&mut app, "the file reopened", |app| {
        app.state().is_open() && app.state().is_settled()
    });
    common::click(&mut app, "Layout");
    common::click(&mut app, "Entry Layout");
    common::wait_until(&mut app, "reopened fields", |app| {
        app.state().is_settled() && common::find_text_field(app, "Second").is_some()
    });
    for (name, value) in [("First", "one"), ("Second", "two")] {
        assert_eq!(
            common::text_field(&app, name).value().as_deref(),
            Some(value)
        );
    }
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the reopened file closed", |app| {
        !app.state().is_open()
    });
    drop(app);
    let mut reader = clean_provider();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match reader.open_local(&om_data::LocalFile {
            path: path.clone(),
            credentials: None,
        }) {
            Ok(_) => break,
            Err(err) if err.code == Some(300) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(err) => panic!("reopen local file: {err:?}"),
        }
    }
    let layout = reader
        .layouts()
        .unwrap()
        .into_iter()
        .find(|l| l.name == "Entry Layout")
        .unwrap()
        .id;
    let geometry = reader.layout_geometry(layout).unwrap().unwrap();
    for (name, top, width) in [("First", 45.0, 190.0), ("Second", 105.0, 120.0)] {
        let field = geometry
            .objects
            .iter()
            .find(|object| object.field_name.as_deref() == Some(name))
            .unwrap();
        assert_eq!(
            (
                field.rect.left,
                field.rect.top,
                field.rect.width(),
                field.rect.height()
            ),
            (115.0, top, width, 44.0)
        );
    }
    let schema = reader.database_schema().unwrap();
    let own = schema.tables.iter().find(|t| t.name == "Drafts").unwrap();
    let other = schema
        .tables
        .iter()
        .find(|t| t.name == "Auxiliary")
        .unwrap();
    let own_key = own.fields.iter().find(|f| f.name == "PrimaryKey").unwrap();
    let other_key = other
        .fields
        .iter()
        .find(|f| f.name == "Auxiliary Key")
        .unwrap();
    assert_eq!(
        own_key.id, other_key.id,
        "the fixture must exercise colliding field IDs"
    );
    assert!(geometry
        .objects
        .iter()
        .any(|o| o.field_name.as_deref() == Some("PrimaryKey")));
    assert!(!geometry
        .objects
        .iter()
        .any(|o| o.field_name.as_deref() == Some("Auxiliary Key")));
    reader.close();
}

#[test]
fn variable_data_source_open_reports_file_errors_and_continues() {
    use om_hbam::OwnedNode;
    use om_scripts::{flag, ScriptStep, StepData};

    let folder = Folder::new("variable-source");
    let mut peer = fixture::tree(&[], true);
    fixture::add_local_accounts(&mut peer);
    fixture::write_tree(&folder.0.join("Peer.fmp12"), &peer);
    let outside = Folder::new("absolute-variable-source");
    let absolute_peer = outside.0.join("AbsolutePeer.fmp12");
    fixture::write_tree(&absolute_peer, &peer);

    let open = || {
        let mut step = ScriptStep::new(33);
        step.flags |= flag::FILE_REFERENCE | flag::OPTION;
        step.set_data_leaf(
            StepData::FILE_REFERENCES,
            Some(OwnedNode::leaf([StepData::FILE_REFERENCES], [1, 1])),
        );
        step
    };
    let script = |id, name, path: &str| {
        fixture::script(
            id,
            name,
            vec![
                fixture::on(86, true),
                fixture::set_variable("$$RelatedPath", &format!("{path:?}")),
                open(),
                fixture::set_variable("$openError", "Get ( LastError )"),
                show(&format!("\"{name}:\" & $openError")),
            ],
        )
    };
    let mut scripts = vec![
        script(1, "Unset", ""),
        script(2, "Missing", "file:Missing.fmp12"),
        script(3, "Relative", "file:Peer.fmp12"),
    ];
    let mut cases = vec![
        ("Unset", "Unset:802"),
        ("Missing", "Missing:100"),
        ("Relative", "Relative:0"),
    ];
    if cfg!(target_os = "macos") {
        let path = om_data::file_refs::local_file_path(&absolute_peer.canonicalize().unwrap());
        scripts.push(script(
            4,
            "Absolute",
            &path.replacen("file:", "filemac:", 1),
        ));
        cases.push(("Absolute", "Absolute:0"));
    }
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    root.put(
        &[&[32], &[5], &[1], &[16]],
        om_scripts::text_node(&[], "Peer"),
    );
    let mut paths = 1u32.to_be_bytes().to_vec();
    for text in ["", "", "$$RelatedPath"] {
        paths.extend(om_scsu::encode_counted(text));
    }
    root.put(&[&[32], &[5], &[1], &[0x82]], OwnedNode::leaf([], paths));
    fixture::write_tree(&folder.file(), &root);

    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    for (script, expected) in cases {
        common::open_menu(&mut app, "Scripts");
        common::click(&mut app, script);
        common::wait_until(&mut app, expected, |a| {
            a.query_by_label(expected).is_some() || a.state().error().is_some()
        });
        assert!(
            app.query_by_label(expected).is_some(),
            "{:?}",
            app.state().error()
        );
        common::click(&mut app, "OK");
        common::wait_until(&mut app, "script ended", |a| !a.state().script_running());
    }
}

/// A local file whose script performs a script of the file beside it,
/// through the window, with no server and no license: Root's data source
/// names Peer by a plain relative name. Peer's script runs in Peer's own
/// window and record, writes and commits there, and returns its result;
/// Root continues in its own window and record. Each write is in the file
/// that owns it, and both files are released when the window goes.
#[test]
fn a_local_files_script_performs_a_script_of_the_file_beside_it() {
    let folder = Folder::new("peer-script");
    let source = om_hbam::slot::uint_segment(0x8001);
    let mut call = fixture::perform_script(2);
    call.set_data_leaf(
        32,
        Some(om_data::runtime::OwnedNode::leaf([32], [2, 0x80, 0x01])),
    );
    call.set_calculation(0, Some(&fixture::calc("\"from Root\"")));
    let root_scripts = [
        fixture::script(
            1,
            "Call Peer",
            vec![
                call,
                show("Get ( ScriptResult ) & \"|\" & Get ( FileName ) & \"|\" & Name"),
            ],
        ),
        // The same id as Peer's script: never what the call runs.
        fixture::script(2, "Write here", vec![fixture::exit_with("\"WRONG ROOT\"")]),
    ];
    let mut root = fixture::tree(&root_scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    root.put(
        &[&[32], &[5], &source, &[16]],
        om_scripts::text_node(&[], "Peer"),
    );
    let mut reference = 1u32.to_be_bytes().to_vec();
    for text in ["file", "", "Peer"] {
        reference.extend(om_scsu::encode_counted(text));
    }
    root.put(
        &[&[32], &[5], &source, &[0x82]],
        om_hbam::OwnedNode::leaf(vec![], reference),
    );
    let root_path = folder.0.join("Root.fmp12");
    fixture::write_tree(&root_path, &root);
    let peer_scripts = [fixture::script(
        2,
        "Write here",
        vec![
            fixture::set_field(
                fixture::NAME,
                "Get ( ScriptParameter ) & \" in \" & Get ( FileName )",
            ),
            om_scripts::ScriptStep::new(75), // Commit Records/Requests.
            fixture::exit_with("Get ( FileName ) & \":\" & Name"),
        ],
    )];
    let mut peer = fixture::tree(&peer_scripts, true);
    fixture::add_local_accounts(&mut peer);
    let peer_path = folder.0.join("Peer.fmp12");
    fixture::write_tree(&peer_path, &peer);

    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &root_path);
    common::wait_for_label(&mut app, "Open “Root”");
    common::fill(&mut app, "Password", fixture::PASSWORD);
    common::click(&mut app, "OK");
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Call Peer");
    common::wait_until(&mut app, "the script's report", |a| {
        a.query_by_label("File routing").is_some() || a.state().error().is_some()
    });
    let expected = "Peer:from Root in Peer|Root|Write tests";
    assert!(
        app.query_by_label(expected).is_some(),
        "expected {expected}; error {:?}; labels {:?}",
        app.state().error(),
        app.query_all(egui_kittest::kittest::By::new().role(egui::Role::Label))
            .map(|n| n.value())
            .collect::<Vec<_>>()
    );
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script to end", |a| {
        !a.state().script_running()
    });
    assert_eq!(
        common::text_field(&app, "Name").value().as_deref(),
        Some("Write tests"),
        "Root's window keeps its own record"
    );
    drop(app);

    // Both files are free once the window is gone, each with its own write.
    let mut other = clean_provider();
    let read = |other: &mut NativeProvider, path: &Path| {
        let file = om_data::LocalFile {
            path: path.to_path_buf(),
            credentials: Some((fixture::ACCOUNT.into(), fixture::PASSWORD.to_owned().into())),
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match other.open_local(&file) {
                Ok(_) => break,
                Err(error) if error.code == Some(300) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the window kept the file"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("{error:?}"),
            }
        }
        let layout = other.layouts().unwrap()[0].id;
        let page = other.record_by_id(layout, 1).unwrap();
        let column = page.fields.iter().position(|f| f.name == "Name").unwrap();
        let name = page.records[0].values[column].clone();
        other.close();
        name
    };
    assert_eq!(
        read(&mut other, &peer_path).as_deref(),
        Some("from Root in Peer")
    );
    assert_eq!(read(&mut other, &root_path).as_deref(), Some("Write tests"));
}

#[cfg(unix)]
#[test]
fn close_current_uses_the_open_identity_after_a_cross_folder_alias() {
    let actual = Folder::new("close-current-real");
    let links = Folder::new("close-current-links");
    let mut tree = fixture::tree(
        &[fixture::script(
            1,
            "Close current",
            vec![om_scripts::ScriptStep::new(34)],
        )],
        true,
    );
    fixture::add_local_accounts(&mut tree);
    add_name_field(&mut tree);
    fixture::write_tree(&actual.file(), &tree);
    let alias = links.0.join("Launch.fmp12");
    std::os::unix::fs::symlink(actual.file(), &alias).unwrap();
    let before = std::fs::read(actual.file()).unwrap();
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &alias);
    common::wait_until(&mut app, "the account dialog", |a| {
        common::find_text_field(a, "Account Name").is_some()
    });
    common::fill(&mut app, "Password", fixture::PASSWORD);
    common::click(&mut app, "OK");
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Close current");
    common::wait_until(&mut app, "the current file to close", |a| {
        !a.state().is_open() || a.state().error().is_some()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    assert!(!app.state().is_open());
    drop(app);
    assert_eq!(std::fs::read(actual.file()).unwrap(), before);
}

/// One real local login supplies both the desktop script and an object hide
/// calculation. All files, credentials and the clock-derived status are synthetic.
/// Revert Transaction removes the records the transaction created, and
/// each window that showed one moves to a record that is there, whatever
/// it had pending on it (#307): one New Record made, one committed into
/// the transaction and edited after, and one a second window made. A
/// record an earlier transaction saved, with an edit pending in its
/// window, is not the reverted transaction's and keeps the edit. A field
/// a second transaction restores reads the restored value after Commit
/// Records, as FileMaker Pro's does, and Commit Transaction stores it
/// (script-runtime.md 13.10,
/// [#1889](https://github.com/OpenMaker-Dev/openmaker/issues/1889)).
/// Another window on the record reads the saved value meanwhile, as
/// FileMaker keeps a transaction to its window (8.5; inferred), and both
/// read it after the revert.
#[test]
fn local_transactions_revert_their_own_records_and_read_staged_values() {
    use egui_kittest::kittest::{By, NodeT};
    use om_scripts::{flag, ScriptStep};
    let folder = Folder::new("revert-transaction");
    let step = ScriptStep::new;
    let capture = fixture::on(86, true);
    // Open and Commit Transaction store the Commit's index in the script.
    let transaction = |id: u16, commit_at: u16| {
        let mut s = step(id);
        s.value = commit_at;
        s
    };
    let window = |id: u16, name: &str| {
        let mut s = step(id);
        if id == 123 {
            s.value = 1;
            s.flags |= flag::MENU_SELECTION;
        }
        s.set_calculation(0, Some(&fixture::calc(name)));
        s
    };
    let place = "Get ( RecordNumber ) & \"|\" & Get ( RecordID ) & \"|\" & Get ( FoundCount )";
    let restored = "Get ( LastError ) & \"/\" & Get ( TransactionOpenState ) & \"/\" & ( Tasks::Count = 1234567 )";
    let other = "Get ( RecordID ) & \"/\" & Tasks::Count";
    let scripts = [
        fixture::script(
            1,
            "Revert new",
            vec![
                capture.clone(),
                transaction(205, 4),
                step(7),
                step(207),
                transaction(206, 4),
                show(&format!("\"new:\" & {place}")),
            ],
        ),
        fixture::script(
            2,
            "Revert committed new",
            vec![
                capture.clone(),
                transaction(205, 6),
                step(7),
                step(75),
                fixture::set_field(fixture::NAME, "\"pending\""),
                step(207),
                transaction(206, 6),
                show(&format!("\"committed:\" & {place}")),
            ],
        ),
        fixture::script(
            3,
            "Revert another window's",
            vec![
                capture.clone(),
                fixture::set_variable("$main", "Get ( WindowName )"),
                transaction(205, 7),
                window(122, "\"B\""),
                step(7),
                window(123, "$main"),
                step(207),
                transaction(206, 7),
                window(123, "\"B\""),
                show(&format!("\"window:\" & {place}")),
                step(121),
            ],
        ),
        fixture::script(
            4,
            "Keep an earlier save",
            vec![
                capture.clone(),
                fixture::set_variable("$main", "Get ( WindowName )"),
                transaction(205, 6),
                window(122, "\"C\""),
                step(7),
                window(123, "$main"),
                transaction(206, 6),
                window(123, "\"C\""),
                fixture::set_field(fixture::NAME, "\"kept\""),
                window(123, "$main"),
                transaction(205, 12),
                step(207),
                transaction(206, 12),
                window(123, "\"C\""),
                step(75),
                show("\"saved:\" & Tasks::Name & \"|\" & Get ( FoundCount ) & \"|\" & Get ( LastError )"),
                step(121),
            ],
        ),
        fixture::script(
            5,
            "Restore in a second transaction",
            vec![
                capture.clone(),
                fixture::go_to_record(1),
                fixture::set_variable("$old", "Tasks::Count"),
                transaction(205, 6),
                fixture::set_field(fixture::COUNT, "1234567"),
                fixture::go_to_record(2),
                transaction(206, 6),
                fixture::go_to_record(1),
                fixture::set_variable("$set", "Tasks::Count = 1234567"),
                transaction(205, 14),
                fixture::set_field(fixture::COUNT, "$old"),
                fixture::set_variable("$field", restored),
                step(75),
                fixture::set_variable("$commit", restored),
                transaction(206, 14),
                show(&format!(
                    "\"restored:\" & $set & \"|\" & $field & \"|\" & $commit & \"|\" & {restored} & \"|\" & Tasks::Count"
                )),
            ],
        ),
        fixture::script(
            6,
            "Read in another window",
            vec![
                capture,
                fixture::set_variable("$main", "Get ( WindowName )"),
                fixture::go_to_record(1),
                window(122, "\"D\""),
                window(123, "$main"),
                transaction(205, 13),
                fixture::set_field(fixture::COUNT, "1234567"),
                step(75),
                fixture::set_variable("$a", "Tasks::Count"),
                window(123, "\"D\""),
                fixture::set_variable("$b", other),
                window(123, "$main"),
                step(207),
                transaction(206, 13),
                fixture::set_variable("$c", "Tasks::Count"),
                window(123, "\"D\""),
                show(&format!(
                    "\"other:\" & $a & \"|\" & $b & \"|\" & $c & \"|\" & {other}"
                )),
                step(121),
            ],
        ),
    ];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    // The two tasks stay; each window ends on the last, a record that is
    // there, not on the one that is gone (whose id would read 0).
    for (script, tag, expected) in [
        ("Revert new", "new:", "new:2|2|2"),
        ("Revert committed new", "committed:", "committed:2|2|2"),
        ("Revert another window's", "window:", "window:2|2|2"),
        ("Keep an earlier save", "saved:", "saved:kept|3|0"),
        (
            "Restore in a second transaction",
            "restored:",
            "restored:1|0/1/0|0/1/0|0/0/0|3",
        ),
        (
            "Read in another window",
            "other:",
            "other:1234567|1/3|3|1/3",
        ),
    ] {
        common::open_menu(&mut app, "Scripts");
        common::click(&mut app, script);
        let by = By::new().label_contains(tag);
        common::wait_until(&mut app, script, |a| {
            a.query_all(by.clone()).next().is_some()
        });
        let shown = app
            .query_all(by)
            .next()
            .unwrap()
            .accesskit_node()
            .value()
            .unwrap_or_default();
        assert_eq!(shown, expected, "{script}");
        common::click(&mut app, "OK");
        common::wait_until(&mut app, "the script's end", |a| {
            !a.state().script_running() && a.state().is_settled()
        });
        assert!(
            app.state().error().is_none(),
            "{script}: {:?}",
            app.state().error()
        );
    }
}

#[test]
fn local_login_account_facts_reach_a_script_and_layout_hide_calculation() {
    use om_hbam::slot::uint_segment;
    let folder = Folder::new("account-selectors");
    let report = "Get ( AccountType ) & \"|\" & Get ( AccountPasswordDaysRemaining )";
    let mut show = om_scripts::ScriptStep::new(87);
    show.set_calculation(0, Some(&fixture::calc("\"Account facts\"")));
    show.set_calculation(1, Some(&fixture::calc(report)));
    show.set_text(0, Some("OK"));
    let mut tree = fixture::tree(&[fixture::script(1, "Account facts", vec![show])], true);
    fixture::add_local_accounts(&mut tree);
    add_name_field(&mut tree);
    let today = om_data::host::session::today(om_provider::local_utc_offset());
    let (year, month, day) = today.ymd();
    let encoded = 0x800000 | ((year as u32) << 10) | (month << 6) | day;
    tree.put(
        &[&[23], &[1], &[5], &[2], &[0x0a]],
        om_hbam::OwnedNode::leaf(
            Vec::new(),
            vec![
                5,
                (encoded >> 16) as u8,
                (encoded >> 8) as u8,
                encoded as u8,
                0x80,
                0,
            ],
        ),
    );
    tree.put(
        &[&[23], &[2], &[5], &[1], &[0x0c]],
        om_hbam::OwnedNode::leaf(Vec::new(), vec![0, 10]),
    );
    let hide = fixture::calc("Get ( AccountPasswordDaysRemaining ) = 10")
        .polish
        .unwrap();
    tree.put(
        &[
            &[4],
            &[5],
            &uint_segment(fixture::LAYOUT),
            &[5],
            &[1],
            &uint_segment(141),
            &[6],
        ],
        om_hbam::OwnedNode::leaf(Vec::new(), hide),
    );
    fixture::write_tree(&folder.file(), &tree);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    common::wait_until(&mut app, "local file and layout", |app| {
        app.state().is_open() && app.state().is_settled()
    });
    app.run_steps(8);
    assert!(
        common::find_text_field(&app, "Name").is_none(),
        "known 10-day deadline hides the field"
    );
    assert!(
        app.query_by_label("Undetermined field").is_none(),
        "the deadline was known"
    );
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Account facts");
    common::wait_for_label(&mut app, "FileMaker File|10");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "account script finished", |app| {
        !app.state().script_running()
    });
}

/// Send Mail by SMTP from a desktop script (#89): the message reaches the
/// server the step names, and a refused password is 1501.
#[test]
fn send_mail_sends_through_the_steps_smtp_server() {
    let (smtp, sessions) = fixture::smtp_server(fixture::smtp_sent_then_refused());
    let folder = Folder::new("smtp");
    let scripts = [fixture::script(
        1,
        "Mail",
        vec![
            fixture::on(86, true),
            fixture::smtp_mail(smtp, false),
            fixture::set_variable("$sent", "Get ( LastError )"),
            fixture::smtp_mail(smtp, true),
            show("$sent & \"/\" & Get ( LastError )"),
        ],
    )];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Mail");
    common::wait_for_label(&mut app, "0/1501");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script's end", |app| {
        !app.state().script_running()
    });
    let sessions = sessions.join().unwrap();
    let sent = sessions[0].concat();
    assert!(sent.contains("RCPT TO:<kim@example.org>\r\n"), "{sent}");
    assert!(sent.contains("\r\nSubject: Weekly report\r\n"), "{sent}");
}

/// Tasks::Note, looked up from Notes::Body through Tasks::Name =
/// Notes::Task (relationship 1), in the local Tasks file: note 1 "Hi" is
/// Ship's (task 2), note 2 "w" is Write tests' (task 1), and both tasks'
/// Note holds a stale "old". With `styled`, task 2's Name is stored with a
/// style subtree, as a value with character styles is.
const RELOOKUP_NOTE: u64 = 9;

fn relookup_file(folder: &Folder, scripts: &[om_scripts::Script], styled: bool) {
    use om_data::field_options::{Lookup, NoMatch};
    use om_hbam::slot::uint_segment;
    use om_hbam::{serial, OwnedNode, RidList};
    let mut root = fixture::tree(scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    let (table, task) = (fixture::TABLE, fixture::TASK);
    fixture::add_field(&mut root, fixture::NOTES, task, "Task", 1, 1, 0, 0, 0);
    // Option 0x400: a looked-up value (auto-entry.md, Lookups).
    fixture::add_field(&mut root, table, RELOOKUP_NOTE, "Note", 1, 1, 0, 0x400, 0);
    let lookup = Lookup {
        from: fixture::OCCURRENCE,
        to: fixture::NOTES_OCCURRENCE,
        copied: fixture::BODY,
        copy_empty: false,
        no_match: NoMatch::DoNotCopy,
    };
    let (tasks, notes) = (uint_segment(fixture::TABLE), uint_segment(fixture::NOTES));
    root.put(
        &[&tasks, &[3], &[5], &uint_segment(RELOOKUP_NOTE), &[8]],
        OwnedNode::leaf(Vec::new(), lookup.encode().unwrap()),
    );
    fixture::add_relationship(
        &mut root,
        1,
        (fixture::OCCURRENCE, fixture::NAME),
        0,
        (fixture::NOTES_OCCURRENCE, fixture::TASK),
    );
    let cells: [(&[u8], u64, u64, &str); 5] = [
        (&notes, 1, fixture::TASK, "Ship"),
        (&notes, 2, fixture::BODY, "w"),
        (&notes, 2, fixture::TASK, "Write tests"),
        (&tasks, 1, RELOOKUP_NOTE, "old"),
        (&tasks, 2, RELOOKUP_NOTE, "old"),
    ];
    for (table, record, field, text) in cells {
        root.put(
            &[table, &[5], &serial::encode(record), &uint_segment(field)],
            om_scripts::text_node(&[], text),
        );
    }
    if styled {
        // A chunked value beside a style subtree `ff`, in place of the
        // plain value (calc-values.md, implementation notes).
        root.put(
            &[
                &tasks,
                &[5],
                &serial::encode(2),
                &uint_segment(fixture::NAME),
            ],
            OwnedNode::list(
                Vec::new(),
                vec![
                    om_scripts::text_node(&[1], "Ship"),
                    OwnedNode::list(vec![0xff], Vec::new()),
                ],
            ),
        );
    }
    let ids: RidList = (1..=2).collect();
    root.put(&[&notes, &[0x0d]], ids.to_node(Vec::new()));
    root.put(&[&notes, &[0]], OwnedNode::leaf(Vec::new(), vec![1, 2]));
    fixture::write_tree(&folder.file(), &root);
}

/// `text` compiled in the Tasks context with Tasks::Note and Notes::Task
/// named.
fn relookup_calc(text: &str) -> om_scripts::Calculation {
    let mut names = fixture::names();
    names.add_field(fixture::NOTES, fixture::TASK, "Task");
    names.add_field(fixture::TABLE, RELOOKUP_NOTE, "Note");
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(fixture::OCCURRENCE);
    let compiled = om_formula::compile(text, &ctx).unwrap();
    om_scripts::Calculation::new(
        Some(om_formula::formatted::encode(&compiled.tokens)),
        om_formula::polish::encode(&compiled.expr),
    )
}

/// Relookup Field Contents [No dialog; Tasks::`field`].
fn relookup_step(field: u64) -> om_scripts::ScriptStep {
    let mut relookup = om_scripts::ScriptStep::new(40);
    relookup.set_flag(om_scripts::flag::NO_INTERACT, true);
    relookup.set_field_spec(
        0,
        Some(om_scripts::FieldSpec::new(
            om_scripts::StoredKey::from_id(fixture::OCCURRENCE).unwrap(),
            om_scripts::StoredKey::from_id(field).unwrap(),
            0,
        )),
    );
    relookup
}

/// Run script `name` of the open file and read its dialog `expected`.
fn run_and_read(app: &mut App, name: &str, expected: &str) {
    common::open_menu(app, "Scripts");
    common::click(app, name);
    common::wait_for_label(app, expected);
    common::click(app, "OK");
    common::wait_until(app, "the script's end", |app| !app.state().script_running());
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// Relookup Field Contents [No dialog; Tasks::Name] copies every found
/// record's lookup again (#87), the match field keeping its value and the
/// window its record.
#[test]
fn relookup_field_contents_copies_each_found_records_lookup_again() {
    let folder = Folder::new("relookup");
    let report = "GetNthRecord ( Tasks::Note ; 1 ) & \",\" & GetNthRecord ( Tasks::Note ; 2 ) \
                  & \"/\" & Get ( LastError ) & \"/\" & Tasks::Name";
    let mut shown = show("\"\"");
    shown.set_calculation(1, Some(&relookup_calc(report)));
    // A Name the open transaction holds is not written over with the
    // stored one: Relookup refuses it (3), which fails the transaction
    // (script-runtime.md 8.4), so the block ends reverted and Tasks::Name
    // reads its stored value again.
    let mut held_report = show("\"\"");
    held_report.set_calculation(
        1,
        Some(&relookup_calc(
            "\"held:\" & Get ( LastError ) & \"/\" & Tasks::Name",
        )),
    );
    let transaction = |id: u16, commit_at: u16| {
        let mut step = om_scripts::ScriptStep::new(id);
        step.value = commit_at;
        step
    };
    let scripts = [
        fixture::script(1, "Relookup", vec![relookup_step(fixture::NAME), shown]),
        fixture::script(
            2,
            "Held",
            vec![
                fixture::on(86, true),
                transaction(205, 4),
                fixture::set_field(fixture::NAME, "\"new key\""),
                relookup_step(fixture::NAME),
                transaction(206, 4),
                held_report,
            ],
        ),
    ];
    relookup_file(&folder, &scripts, false);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    // Each task's note, the step's error, and the record the window was on.
    run_and_read(&mut app, "Relookup", "w,Hi/0/Write tests");
    run_and_read(&mut app, "Held", "held:3/Write tests");
}

/// What Relookup Field Contents refuses writes no record: a field no
/// lookup matches through, and a match field one record stores with
/// character styles, which writing its text back would drop. Both are 3,
/// both notes stay "old", and the window holds nothing uncommitted. (A
/// match field that enters its own value is refused by the rules'
/// `relookup_target`, tested there.)
#[test]
fn relookup_field_contents_writes_nothing_it_refuses() {
    let folder = Folder::new("relookup-refused");
    let report = "$count & \"/\" & Get ( LastError ) & \"/\" & GetNthRecord ( Tasks::Note ; 1 ) \
                  & \",\" & GetNthRecord ( Tasks::Note ; 2 ) & \"/\" & Get ( RecordOpenState )";
    let mut shown = show("\"\"");
    shown.set_calculation(1, Some(&relookup_calc(report)));
    let scripts = [fixture::script(
        1,
        "Refused",
        vec![
            fixture::on(86, true),
            relookup_step(fixture::COUNT),
            fixture::set_variable("$count", "Get ( LastError )"),
            relookup_step(fixture::NAME),
            shown,
        ],
    )];
    relookup_file(&folder, &scripts, true);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    run_and_read(&mut app, "Refused", "3/3/old,old/0");
}

/// Records > Relookup Field Contents runs the step with its dialog on the
/// field entered (#87): Cancel relooks up nothing, and OK copies each found
/// record's lookup again. With no field entered, or typing in the record,
/// the item is off.
#[test]
fn the_records_menu_relooks_up_through_the_field_entered() {
    use egui_kittest::kittest::NodeT as _;
    use om_scripts::relookup::{message, MENU_PATH};
    let folder = Folder::new("relookup-menu");
    let mut shown = show("\"\"");
    shown.set_calculation(
        1,
        Some(&relookup_calc(
            "GetNthRecord ( Tasks::Note ; 1 ) & \",\" & GetNthRecord ( Tasks::Note ; 2 )",
        )),
    );
    relookup_file(&folder, &[fixture::script(1, "Notes", vec![shown])], false);
    let mut app = app();
    common::show_open_file(&mut app);
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    let [menu, item] = MENU_PATH;
    common::open_menu(&mut app, menu);
    common::wait_for_label(&mut app, item);
    assert!(app.get_by_label(item).accesskit_node().is_disabled());
    app.key_press(egui::Key::Escape);
    app.run_steps(2);
    let relookup = |app: &mut App, answer: &str| {
        app.get_all_by_role_and_label(egui::Role::TextInput, "Name")
            .next()
            .unwrap()
            .click();
        app.run_steps(2);
        common::open_menu(app, menu);
        common::click(app, item);
        common::wait_for_label(app, &message("Name", 2));
        common::click(app, answer);
        common::wait_until(app, "the step's end", |app| !app.state().script_running());
        assert!(app.state().error().is_none(), "{:?}", app.state().error());
    };
    relookup(&mut app, "Cancel");
    run_and_read(&mut app, "Notes", "old,old");
    relookup(&mut app, "OK");
    run_and_read(&mut app, "Notes", "w,Hi");
    // Typing in the frame of the click (one raw input batch: the
    // harness's queued events take a frame each) opens no dialog and runs
    // nothing. (`run_step` checks the item again at dispatch; this harness
    // does not show the frame order that would reach that check.)
    app.get_all_by_role_and_label(egui::Role::TextInput, "Name")
        .next()
        .unwrap()
        .click();
    app.run_steps(2);
    common::open_menu(&mut app, menu);
    common::wait_for_label(&mut app, item);
    let at = app.get_by_label(item).rect().center();
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    app.input_mut()
        .events
        .extend([egui::Event::PointerMoved(at), button(true)]);
    app.step();
    app.input_mut()
        .events
        .extend([egui::Event::Text("y".into()), button(false)]);
    app.run_steps(6);
    assert!(app.query_by_label(&message("Name", 2)).is_none());
    assert!(!app.state().script_running());
    // Typed in, the record has something to commit, which the step would
    // commit past the field's triggers (#624): the item is off.
    app.event(egui::Event::Text("x".into()));
    app.run_steps(2);
    common::open_menu(&mut app, menu);
    common::wait_for_label(&mut app, item);
    assert!(app.get_by_label(item).accesskit_node().is_disabled());
    app.key_press(egui::Key::Escape);
    app.run_steps(2);
}

/// A folder of its own holding a copy of a given file as `Tasks.fmp12`,
/// removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn copy(original: &Path) -> Self {
        let dir = std::env::temp_dir().join(format!("om-gui-local-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(original, dir.join(fixture::FILE)).expect("copy the probe file");
        Self(dir)
    }

    fn file(&self) -> PathBuf {
        self.0.join(fixture::FILE)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// With `OM_SCREENSHOTS` set to a folder, render the window there.
fn shot(app: &mut App, name: &str) {
    let Some(dir) = std::env::var_os("OM_SCREENSHOTS") else {
        return;
    };
    app.run_steps(2);
    app.set_render_cursor(false);
    let image = app.render().expect("offscreen render");
    image
        .save(Path::new(&dir).join(format!("{name}.png")))
        .expect("write png");
}

/// Select the only step of the script named `script` in the Script
/// Workspace, whose line starts with `line`, render the workspace as
/// `screenshot` if given, and open the step's Step Options.
fn step_options(app: &mut App, script: &str, line: &str, title: &str, screenshot: Option<&str>) {
    // Cancelling Step Options restores editor focus. Click the catalog
    // pane before typing so its search, rather than New Step, gets the text.
    common::click(app, "Search Scripts");
    replace(app, "Search Scripts", script);
    common::click(app, script);
    common::wait_until(app, line, |app| app.query_by_label_contains(line).is_some());
    app.get_by_label_contains(line).click();
    app.run_steps(2);
    if let Some(name) = screenshot {
        shot(app, name);
    }
    common::click(app, "Step Options");
    common::wait_for_label(app, title);
}

/// The step catalog's maps of the steps added in FileMaker 21-26
/// (script-steps.md 12, #149) as the Script Workspace shows them, on the
/// FileMaker-written probe file those maps were measured on: a copy of the
/// Tasks starter (account Admin, empty password) into which FileMaker
/// Server's FMUpgradeTool wrote one script per step and choice. A scratch
/// copy opens through File > Open. Go to List of Records ("P149 228b")
/// shows its record ids from calculation slot 7, its layout, and its new
/// window (flag `0x20000` with the window's slots) as a row kept as stored;
/// Create PDF ("P149 243a") shows its compound PDF options kept as stored.
/// No script runs and nothing is saved: each dialog is cancelled, and the
/// copy's bytes are the same after the file closes.
///
/// With `OM_SCREENSHOTS` set to a folder, three states are rendered there.
/// They show OpenMaker's own window as it is now, not FileMaker Pro's and
/// not a comparison with an earlier build.
#[test]
#[ignore = "requires OM_STEP_PROBE_FILE: a FileMaker-written copy of the Tasks starter (account Admin, empty password) holding the probe scripts \"P149 228b\" and \"P149 243a\""]
fn the_script_workspace_shows_new_steps_of_a_filemaker_written_probe_file() {
    let original = PathBuf::from(
        std::env::var_os("OM_STEP_PROBE_FILE").expect("OM_STEP_PROBE_FILE names the probe file"),
    );
    let original_bytes = std::fs::read(&original).expect("read the probe file");
    let scratch = Scratch::copy(&original);
    let before = std::fs::read(scratch.file()).unwrap();
    let mut app = Harness::builder()
        .with_size(egui::vec2(1672.0, 900.0))
        .renderer(common::renderer())
        .build_eframe(|_cc| {
            OpenMakerApp::with_license_store(Box::new(clean_provider()), Box::new(Untouchable))
        });
    common::show_open_file(&mut app);
    choose(&mut app, &scratch.file());
    sign_in(&mut app, "");
    common::wait_until(&mut app, "the probe file", |app| {
        app.state().is_open() && app.state().is_settled()
    });
    // The measured probe opens on trigger-free Task Details. Other layouts
    // have enter scripts, so refuse to proceed from an unexpected layout.
    assert_eq!(
        app.get_by_label("Layout").value().as_deref(),
        Some("Task Details")
    );
    assert!(!app.state().script_running());
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Script Workspace...");
    common::wait_for_label(&mut app, "Search Scripts");

    step_options(
        &mut app,
        "P149 228b",
        "Line 1: Go to List of Records",
        "\"Go to List of Records\" Options",
        Some("520-probe-workspace-go-to-list-of-records"),
    );
    assert_eq!(
        common::text_field(&app, "List of Record IDs")
            .value()
            .as_deref(),
        Some("\"228b_Calculation\"")
    );
    assert_eq!(
        common::text_field(&app, "Layout").value().as_deref(),
        Some("Task List")
    );
    assert!(app.query_by_label("New Window:").is_some());
    assert_eq!(app.query_all_by_label("Kept as stored").count(), 1);
    shot(&mut app, "520-probe-go-to-list-of-records-options");
    common::click(&mut app, "Cancel");

    step_options(
        &mut app,
        "P149 243a",
        "Line 1: Create PDF",
        "\"Create PDF\" Options",
        None,
    );
    assert!(app.query_by_label("PDF Options:").is_some());
    assert_eq!(app.query_all_by_label("Kept as stored").count(), 1);
    shot(&mut app, "520-probe-create-pdf-options");
    common::click(&mut app, "Cancel");

    common::click(&mut app, "Close Window");
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());
    assert_eq!(
        std::fs::read(scratch.file()).unwrap(),
        before,
        "the copy is unchanged"
    );
    assert_eq!(
        std::fs::read(&original).unwrap(),
        original_bytes,
        "the probe file is unchanged"
    );
}

/// A row shown while held has no stored version. Committing the new row
/// without further edits must refresh that page before the next edit.
#[test]
fn a_committed_untouched_new_record_can_be_edited_in_its_window() {
    use egui::Role;
    use egui_kittest::kittest::By;
    use om_hbam::slot::uint_segment;
    use om_scripts::ScriptStep;

    let folder = Folder::new("untouched-new-record");
    let mut second = ScriptStep::new(122);
    second.set_calculation(0, Some(&fixture::calc("\"Item Detail\"")));
    let scripts = [fixture::script(
        1,
        "Start item",
        vec![second, ScriptStep::new(7)],
    )];
    let mut root = fixture::tree(&scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::set_field_options(&mut root, fixture::TABLE, fixture::NAME, 4);
    root.put(
        &[
            &uint_segment(fixture::TABLE),
            &[3],
            &[5],
            &uint_segment(fixture::NAME),
            &[0x0d],
        ],
        om_scripts::text_node(&[], "Default"),
    );
    fixture::write_tree(&folder.file(), &root);

    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Start item");

    let title = By::new().role(Role::TextInput).label("Name");
    common::wait_until(&mut app, "the held item in its new window", |a| {
        a.state().window_name() == "Item Detail"
            && a.state().is_settled()
            && a.query_all(title.clone())
                .any(|field| field.value().as_deref() == Some("Default"))
    });

    let stored = |value: &str| {
        let file = om_hbam::HbamFile::open(folder.file()).unwrap();
        let tree = file.key_tree().unwrap();
        om_hbam::record::records(&tree, fixture::TABLE)
            .into_iter()
            .any(|row| {
                row.cells
                    .get(&fixture::NAME)
                    .and_then(|cell| cell.text())
                    .and_then(Result::ok)
                    .as_deref()
                    == Some(value)
            })
    };
    assert!(!stored("Default"), "the versionless row is still held");
    common::save_record(&mut app);
    common::wait_until(&mut app, "the untouched record commit", |a| {
        a.state().is_settled() && a.state().record_edit_state().is_none() && stored("Default")
    });

    app.query_all(title.clone())
        .find(|field| field.value().as_deref() == Some("Default"))
        .unwrap()
        .click();
    app.run_steps(3);
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.event(egui::Event::Text("Edited".into()));
    common::wait_until(&mut app, "the typed draft", |a| {
        a.state().record_edit_state() == Some(false)
    });
    common::save_record(&mut app);
    common::wait_until(&mut app, "the post-create save to settle", |a| {
        a.state().is_settled()
    });
    assert!(stored("Edited"), "the next edit must reach the stored row");
}

const MEMO: u64 = 30;

/// The Tasks file with a blank Text field `Memo` (Minimal indexing, no
/// validation) whose replacing auto-entry is
/// `If ( IsEmpty ( Self ) ; "Draft" ; Self )`, drawn above `Name` so Tab
/// goes from one to the other; open in Browse mode on record 1 of 2.
/// `on_save`: Memo's OnObjectSave shows "saved [Memo] RecordOpenState".
fn open_blank_self_default(tag: &str, on_save: bool) -> (Folder, App) {
    use fixture::{OCCURRENCE, TABLE};
    use om_hbam::slot::uint_segment;
    use om_layout::{encode, Rect};

    let folder = Folder::new(tag);
    let mut names = fixture::names();
    names.add_field(TABLE, MEMO, "Memo");
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(OCCURRENCE);
    let report = om_formula::compile(
        r#""saved [" & Tasks::Memo & "] " & Get ( RecordOpenState )"#,
        &ctx,
    )
    .unwrap();
    let mut show = show(r#""""#);
    show.set_calculation(
        1,
        Some(&om_scripts::Calculation::new(
            Some(om_formula::formatted::encode(&report.tokens)),
            om_formula::polish::encode(&report.expr),
        )),
    );
    let mut root = fixture::tree(
        &[
            fixture::script(1, "Greet", Vec::new()),
            fixture::script(2, "Report on save", vec![show]),
        ],
        true,
    );
    fixture::add_local_accounts(&mut root);
    fixture::add_field(&mut root, TABLE, MEMO, "Memo", 1, 1, 0, 0x8000_0088, 0);
    fixture::add_formula(
        &mut root,
        &names,
        (TABLE, OCCURRENCE),
        MEMO,
        5,
        r#"If ( IsEmpty ( Self ) ; "Draft" ; Self )"#,
    );
    let alias = om_hbam::serial::decode(&uint_segment(OCCURRENCE)).unwrap();
    let objects = [(1, MEMO, 20.0), (2, fixture::NAME, 50.0)].map(|(key, field, top)| {
        let bounds = Rect {
            top,
            left: 10.0,
            bottom: top + 20.0,
            right: 210.0,
            ..Default::default()
        };
        encode::field_object(key, &bounds, alias, field)
    });
    put_tasks_layout(&mut root, encode::append_to_store(&[], &[1, 2], &objects));
    if on_save {
        common::add_object_triggers(
            &mut root,
            fixture::LAYOUT,
            1,
            &[(om_data::runtime::TriggerEvent::ObjectSave, 2)],
        );
    }
    fixture::write_tree(&folder.file(), &root);

    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    (folder, app)
}

fn memo(app: &App) -> String {
    common::text_field(app, "Memo").value().unwrap_or_default()
}

fn tab_to_name(app: &mut App) {
    app.key_press(egui::Key::Tab);
    common::wait_until(app, "Tab to Name", |app| {
        common::text_field(app, "Name").is_focused()
    });
}

/// Wait until the text typed into the closed record is the record's edit.
/// Typing asks the worker to prepare the edit (lock the record), and until
/// it answers the record counts nothing unsaved. Tab moves the focus
/// meanwhile and only holds the field's exit, so `Name` having the focus
/// says nothing of the answer
/// ([#2092](https://github.com/OpenMaker-Dev/openmaker/issues/2092)).
fn wait_for_typed_edit(app: &mut App) {
    common::wait_until(app, "the typed edit's preparation", |app| {
        assert!(app.state().error().is_none(), "{:?}", app.state().error());
        common::unsaved(app) && app.state().is_settled()
    });
}

/// Type a character and delete it in one frame (the harness's queued
/// events would each take a frame): the record stays closed.
fn type_and_delete_in_memo(app: &mut App) {
    common::text_field(app, "Memo").focus();
    app.run_steps(2);
    let backspace = |pressed| egui::Event::Key {
        key: egui::Key::Backspace,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    app.input_mut().events.extend([
        egui::Event::Text("x".into()),
        backspace(true),
        backspace(false),
    ]);
    app.run_steps(2);
    assert_eq!(memo(app), "");
    assert!(!common::editing(app));
}

/// Wait until the record, open with an edit when the input went in, is
/// saved: nothing is left unsaved and `Memo` reads `Draft`. A commit that
/// left the default out would leave it unsaved. Called right after the
/// input, unstepped.
///
/// The save itself need not be seen in flight: a frame takes the worker's
/// answers until none is left, so a save the commit sends while the frame
/// takes them can end in the same frame
/// ([#2079](https://github.com/OpenMaker-Dev/openmaker/issues/2079)).
fn wait_for_saved_default(app: &mut App, what: &str) {
    assert!(common::unsaved(app), "the record is not open before {what}");
    common::wait_until(app, what, |app| {
        assert!(app.state().error().is_none(), "{:?}", app.state().error());
        !common::editing(app) && app.state().is_settled() && memo(app) == "Draft"
    });
}

/// Ctrl+Down or Ctrl+Up to record `number`.
fn move_to_record(app: &mut App, key: egui::Key, number: &str) {
    app.key_press_modifiers(egui::Modifiers::CTRL, key);
    common::wait_until(app, "the record move", |app| {
        app.state().is_settled() && common::record_number(app) == number
    });
}

/// FileMaker Pro 26.1.1 showed the replacing `Self` default of a blank
/// Text field once Tab left it cleared, even though the clear returned it
/// to its stored blank (#1475). Tabbing through it untouched does not.
#[test]
fn clearing_typed_text_back_to_blank_takes_the_self_default_on_exit() {
    let (folder, mut app) = open_blank_self_default("blank-self-default", false);
    common::text_field(&app, "Memo").focus();
    app.run_steps(2);
    tab_to_name(&mut app);
    assert_eq!(memo(&app), "");
    assert!(
        !common::editing(&app),
        "an untouched field opened the record"
    );

    // Moving through the blank field without typing also leaves it blank.
    common::text_field(&app, "Memo").focus();
    app.run_steps(2);
    move_to_record(&mut app, egui::Key::ArrowDown, "2");
    assert!(common::text_field(&app, "Memo").is_focused());
    assert_eq!(memo(&app), "");
    move_to_record(&mut app, egui::Key::ArrowUp, "1");
    assert_eq!(memo(&app), "");
    assert!(!common::editing(&app));
    common::text_field(&app, "Memo").focus();
    app.run_steps(2);
    tab_to_name(&mut app);
    assert_eq!(memo(&app), "", "an untouched visit took the default");
    assert!(
        !common::editing(&app),
        "an untouched visit opened the record"
    );

    // Type, leave with the record open, come back and clear it.
    common::text_field(&app, "Memo").focus();
    app.run_steps(2);
    app.event(egui::Event::Text("proof".into()));
    app.run_steps(2);
    tab_to_name(&mut app);
    wait_for_typed_edit(&mut app);
    assert_eq!(memo(&app), "proof");
    common::replace(&mut app, "Memo", "");
    assert_eq!(memo(&app), "");
    tab_to_name(&mut app);
    shot(&mut app, "blank-self-default-exit");
    assert_eq!(memo(&app), "Draft");
    assert!(common::text_field(&app, "Name").is_focused());
    common::save_edited_record(&mut app);

    // Record 2: a click on the layout's background leaves the cleared
    // field, and commits the record with the default it took.
    move_to_record(&mut app, egui::Key::ArrowDown, "2");
    common::text_field(&app, "Memo").focus();
    app.run_steps(2);
    app.event(egui::Event::Text("proof".into()));
    app.run_steps(2);
    tab_to_name(&mut app);
    wait_for_typed_edit(&mut app);
    common::replace(&mut app, "Memo", "");
    let name = common::text_field(&app, "Name").rect();
    let background = egui::pos2(name.center().x, name.max.y + 50.0);
    for pressed in [true, false] {
        app.event(egui::Event::PointerButton {
            pos: background,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    wait_for_saved_default(&mut app, "the background click's commit");

    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the file to close", |app| !app.state().is_open());
    let rows = om_hbam::HbamFile::open(folder.file())
        .unwrap()
        .records(fixture::TABLE)
        .unwrap();
    for id in [1, 2] {
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(
            row.text(MEMO).transpose().unwrap().as_deref(),
            Some("Draft"),
            "record {id}"
        );
    }
}

/// The default a typed clear takes on exit is an edit like typing. Commit
/// right after it, the record still closed, prepares it before the field's
/// OnObjectSave reads it, then saves it.
#[test]
fn committing_a_typed_clear_saves_its_self_default() {
    let (_folder, mut app) = open_blank_self_default("blank-self-default-commit", true);
    type_and_delete_in_memo(&mut app);
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    common::wait_for_label(&mut app, "saved [Draft] 2");
    app.get_by_label("OK").click();
    wait_for_saved_default(&mut app, "the default's commit");

    // Moving off record 2 must also prepare the default for OnObjectSave.
    // The untouched field on record 1 must not run the trigger again.
    move_to_record(&mut app, egui::Key::ArrowDown, "2");
    type_and_delete_in_memo(&mut app);
    app.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::ArrowUp);
    common::wait_for_label(&mut app, "saved [Draft] 2");
    app.get_by_label("OK").click();
    common::wait_until(&mut app, "record 1 after the save", |app| {
        app.state().is_settled() && common::record_number(app) == "1"
    });
    move_to_record(&mut app, egui::Key::ArrowDown, "2");
    assert_eq!(memo(&app), "Draft");
    assert!(!common::editing(&app));

    // Memo stores Draft now. A clear the default puts back on exit is
    // still an edit for the exit's triggers, whether Tab shares the
    // clear's frame or comes after its preparation finished. Both read
    // the record closed: the value left is its stored one, no draft.
    common::text_field(&app, "Memo").focus();
    app.run_steps(2);
    let key = |key, modifiers, pressed| egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    };
    let none = egui::Modifiers::NONE;
    app.input_mut().events.extend([
        key(egui::Key::A, egui::Modifiers::COMMAND, true),
        key(egui::Key::A, egui::Modifiers::COMMAND, false),
        key(egui::Key::Backspace, none, true),
        key(egui::Key::Backspace, none, false),
        key(egui::Key::Tab, none, true),
        key(egui::Key::Tab, none, false),
    ]);
    common::wait_for_label(&mut app, "saved [Draft] 0");
    app.get_by_label("OK").click();
    // The window takes no input until the save trigger has ended: a
    // Commit sent sooner would be dropped, leaving the record open
    // ([#2079](https://github.com/OpenMaker-Dev/openmaker/issues/2079)).
    common::wait_until(&mut app, "the save trigger to end", |app| {
        app.state().is_settled()
    });
    common::save_record(&mut app);
    common::wait_until(&mut app, "the record to close", |app| {
        app.state().is_settled() && !common::editing(app)
    });

    common::replace(&mut app, "Memo", "");
    common::wait_until(&mut app, "the clear's preparation", |app| {
        common::unsaved(app) && app.state().is_settled()
    });
    assert_eq!(memo(&app), "");
    app.key_press(egui::Key::Tab);
    common::wait_for_label(&mut app, "saved [Draft] 0");
    assert_eq!(memo(&app), "Draft");
}

/// Set Field through a global match key creates the first child, whose
/// stored position is visible before Commit and is written with that row.
#[test]
fn local_related_position_is_visible_before_commit() {
    local_first_related(RelatedProbe::Position);
}

#[test]
fn local_related_position_keeps_the_copied_uuid_key() {
    local_first_related(RelatedProbe::IndexedPosition);
}

#[test]
fn local_related_creation_keeps_the_validated_match_key() {
    local_first_related(RelatedProbe::ValidatedUuidKey);
}

#[test]
fn local_related_self_is_visible_after_an_intermediate_commit() {
    local_first_related(RelatedProbe::ReplacingAmount {
        intermediate_commit: true,
    });
}

#[test]
fn local_related_self_is_visible_without_an_intermediate_commit() {
    local_first_related(RelatedProbe::ReplacingAmount {
        intermediate_commit: false,
    });
}

#[test]
fn local_related_position_refuses_an_unmeasured_calculated_match_key() {
    local_first_related(RelatedProbe::CalculatedMatchKey);
}

enum RelatedProbe {
    Position,
    IndexedPosition,
    ValidatedUuidKey,
    ReplacingAmount { intermediate_commit: bool },
    CalculatedMatchKey,
}

fn related_tree(scripts: &[om_scripts::Script]) -> om_hbam::OwnedNode {
    use om_hbam::OwnedNode;

    let mut root = fixture::tree(scripts, true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    fixture::add_calculated(&mut root);
    let relationship: &[&[u8]] = &[&[3], &[0xfb], &[5], &[1], &[2]];
    let mut definition = root.at(relationship).unwrap().value.clone().unwrap();
    let flags = definition.len() - 4;
    definition[flags..].copy_from_slice(&0x10u32.to_be_bytes());
    root.put(relationship, OwnedNode::leaf(Vec::new(), definition));
    root
}

#[test]
fn related_totals_read_the_first_draft_then_the_saved_amount_until_commit() {
    use fixture::{NOTES, NOTES_OCCURRENCE, OCCURRENCE};
    use om_scripts::{flag, Calculation, ScriptStep};

    const EXTENDED: u64 = 5;
    const AMOUNT: u64 = 3;
    const UNITS: u64 = 4;
    let mut names = fixture::calculated_names();
    names.add_field(NOTES, EXTENDED, "Extended");
    names.add_field(NOTES, AMOUNT, "Amount");
    names.add_field(NOTES, UNITS, "Units");
    let mut context = om_formula::Context::new(&names);
    context.occurrence = Some(OCCURRENCE);
    let calculation = |source| {
        let expr = om_formula::compile(source, &context).unwrap();
        Calculation::new(None, om_formula::polish::encode(&expr.expr))
    };
    let reading = |source| {
        let mut dialog = show("\"\"");
        dialog.set_calculation(1, Some(&calculation(source)));
        dialog
    };
    let mut report = reading(
        r#"Get ( LastError ) & "|" & Count ( Notes::Amount ) & "|"
           & Sum ( Notes::Amount ) & "|"
           & Substitute ( List ( Notes::Amount ) ; Char ( 13 ) ; "/" ) & "|" & Notes::Amount
           & If ( Count ( Notes::Amount ) >= 2 ; "|" & Notes::Extended & "|"
             & Substitute ( List ( Notes::Extended ) ; Char ( 13 ) ; "/" )
             & "|" & Sum ( Notes::Extended )
             & If ( Get ( ScriptName ) = "Report on save" ; "|" & Min ( Notes::Extended ) ; "" ) ; "" )"#,
    );
    let read_last = reading(r#""last [" & Last ( Notes::Extended ) & "]""#);
    let sum = reading(r#""sum " & Sum ( Notes::Extended )"#);
    let mut revert = ScriptStep::new(51);
    revert.flags |= flag::NO_INTERACT;
    let mut commit = ScriptStep::new(75);
    commit.flags |= flag::NO_INTERACT;
    let mut first = ScriptStep::new(99);
    first.value = 1;
    first.flags |= flag::MENU_SELECTION | flag::NO_INTERACT | flag::SELECT_ALL;
    let mut last = first.clone();
    last.value = 2;
    let amount = fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "10");
    let mut insert = ScriptStep::new(77);
    insert.flags |= flag::SELECT_ALL;
    insert.set_field_spec(0, amount.field_spec());
    insert.set_calculation(0, amount.calculation(0).as_ref());
    let mut second = first.clone();
    second.value = 5;
    second.set_calculation(0, Some(&fixture::calc("2")));
    let mut delete = ScriptStep::new(104);
    delete.flags |= flag::NO_INTERACT;
    let prices = reading(
        r#""prices " & Count ( Notes::Amount ) & "/" & Sum ( Notes::Amount )
           & "/" & Average ( Notes::Amount ) & "/" & Min ( Notes::Amount )
           & "/" & Max ( Notes::Amount )"#,
    );
    let edit_then_delete = vec![
        // The previous script read Sum. Min first sees the replacement.
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "11"),
        prices.clone(),
        revert.clone(),
        // A read between assignments also holds the other line's price.
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "11"),
        reading(r#""between " & Sum ( Notes::Amount )"#),
        first.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "17"),
        prices.clone(),
        revert.clone(),
        // Revert ends the deletion's effect. Only Min has an early read
        // when we edit the price again, with a Units edit pending.
        last.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "13"),
        delete.clone(),
        revert.clone(),
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "3"),
        reading(r#""minimum " & Min ( Notes::Amount )"#),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "11"),
        prices.clone(),
        last.clone(),
        delete.clone(),
        prices.clone(),
        revert.clone(),
        prices.clone(),
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "11"),
        prices.clone(),
        first.clone(),
        delete.clone(),
        prices.clone(),
        first.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "17"),
        prices.clone(),
        revert.clone(),
        first.clone(),
        delete.clone(),
        first.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "17"),
        prices.clone(),
        revert.clone(),
        first.clone(),
        delete.clone(),
        prices.clone(),
        first.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "17"),
        prices.clone(),
        revert.clone(),
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "12"),
        last.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "13"),
        delete,
        prices.clone(),
        revert.clone(),
        prices,
    ];
    // Set Field then Insert Calculated Result with Select on the same
    // saved price, which FileMaker Pro 26.1.1 accepted (13.24,
    // [#1869](https://github.com/OpenMaker-Dev/openmaker/issues/1869)).
    let [insert_over_assignment, insert_stored_over_assignment] = ["5", "6"].map(|value| {
        let mut over_assigned = insert.clone();
        over_assigned.set_calculation(0, Some(&fixture::calc(value)));
        vec![
            // Revert starts the readings over after the previous script's.
            revert.clone(),
            second.clone(),
            fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "12"),
            reading(r#""assigned " & Sum ( Notes::Amount )"#),
            over_assigned,
            reading(
                r#""inserted " & Get ( LastError ) & "|" & Sum ( Notes::Amount ) & "|"
                   & Min ( Notes::Amount ) & "|" & Substitute ( List ( Notes::Amount ) ; Char ( 13 ) ; "/" )
                   & "|" & Notes::Amount"#,
            ),
            first.clone(),
            reading(
                r#""moved " & Get ( ActivePortalRowNumber ) & "|" & Sum ( Notes::Amount ) & "|"
                   & Min ( Notes::Amount ) & "|" & Substitute ( List ( Notes::Amount ) ; Char ( 13 ) ; "/" )"#,
            ),
        ]
    });
    // Script 24 up to its insert, a pause for the window to show it,
    // then a second insert into the price it left entered.
    let mut reinsert = insert.clone();
    reinsert.set_calculation(0, Some(&fixture::calc("14")));
    let mut insert_again_over_assignment = insert_over_assignment[..5].to_vec();
    insert_again_over_assignment.extend([
        ScriptStep::new(62),
        reinsert,
        reading(r#""again " & Get ( LastError ) & "|" & Notes::Amount"#),
    ]);
    let mut replace = insert.clone();
    replace.set_calculation(0, Some(&fixture::calc("9")));
    let mut units = insert.clone();
    units.set_field_spec(
        0,
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "2").field_spec(),
    );
    units.set_calculation(0, Some(&fixture::calc("2")));
    let mut unreadable = units.clone();
    unreadable.set_calculation(
        0,
        Some(&Calculation {
            context: Some(Calculation::NO_CONTEXT.to_vec()),
            ..Default::default()
        }),
    );
    let invalid_insert = vec![second.clone(), unreadable, commit.clone()];
    let mut five = insert.clone();
    five.set_calculation(0, Some(&fixture::calc("5")));
    let edit_both = vec![
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "3"),
        // Publish the earlier draft to the window before the insert.
        report.clone(),
        five,
        report.clone(),
    ];
    let mut enter = ScriptStep::new(17);
    enter.set_field_spec(0, amount.field_spec());
    enter.flags |= flag::SELECT_ALL;
    let mut enter_units = enter.clone();
    enter_units.set_field_spec(0, units.field_spec());
    let new_price = vec![last.clone(), enter.clone()];
    let retype = vec![
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "6"),
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "4"),
        enter,
    ];
    let retype_units = vec![
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "5"),
        enter_units.clone(),
    ];
    let body = |value| fixture::set_field_in(NOTES_OCCURRENCE, fixture::BODY, value);
    let units_after_text = vec![
        second.clone(),
        body(r#""description""#),
        enter_units.clone(),
    ];
    let mut enter_body = ScriptStep::new(17);
    enter_body.set_field_spec(0, body("0").field_spec());
    enter_body.flags |= flag::SELECT_ALL;
    let new_amount = reading(
        r#""new " & Notes::Extended & "|" & Last ( Notes::Extended ) & "|"
           & Substitute ( List ( Notes::Extended ) ; Char ( 13 ) ; "/" ) & "|"
           & Count ( Notes::Extended ) & "|" & Sum ( Notes::Extended )"#,
    );
    let mut insert_units = units.clone();
    insert_units.set_calculation(0, Some(&fixture::calc("7")));
    let listed_units = reading(
        r#""units " & Substitute ( List ( Notes::Units ) ; Char ( 13 ) ; "/" )
            & "|" & Notes::Units & "|" & Last ( Notes::Units )"#,
    );
    let read_line = vec![
        last.clone(),
        enter_units.clone(),
        ScriptStep::new(62),
        listed_units.clone(),
        reading(r#""early sum " & Sum ( Notes::Extended )"#),
        enter_body.clone(),
        listed_units.clone(),
        reading(
            r#""average " & Round ( Average ( Notes::Extended ) ; 2 )
               & "|" & Count ( Notes::Units ) & "|" & Sum ( Notes::Units )"#,
        ),
        new_amount.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "5"),
        new_amount.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "2"),
        new_amount.clone(),
        enter_units.clone(),
        ScriptStep::new(62),
        new_amount.clone(),
        enter_body.clone(),
        new_amount.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "2"),
        insert_units,
        reading(r#""inserted " & Get ( LastError ) & "|" & Notes::Units & "|" & Notes::Extended"#),
        enter_body.clone(),
        new_amount,
        revert.clone(),
        // A line begun by Set Field contributes to the total even
        // before the user leaves Units. Sum of Units keeps the default
        // it saw before typing. The price contributes immediately.
        last.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "7"),
        reading(
            r#""initial " & Notes::Units & "|" & Notes::Extended & "|" & Sum ( Notes::Units )"#,
        ),
        enter_units,
        ScriptStep::new(62),
        reading(
            r#""typing " & Notes::Units & "|" & Notes::Extended & "|" & Sum ( Notes::Extended )
            & "|" & Sum ( Notes::Units ) & "|" & Sum ( Notes::Amount ) & "|" & Count ( Notes::Units )"#,
        ),
        enter_body.clone(),
        reading(
            r#""left " & Notes::Extended & "|" & Sum ( Notes::Extended ) & "|"
            & Count ( Notes::Extended ) & "|" & Average ( Notes::Extended ) & "|"
            & Max ( Notes::Extended ) & "|" & Substitute ( List ( Notes::Extended ) ; Char ( 13 ) ; "/" )
            & "|" & Sum ( Notes::Units ) & "|" & Substitute ( List ( Notes::Units ) ; Char ( 13 ) ; "/" )"#,
        ),
        revert.clone(),
        // Only the functions read before the new line existed omit it.
        reading(
            r#""prior " & Sum ( Notes::Extended ) & "|" & Count ( Notes::Amount )
            & "|" & Sum ( Notes::Units )"#,
        ),
        last.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "7"),
        reading(
            r#""held " & Sum ( Notes::Extended ) & "|" & Count ( Notes::Extended )
            & "|" & Round ( Average ( Notes::Extended ) ; 2 ) & "|" & Sum ( Notes::Amount )
            & "|" & Count ( Notes::Amount ) & "|" & Average ( Notes::Amount )
            & "|" & Sum ( Notes::Units ) & "|" & Count ( Notes::Units )"#,
        ),
        revert.clone(),
        // Read the saved set again before typing starts the next row.
        reading(
            r#""before typing " & Sum ( Notes::Amount ) & "|" & Count ( Notes::Amount )
            & "|" & Sum ( Notes::Extended )"#,
        ),
    ];
    let mut capture = ScriptStep::new(86);
    capture.flags |= flag::TURN_ON;
    let mut retry = new_price.clone();
    let status = reading(
        r#"Get ( LastError ) & "/" & Get ( ActiveFieldName ) & "|" & Notes::Units
           & "|" & Substitute ( List ( Notes::Units ) ; Char ( 13 ) ; "/" ) & "|" & Last ( Notes::Units )
           & "|" & Count ( Notes::Units ) & "|" & Sum ( Notes::Units ) & "|" & Last ( Notes::Amount )"#,
    );
    retry.extend([
        ScriptStep::new(62),
        capture,
        fixture::set_variable("$$refuse", "1"),
        reading(
            r#""early count " & Count ( Notes::Extended ) & "|" & Notes::Units
               & "|" & Substitute ( List ( Notes::Units ) ; Char ( 13 ) ; "/" ) & "|" & Last ( Notes::Units )
               & "|" & Count ( Notes::Units ) & "|" & Sum ( Notes::Amount )
               & "|" & Notes::Amount & "|" & Last ( Notes::Amount )"#,
        ),
        enter_body.clone(),
        status.clone(),
        enter_body.clone(),
        status,
        reading(r#""average " & Average ( Notes::Extended )"#),
        fixture::set_variable("$$refuse", r#""""#),
        revert.clone(),
    ]);
    let retype_body = vec![
        second.clone(),
        body(r#""original""#),
        commit.clone(),
        second.clone(),
        body(r#""assigned""#),
        enter_body.clone(),
    ];
    let edit_saved = vec![
        // Going to another parent and back keeps the earlier Sum on this one.
        fixture::go_to_record(2),
        reading(r#""away " & Get ( RecordNumber ) & " [" & Sum ( Notes::Extended ) & "]""#),
        fixture::go_to_record(1),
        first.clone(),
        read_last.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "21"),
        read_last.clone(),
        sum.clone(),
        revert.clone(),
        second.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "7"),
        commit.clone(),
        second.clone(),
        units,
        commit.clone(),
        second,
        replace,
        report.clone(),
    ];
    let mut leave_amount = ScriptStep::new(17);
    leave_amount.set_field_spec(
        0,
        fixture::set_field_in(NOTES_OCCURRENCE, fixture::BODY, "0").field_spec(),
    );
    let bodies = show(r#""list " & Substitute ( List ( Notes::Body ) ; Char ( 13 ) ; "/" )"#);
    let steps = vec![
        first.clone(),
        amount,
        fixture::set_field_in(NOTES_OCCURRENCE, fixture::BODY, r#""101""#),
        bodies.clone(),
        last.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "7"),
        fixture::set_field_in(NOTES_OCCURRENCE, fixture::BODY, r#""707""#),
        bodies,
        report.clone(),
        revert.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "10"),
        report.clone(),
        revert.clone(),
        report.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "10"),
        fixture::set_field_in(NOTES_OCCURRENCE, fixture::TASK, r#""another key""#),
        report.clone(),
        revert.clone(),
        // The save trigger reads the first 10. Set Field replaces the
        // amount, but that Sum lasts until the record is reverted.
        first.clone(),
        insert.clone(),
        leave_amount.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "7"),
        report.clone(),
        revert.clone(),
        // Before leaving Amount there is no contributing read yet.
        first.clone(),
        insert.clone(),
        report.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "7"),
        report.clone(),
        leave_amount,
        report.clone(),
        revert.clone(),
        first,
        insert.clone(),
        show(r#""editing " & Get ( RecordOpenState ) & "/" & Get ( ActiveFieldName )"#),
        report.clone(),
        commit.clone(),
        // The saved-row control read the totals after the preceding commit.
        report.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "20"),
        report.clone(),
        commit,
        report.clone(),
        fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, r#""""#),
        report.clone(),
        revert,
        report.clone(),
        // Leave the next creation row entered for a user save after the script ends.
        last,
        read_last,
        insert,
    ];
    report.set_calculation(
        0,
        Some(&fixture::calc(
            r#""Saving in state " & Get ( RecordOpenState )"#,
        )),
    );
    let mut allow = ScriptStep::new(103);
    allow.set_calculation(
        0,
        Some(&calculation("IsEmpty ( $$refuse ) and Notes::Amount <> 3")),
    );
    let mut remember_line = fixture::set_variable("$$line", "0");
    remember_line.set_calculation(
        1,
        Some(&calculation(
            r#"Get ( ActivePortalRowNumber ) & "|" & Notes::Amount
               & "|" & Last ( Notes::Amount ) & "|" & Last ( Notes::Extended )"#,
        )),
    );
    // Insert Text with Select enters the price on saved rows 2 then 1,
    // then begins a line on blank row 3 and enters it again
    // (script-runtime.md 13.24).
    let (typed_prices, begin_line, reprice_line, insert_units) = {
        let amount = fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "0").field_spec();
        let units = fixture::set_field_in(NOTES_OCCURRENCE, UNITS, "0").field_spec();
        let insert_text = |field, text| {
            let mut step = ScriptStep::new(61);
            step.flags |= flag::SELECT_ALL;
            step.set_field_spec(0, field);
            step.set_text(0, Some(text));
            step
        };
        let typed = |text| insert_text(amount, text);
        let mut row = ScriptStep::new(99);
        row.flags |= flag::MENU_SELECTION | flag::NO_INTERACT | flag::SELECT_ALL;
        row.value = 5;
        let mut revert = ScriptStep::new(51);
        revert.flags |= flag::NO_INTERACT;
        let mut enter = ScriptStep::new(17);
        enter.set_field_spec(0, amount);
        let log = fixture::set_variable(
            "$log",
            r#"$log & Get ( LastError ) & "/" & Get ( RecordOpenState ) & "/"
               & Get ( RecordOpenCount ) & ";""#,
        );
        let mut blank = fixture::set_variable("$blank", "0");
        blank.set_calculation(
            1,
            Some(&calculation(
                r#"$blank & Get ( LastError ) & "/" & Get ( RecordOpenState ) & "/"
                   & Get ( RecordOpenCount ) & "/" & Count ( Notes::Amount ) & "/"
                   & Sum ( Notes::Amount ) & ";""#,
            )),
        );
        let mut steps = vec![fixture::on(86, true), enter.clone()];
        for (number, text) in [("2", "11"), ("1", "13")] {
            row.set_calculation(0, Some(&fixture::calc(number)));
            steps.extend([row.clone(), typed(text), log.clone()]);
        }
        // FileMaker's blank row was 3. Here it follows three saved rows.
        let mut last = row.clone();
        last.value = 2;
        let mut reselect = row.clone();
        reselect.set_calculation(0, Some(&fixture::calc("$$row")));
        row.set_calculation(0, Some(&fixture::calc("$row")));
        // Leaving the price counts the line. A later Set Field supersedes
        // that save but must not take the line out of the count.
        let begin_line = vec![
            enter.clone(),
            last.clone(),
            typed("11"),
            fixture::set_variable("$$row", "Get ( ActivePortalRowNumber )"),
            reselect.clone(),
        ];
        let reprice_line = vec![
            reselect,
            fixture::set_variable(
                "$open",
                r#"Get ( RecordOpenState ) & "/" & Get ( RecordOpenCount )"#,
            ),
            fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "17"),
            show(
                r#""repriced " & $open & ";" & Get ( LastError ) & "/"
                   & Get ( RecordOpenState ) & "/" & Get ( RecordOpenCount )"#,
            ),
            revert.clone(),
        ];
        // A later insert enters only the field the line began with, not
        // another one the user typed into.
        let mut enter_units = ScriptStep::new(17);
        enter_units.set_field_spec(0, units);
        let insert_units = vec![
            enter.clone(),
            last.clone(),
            typed("11"),
            enter_units,
            ScriptStep::new(62),
            insert_text(units, "13"),
        ];
        steps.extend([
            revert.clone(),
            log,
            show(r#""typed " & $log"#),
            enter,
            last,
            typed("11"),
            blank.clone(),
            fixture::set_variable("$row", "Get ( ActivePortalRowNumber )"),
            row,
            typed("13"),
            blank.clone(),
            revert,
            blank,
            show(r#""blank " & $blank"#),
        ]);
        (steps, begin_line, reprice_line, insert_units)
    };
    let mut root = related_tree(&[
        fixture::script(1, "Related total", steps),
        fixture::script(2, "Report on save", vec![report, allow]),
        fixture::script(3, "Edit saved amount", edit_saved),
        fixture::script(4, "Edit both inputs", edit_both),
        fixture::script(5, "Enter assigned amount", retype),
        fixture::script(6, "Read saved amounts", vec![sum]),
        fixture::script(7, "Enter assigned text", retype_body),
        fixture::script(8, "Enter assigned units", retype_units),
        fixture::script(9, "Enter units after text", units_after_text),
        fixture::script(
            10,
            "Read open state",
            vec![show(r#""state " & Get ( RecordOpenState )"#)],
        ),
        fixture::script(11, "Enter new units", read_line),
        fixture::script(12, "Retry refused move", retry),
        fixture::script(13, "Enter new price", new_price),
        fixture::script(
            14,
            "Read committed row",
            vec![reading(
                r#""row " & Get ( ActivePortalRowNumber ) & "|" & Notes::Amount & " commit " & $$line"#,
            )],
        ),
        fixture::script(
            15,
            "Read pending units",
            vec![ScriptStep::new(62), listed_units, enter_body],
        ),
        fixture::script(16, "Remember line on commit", vec![remember_line]),
        fixture::script(17, "Delete another line", edit_then_delete),
        fixture::script(
            18,
            "Read saved price",
            vec![reading(r#""saved " & Sum ( Notes::Amount )"#)],
        ),
        fixture::script(19, "Insert typed prices", typed_prices),
        fixture::script(20, "Begin priced line", begin_line),
        fixture::script(21, "Reprice begun line", reprice_line),
        fixture::script(22, "Insert into entered units", insert_units),
        fixture::script(23, "Unreadable insert", invalid_insert),
        fixture::script(24, "Insert over assigned price", insert_over_assignment),
        fixture::script(
            25,
            "Insert stored price over assignment",
            insert_stored_over_assignment,
        ),
        fixture::script(
            26,
            "Insert again over assigned price",
            insert_again_over_assignment,
        ),
    ]);
    fixture::add_field(
        &mut root,
        NOTES,
        EXTENDED,
        "Extended",
        2,
        2,
        0,
        0x8000_0000,
        0,
    );
    fixture::add_formula(
        &mut root,
        &names,
        (NOTES, NOTES_OCCURRENCE),
        EXTENDED,
        5,
        "Amount * Units",
    );
    fixture::add_field(&mut root, NOTES, AMOUNT, "Amount", 1, 2, 0, 0x8000_0000, 0);
    fixture::add_field(&mut root, NOTES, UNITS, "Units", 1, 2, 0, 0x8000_0008, 0);
    fixture::add_formula(
        &mut root,
        &names,
        (NOTES, NOTES_OCCURRENCE),
        UNITS,
        5,
        "If ( IsEmpty ( Units ) ; 1 )",
    );
    // Scrolling makes the creation row available after each new note.
    use om_layout::encode::{bytes, double, rect, uint, PORTAL};
    let layout = om_hbam::slot::uint_segment(fixture::LAYOUT);
    let occurrence = om_hbam::serial::id_of_raw(NOTES_OCCURRENCE).unwrap();
    let bounds = om_layout::Rect {
        top: 60.0,
        left: 10.0,
        bottom: 140.0,
        right: 410.0,
        ..Default::default()
    };
    let mut options = Vec::new();
    uint(2, occurrence, &mut options);
    uint(3, 1, &mut options);
    double(6, 3.0, &mut options);
    let mut portal = Vec::new();
    uint(1, u64::from(PORTAL), &mut portal);
    uint(2, 2, &mut portal);
    bytes(4, &rect(&bounds), &mut portal);
    uint(6, 3, &mut portal);
    uint(6, 4, &mut portal);
    uint(6, 5, &mut portal);
    uint(6, 6, &mut portal);
    bytes(15, &options, &mut portal);
    let editor = om_layout::encode::portal_field_object(
        3,
        &om_layout::Rect {
            bottom: 20.0,
            right: 120.0,
            ..Default::default()
        },
        occurrence,
        AMOUNT,
    );
    let body = om_layout::encode::portal_field_object(
        4,
        &om_layout::Rect {
            left: 125.0,
            bottom: 20.0,
            right: 240.0,
            ..Default::default()
        },
        occurrence,
        fixture::BODY,
    );
    let units_editor = om_layout::encode::portal_field_object(
        5,
        &om_layout::Rect {
            left: 245.0,
            bottom: 20.0,
            right: 295.0,
            ..Default::default()
        },
        occurrence,
        UNITS,
    );
    let extended = om_layout::encode::portal_field_object(
        6,
        &om_layout::Rect {
            left: 300.0,
            bottom: 20.0,
            right: 395.0,
            ..Default::default()
        },
        occurrence,
        EXTENDED,
    );
    let store = root
        .at_mut(&[&[4], &[5], &layout, &[7]])
        .unwrap()
        .value
        .as_mut()
        .unwrap();
    *store = om_layout::encode::append_to_store(
        store,
        &[2],
        &[portal, editor, body, units_editor, extended],
    );
    let mut currency = om_layout::DataFormat::new_field();
    currency.number.flags = 0x080c; // Leading symbol and two decimal places.
    root.put(
        &[
            &[4],
            &[5],
            &layout,
            &[5],
            &om_hbam::serial::encode(3),
            &[13],
        ],
        om_hbam::OwnedNode::leaf(Vec::new(), currency.encode().unwrap()),
    );
    common::add_object_triggers(
        &mut root,
        fixture::LAYOUT,
        3,
        &[(om_data::runtime::TriggerEvent::ObjectSave, 2)],
    );
    common::add_layout_triggers(
        &mut root,
        fixture::LAYOUT,
        &[(om_data::runtime::TriggerEvent::RecordCommit, 16)],
    );
    let folder = Folder::new("first-related-amount");
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Related total");
    for expected in [
        "list 101",
        "list 101/707",
        "0|1|10|10/7|7",
        "0|1|10|10|10",
        "0|0|||",
        "0|0|||",
        "0|1|10|10|10", // OnObjectSave on leaving Amount.
        "0|1|10|7|7",
        "0|0|||10",
        "0|1|7|7|7",
        "0|1|7|7|7", // OnObjectSave still runs after Set Field.
        "0|1|7|7|7",
        "editing 2/Amount",
        "0|0|||10",
        "0|1|10|10|10", // OnObjectSave during Commit Records.
        "0|1|10|10|10", // The read after Commit Records holds Sum at 10.
        "0|1|10|20|20",
        "0|1|20|20|20",
        "0|1|20||",
        "0|1|20|20|20",
        "last []", // The blank row has no calculated amount.
    ] {
        common::wait_for_label(&mut app, expected);
        common::click(&mut app, "OK");
    }
    let save = |app: &mut App, on_save: Option<&str>, stored: &str, units: &str, extended: &str| {
        common::wait_until(app, "the related total script", |app| {
            !app.state().script_running()
        });
        assert!(app.state().error().is_none());
        common::save_record(app);
        if let Some(label) = on_save {
            common::wait_for_label(app, label);
            assert!(app.query_by_label("Saving in state 2").is_some());
            // The portal must also show the saving amount. The dialog
            // reads it separately and cannot detect a stale preview.
            // The first saved line already shows 20.
            assert_eq!(
                app.query_all_by_label(extended).count(),
                1 + usize::from(extended == "20"),
                "{label}"
            );
            common::click(app, "OK");
        }
        common::wait_until(app, "the user save of the related row", |app| {
            app.state().is_settled() && !app.state().script_running() && !common::unsaved(app)
        });
        let rows = om_hbam::HbamFile::open(folder.file())
            .unwrap()
            .records(NOTES)
            .unwrap();
        // The fixture already has one unrelated record.
        assert_eq!(rows.len(), 3);
        let saved = rows.last().unwrap();
        for (field, expected) in [(AMOUNT, stored), (UNITS, units), (EXTENDED, extended)] {
            assert_eq!(
                saved.text(field).transpose().unwrap().as_deref(),
                Some(expected)
            );
        }
    };
    save(&mut app, Some("0|1|20|20/10|10"), "10", "1", "10");

    // A formula with only a context has no readable expression. Its
    // display text must never replace the saved quantity on row 2.
    let started = app.state().scripts_started().len();
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Unreadable insert");
    common::wait_until(&mut app, "the insert to stop", |app| {
        app.state().scripts_started().len() > started && app.state().is_settled()
    });
    let rows = om_hbam::HbamFile::open(folder.file())
        .unwrap()
        .records(NOTES)
        .unwrap();
    let saved = rows.last().unwrap();
    assert_eq!(saved.text(UNITS).transpose().unwrap().as_deref(), Some("1"));
    assert!(!common::unsaved(&app));
    let error = app.state().error().unwrap_or_default();
    assert!(
        error.contains("Insert Calculated Result") && error.contains("not supported"),
        "{error}"
    );
    common::click(&mut app, "OK");

    // Saved prices 20 and 10. A deletion exposes the other line's edit
    // before commit, even when the deleted line was only a draft.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Read saved price");
    common::wait_for_label(&mut app, "saved 30");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the saved price", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Delete another line");
    for label in [
        "prices 2/30/15/11/20",
        "between 31",
        "prices 2/31/15.5/11/17",
        "minimum 10",
        "prices 2/31/15.5/10/20",
        "prices 2/31/15.5/10/20",
        "prices 2/30/15/10/20",
        "prices 2/30/15/10/20",
        "prices 1/11/11/11/11",
        "prices 1/11/11/11/11",
        "prices 1/17/17/17/17",
        "prices 1/10/10/10/10",
        "prices 1/10/10/10/10",
        "prices 2/32/16/12/20",
        "prices 2/30/15/10/20",
    ] {
        common::wait_for_label(&mut app, label);
        common::click(&mut app, "OK");
    }
    common::wait_until(&mut app, "the reverted prices", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });

    // The first Sum of Extended can be in a separate script before any edit.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Read saved amounts");
    common::wait_for_label(&mut app, "sum 30");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the clean total", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });

    // Replace the saved Units default, then replace a saved 7 with 9.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Edit saved amount");
    // Last follows the first line through an edit. The second still holds 10.
    for label in ["away 2 []", "last [20]", "last [21]", "sum 30"] {
        common::wait_for_label(&mut app, label);
        common::click(&mut app, "OK");
    }
    // Dismissing the script's dialog must leave the editor entered.
    // Extended changes from 14 to 18 in OnObjectSave. Sum stays at 34,
    // but Min, first read in the trigger, sees 18.
    common::wait_for_label(&mut app, "0|2|27|20/9|9|14|20/14|34");
    assert!(app.query_by_label("14").is_some());
    common::click(&mut app, "OK");
    save(
        &mut app,
        Some("0|2|27|20/9|9|18|20/18|34|18"),
        "9",
        "2",
        "18",
    );

    // The earlier Units assignment survives entering Amount. Extended
    // sees 9 * 3 until field save, then 5 * 3. Sum keeps its first read.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Edit both inputs");
    for label in ["0|2|29|20/9|9|27|20/27|47", "0|2|29|20/5|5|27|20/27|47"] {
        common::wait_for_label(&mut app, label);
        common::click(&mut app, "OK");
    }
    save(
        &mut app,
        Some("0|2|29|20/5|5|15|20/15|47|15"),
        "5",
        "3",
        "15",
    );

    // Typing the stored 5 over the assigned 6 is still a change.
    let enter_amount = |app: &mut App| {
        common::open_menu(app, "Scripts");
        common::click(app, "Enter assigned amount");
        common::wait_until(app, "the assigned amount in its editor", |app| {
            !app.state().script_running()
                && app
                    .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
                    .any(|n| n.accesskit_node().value().as_deref() == Some("6"))
        });
    };
    let type_value = |app: &mut App, value: &str| {
        app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        app.event(egui::Event::Text(value.into()));
        app.run_steps(3);
    };
    enter_amount(&mut app);
    // The portal shows the result of the two assignments until field save.
    assert!(app.query_by_label("24").is_some());
    type_value(&mut app, "5");
    assert!(app.query_by_label("24").is_some());
    save(
        &mut app,
        Some("0|2|25|20/5|5|20|20/20|40|20"),
        "5",
        "4",
        "20",
    );

    // Typing back to 6 leaves the assignment to commit, with no field save.
    enter_amount(&mut app);
    type_value(&mut app, "5");
    type_value(&mut app, "6");
    save(&mut app, None, "6", "4", "24");

    // Units has no save trigger. Tab alone must refresh the line amount.
    // Try a Number assignment, an unrelated Text assignment and
    // typing in a saved row without starting a script at all.
    for (script, units, amount) in [
        (Some("Enter assigned units"), "5", "30"),
        (Some("Enter units after text"), "4", "24"),
        (None, "4", "24"),
    ] {
        if let Some(script) = script {
            common::open_menu(&mut app, "Scripts");
            common::click(&mut app, script);
        }
        common::wait_until(&mut app, "the units in their editor", |app| {
            !app.state().script_running()
                && app
                    .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
                    .any(|n| n.accesskit_node().value().as_deref() == Some(units))
        });
        if script.is_none() {
            app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
                .find(|n| n.accesskit_node().value().as_deref() == Some(units))
                .unwrap()
                .focus();
            app.run_steps(3);
        }
        type_value(&mut app, "7");
        assert!(app.query_by_label(amount).is_some());
        assert!(app.query_by_label("42").is_none());
        app.key_press(egui::Key::Tab);
        common::wait_for_label(&mut app, "42");
        assert!(common::unsaved(&app));
        // Typing opens the parent even when only Text was assigned.
        common::open_menu(&mut app, "Scripts");
        common::click(&mut app, "Read open state");
        common::wait_for_label(&mut app, "state 2");
        common::click(&mut app, "OK");
        common::wait_until(&mut app, "the open state script", |app| {
            !app.state().script_running()
        });
        if script == Some("Enter units after text") {
            // Typing the stored quantity back undoes the previous field save.
            app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
                .find(|n| n.accesskit_node().value().as_deref() == Some("7"))
                .unwrap()
                .focus();
            app.run_steps(3);
            type_value(&mut app, "4");
            app.key_press(egui::Key::Tab);
            common::wait_for_label(&mut app, "24");
            assert!(app.query_by_label("42").is_none());
            assert!(common::unsaved(&app));
        }
        common::revert_record(&mut app);
        common::wait_for_label(&mut app, "24");
    }

    // An early Sum omits the blank product. Count first sees it as
    // zero on field exit, so Average divides 44 by three.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Enter new units");
    common::wait_for_label(&mut app, "Script paused");
    common::wait_until(&mut app, "the new units editor", |app| {
        app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
            .any(|n| n.is_focused())
    });
    type_value(&mut app, "3");
    common::click(&mut app, "Continue");
    for expected in [
        "units 1/4|3|",
        "early sum 44",
        "units 1/4/3|3|3",
        "average 14.67|3|8",
        "new 0|0|20/24/0|3|44",
        "new 15|15|20/24/15|3|44",
        "new 10|10|20/24/10|3|44",
    ] {
        common::wait_for_label(&mut app, expected);
        common::click(&mut app, "OK");
    }
    // Typing back the earlier 3 keeps the assigned 2 in the product
    // until field exit. The earlier save must not suppress that exit.
    common::wait_for_label(&mut app, "Script paused");
    type_value(&mut app, "3");
    common::click(&mut app, "Continue");
    for expected in [
        "new 10|10|20/24/10|3|44",
        "new 15|15|20/24/15|3|44",
        // A scripted insert changes the input now and the product on exit.
        "inserted 0|7|10",
        "new 35|35|20/24/35|3|44",
        "initial 1|7|6",
    ] {
        common::wait_for_label(&mut app, expected);
        common::click(&mut app, "OK");
    }
    common::wait_for_label(&mut app, "Script paused");
    common::wait_until(&mut app, "the defaulted units editor", |app| {
        app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
            .any(|n| n.is_focused() && n.accesskit_node().value().as_deref() == Some("1"))
    });
    // The default supplies the amount until the new input is saved.
    let shows_price = |app: &Harness<'_, OpenMakerApp>, price: &str| {
        app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
            .any(|n| n.accesskit_node().value().as_deref() == Some(price))
    };
    assert!(shows_price(&app, "$7.00"));
    assert!(app.query_by_label("7").is_some());
    type_value(&mut app, "4");
    assert!(app.query_by_label("7").is_some());
    common::click(&mut app, "Continue");
    for expected in [
        "typing 4|7|51|6|33|3",
        "left 28|51|3|17|28|20/24/28|6|1/4/4",
        "prior 44|2|5",
        "held 44|3|14.67|33|2|16.5|5|3",
        "before typing 26|2|44",
    ] {
        common::wait_for_label(&mut app, expected);
        if expected.starts_with("left ") {
            assert!(app.query_by_label("28").is_some());
        }
        common::click(&mut app, "OK");
    }
    common::wait_until(&mut app, "the reverted line", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });

    // With no read during entry, OnObjectSave includes the typed
    // price in Sum and Count. The calculated amount appears in List
    // but its earlier Sum still omits the new line.
    let enter_new_price = |app: &mut App| {
        common::open_menu(app, "Scripts");
        common::click(app, "Enter new price");
        common::wait_until(app, "the new price editor", |app| {
            !app.state().script_running()
                && app
                    .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
                    .any(|n| n.is_focused())
        });
    };
    enter_new_price(&mut app);
    let default_units = |app: &Harness<'_, OpenMakerApp>| {
        app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
            .filter(|n| n.accesskit_node().value().as_deref() == Some("1"))
            .count()
    };
    let before = default_units(&app);
    type_value(&mut app, "8");
    assert!(shows_price(&app, "8"));
    assert_eq!(default_units(&app), before);
    app.key_press(egui::Key::Tab);
    common::wait_for_label(&mut app, "0|3|34|20/6/8|8|8|20/24/8|44|8");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the field save", |app| {
        !app.state().script_running()
    });
    assert_eq!(default_units(&app), before + 1);
    assert!(shows_price(&app, "$8.00"));
    common::revert_record(&mut app);

    // The first Go to Field is refused. The same move without another
    // edit succeeds without showing a second OnObjectSave dialog.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Retry refused move");
    common::wait_for_label(&mut app, "Script paused");
    type_value(&mut app, "8");
    common::click(&mut app, "Continue");
    common::wait_for_label(&mut app, "early count 2||1/4||2|26|8|");
    common::click(&mut app, "OK");
    // Sum of Amount was read early. Count first sees the entered 8 here.
    common::wait_for_label(&mut app, "0|3|26|20/6/8|8|8|20/24/8|52|8");
    common::click(&mut app, "OK");
    // The default quantity is visible once save starts, even after refusal.
    common::wait_for_label(&mut app, "20/Amount|1|1/4/1|1|2|6|8");
    // Keep the dialog open past the worker's 50 ms slice. Yielding
    // between the two steps must not cause another save trigger.
    std::thread::sleep(std::time::Duration::from_millis(75));
    common::click(&mut app, "OK");
    common::wait_for_label(&mut app, "0/Body|1|1/4/1|1|2|6|8");
    common::click(&mut app, "OK");
    // The early Count omits the line but the later Sum includes it.
    common::wait_for_label(&mut app, "average 26");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the reverted retry", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });

    // Returning to the stored text must replace the uncommitted assignment.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Enter assigned text");
    common::wait_until(&mut app, "the assigned text in its editor", |app| {
        !app.state().script_running()
            && app
                .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Body")
                .any(|n| n.accesskit_node().value().as_deref() == Some("assigned"))
    });
    type_value(&mut app, "original");
    save(&mut app, None, "6", "4", "24");
    let rows = om_hbam::HbamFile::open(folder.file())
        .unwrap()
        .records(NOTES)
        .unwrap();
    assert_eq!(
        rows.last()
            .unwrap()
            .text(fixture::BODY)
            .transpose()
            .unwrap()
            .as_deref(),
        Some("original")
    );

    // A refused background save leaves a prepared line. The next
    // OnObjectSave sees 7 in the calculation and lists, but the first
    // sums and minimum still include 3 (script-runtime.md 13.24).
    let retry_price = |app: &mut App| {
        enter_new_price(app);
        type_value(app, "3");
        common::click_portal_background(app);
        common::wait_for_label(app, "0|3|29|20/6/3|3|3|20/24/3|47|3");
        common::click(app, "OK");
        common::wait_until(app, "the refused price", |app| {
            !app.state().script_running()
                && app
                    .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
                    .any(|n| n.is_focused() && n.accesskit_node().value().as_deref() == Some("3"))
        });
        type_value(app, "7");
        // The input already says 7. The calculated label changes on Tab.
        assert!(app.query_by_label("3").is_some());
        app.key_press(egui::Key::Tab);
        common::wait_for_label(app, "0|3|29|20/6/7|7|7|20/24/7|47|3");
        common::click(app, "OK");
        common::wait_until(app, "the retried save", |app| !app.state().script_running());
        assert!(app.query_by_label("7").is_some());
        assert!(app.query_by_label("3").is_none());
    };
    retry_price(&mut app);

    // Editing a description leaves the retried amount on screen and
    // the first reading of 3 in the sum (script-runtime.md 13.24).
    app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Body")
        .nth(2)
        .unwrap()
        .click();
    app.run_steps(3);
    type_value(&mut app, "description");
    assert!(app
        .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Body")
        .any(|n| n.is_focused() && n.accesskit_node().value().as_deref() == Some("description")));
    assert!(app.query_by_label("7").is_some());
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Read saved amounts");
    common::wait_for_label(&mut app, "sum 47");
    common::click(&mut app, "OK");
    common::revert_record(&mut app);

    retry_price(&mut app);
    // Returning to the price keeps the last field save, even though
    // the background click originally prepared 3 (13.24).
    app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
        .nth(2)
        .unwrap()
        .click();
    common::wait_until(&mut app, "the saved price editor", |app| {
        app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
            .any(|n| n.is_focused() && n.accesskit_node().value().as_deref() == Some("7"))
    });
    type_value(&mut app, "4");
    assert!(app.query_by_label("7").is_some());
    app.key_press(egui::Key::Tab);
    common::wait_for_label(&mut app, "0|3|29|20/6/4|4|4|20/24/4|47|3");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the next price save", |app| {
        !app.state().script_running()
    });
    assert!(app.query_by_label("4").is_some());

    // Last sees the replacement of the default immediately. The
    // calculation still uses the default until the field is saved.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Read pending units");
    common::wait_for_label(&mut app, "Script paused");
    app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
        .nth(2)
        .unwrap()
        .click();
    app.run_steps(3);
    type_value(&mut app, "4");
    assert!(app.query_by_label("4").is_some());
    common::click(&mut app, "Continue");
    common::wait_for_label(&mut app, "units 1/4/4|4|4");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the quantity read", |app| {
        !app.state().script_running()
    });
    common::wait_for_label(&mut app, "16");
    common::revert_record(&mut app);

    // A background click prepares the line before OnObjectSave.
    // Its totals and lists must include the same row as on Tab.
    enter_new_price(&mut app);
    type_value(&mut app, "8");
    common::click_portal_background(&mut app);
    common::wait_for_label(&mut app, "0|3|34|20/6/8|8|8|20/24/8|52|8");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the new line commit", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });
    // The row is already clear in OnRecordCommit. A direct reference
    // reads the first match but Last includes the pending line (13.24).
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Read committed row");
    common::wait_for_label(&mut app, "row 0|20 commit 0|20|8|8");
    common::click(&mut app, "OK");
    let rows = om_hbam::HbamFile::open(folder.file())
        .unwrap()
        .records(NOTES)
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.last()
            .unwrap()
            .text(EXTENDED)
            .transpose()
            .unwrap()
            .as_deref(),
        Some("8")
    );

    // FileMaker Pro 26.1.1 gave 2/2 then 2/3 and Revert closed the
    // record. Leaving row 2 runs its OnObjectSave dialog.
    let amounts = || {
        let rows = om_hbam::HbamFile::open(folder.file())
            .unwrap()
            .records(NOTES)
            .unwrap();
        rows.iter()
            .map(|row| row.text(AMOUNT).transpose().unwrap())
            .collect::<Vec<_>>()
    };
    let before = amounts();
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Insert typed prices");
    common::wait_for_label(&mut app, "Saving in state 2");
    common::click(&mut app, "OK");
    common::wait_for_label(&mut app, "typed 0/2/2;0/2/3;0/0/0;");
    common::click(&mut app, "OK");
    // FileMaker Pro 26.1.1 gave 2/1 on blank row 3 and 2/2 after leaving
    // the price and inserting there again, Count and Sum unchanged.
    common::wait_for_label(&mut app, "Saving in state 2");
    common::click(&mut app, "OK");
    common::wait_for_label(&mut app, "blank 0/2/1/3/34;0/2/2/3/34;0/0/0/3/34;");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script's end", |app| {
        !app.state().script_running()
    });
    assert_eq!(app.state().error(), None);
    assert!(!common::unsaved(&app));
    assert_eq!(amounts(), before);

    // A line counted once its price was left stays counted after Set
    // Field replaces the price in a later script (inferred, #2017).
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Begin priced line");
    common::wait_for_label(&mut app, "Saving in state 2");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the begun line", |app| {
        !app.state().script_running() && common::unsaved(app)
    });
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Reprice begun line");
    common::wait_for_label(&mut app, "repriced 2/2;0/2/2");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the reverted line", |app| {
        !app.state().script_running() && !common::unsaved(app)
    });
    assert_eq!(amounts(), before);

    // Insert Text into Units refuses the line an insert into Amount
    // began (3) and keeps what the user typed there for the save.
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Insert into entered units");
    common::wait_for_label(&mut app, "Saving in state 2");
    common::click(&mut app, "OK");
    common::wait_for_label(&mut app, "Script paused");
    common::wait_until(&mut app, "the new line's units editor", |app| {
        app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
            .any(|n| n.is_focused())
    });
    type_value(&mut app, "4");
    common::click(&mut app, "Continue");
    common::wait_until(&mut app, "the refused insert", |app| {
        !app.state().script_running()
            && app
                .state()
                .error()
                .is_some_and(|e| e.contains("step 6 (Insert Text) is not supported here yet"))
    });
    assert!(app
        .query_all_by_role_and_label(egui::Role::TextInput, "Notes::Units")
        .any(|n| n.accesskit_node().value().as_deref() == Some("4")));
    common::click(&mut app, "OK");
    common::save_record(&mut app);
    common::wait_until(&mut app, "the saved line", |app| {
        app.state().is_settled() && !app.state().script_running() && !common::unsaved(app)
    });
    let rows = om_hbam::HbamFile::open(folder.file())
        .unwrap()
        .records(NOTES)
        .unwrap();
    assert_eq!(rows.len(), before.len() + 1);
    let line = rows.last().unwrap();
    for (field, expected) in [(AMOUNT, "11"), (UNITS, "4")] {
        assert_eq!(
            line.text(field).transpose().unwrap().as_deref(),
            Some(expected)
        );
    }

    // Saved prices 20, 6, 8 and 11. FileMaker Pro 26.1.1 changed 7 to
    // 11, read Sum 44, inserted 17 and kept Sum 44 with Min 17 and List
    // 33 and 17, before and after moving to row 1 (13.24,
    // [#1869](https://github.com/OpenMaker-Dev/openmaker/issues/1869)). Here
    // 6 becomes 12, Sum 51, then the stored 6 again, which is still an
    // entry over the 12, or 5. Revert keeps the stored prices and a commit
    // stores the inserted price, never the assignment.
    let before = amounts();
    let stored = before.iter().position(|a| a.as_deref() == Some("6"));
    for (script, price) in [
        ("Insert stored price over assignment", "6"),
        ("Insert over assigned price", "5"),
    ] {
        for commit in [false, true] {
            common::open_menu(&mut app, "Scripts");
            common::click(&mut app, script);
            for label in [
                "assigned 51".to_owned(),
                format!("inserted 0|51|{price}|20/{price}/8/11|{price}"),
                "Saving in state 2".to_owned(),
                format!("moved 1|51|{price}|20/{price}/8/11"),
            ] {
                common::wait_for_label(&mut app, &label);
                common::click(&mut app, "OK");
            }
            // The window keeps the insert, not the assignment it replaced.
            let shown = format!("${price}.00");
            common::wait_until(&mut app, "the inserted price on row 2", |app| {
                !app.state().script_running() && shows_price(app, &shown)
            });
            assert!(!shows_price(&app, "$12.00"));
            assert_eq!(app.state().error(), None);
            assert!(common::unsaved(&app));
            if commit {
                common::save_record(&mut app);
            } else {
                common::revert_record(&mut app);
            }
            common::wait_until(&mut app, "the closed record", |app| {
                app.state().is_settled() && !app.state().script_running() && !common::unsaved(app)
            });
            let mut expected = before.clone();
            if commit {
                expected[stored.unwrap()] = Some(price.into());
            }
            assert_eq!(amounts(), expected);
        }
    }

    // A second insert into the price, without selecting the row again,
    // replaces the assignment as the editor's baseline. Typing the
    // assigned 12 over it is still the user's change, and a commit
    // stores it (inferred).
    let shown = |app: &App, price: &str| {
        shows_price(app, price) || shows_price(app, &format!("${price}.00"))
    };
    let mut expected = amounts();
    expected[stored.unwrap()] = Some("12".into());
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Insert again over assigned price");
    common::wait_for_label(&mut app, "assigned 51");
    common::click(&mut app, "OK");
    common::wait_for_label(&mut app, "Script paused");
    common::wait_until(&mut app, "the first insert", |app| shown(app, "5"));
    common::click(&mut app, "Continue");
    common::wait_for_label(&mut app, "again 0|14");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the second insert", |app| {
        !app.state().script_running() && shown(app, "14")
    });
    app.query_all_by_role_and_label(egui::Role::TextInput, "Notes::Amount")
        .find(|n| matches!(n.accesskit_node().value().as_deref(), Some("14" | "$14.00")))
        .unwrap()
        .focus();
    app.run_steps(3);
    type_value(&mut app, "12");
    app.run_steps(3);
    assert!(shows_price(&app, "12"));
    assert!(common::unsaved(&app));
    common::save_record(&mut app);
    common::wait_for_label(&mut app, "Saving in state 2");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the saved price", |app| {
        app.state().is_settled() && !app.state().script_running() && !common::unsaved(app)
    });
    assert_eq!(amounts(), expected);
}

/// An insert on the selected portal row commits as the user's entry for
/// the entry rules (script-runtime.md 13.24), but its value is a step's.
/// Over a saved Amount whose text OpenMaker cannot read, which the step's
/// own expression read as empty, the commit is refused (3) and the stored
/// bytes stay, as for Set Field
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2042>).
#[test]
fn an_insert_on_a_portal_row_keeps_text_it_cannot_read() {
    use fixture::{NOTES, NOTES_OCCURRENCE, OCCURRENCE};
    use om_hbam::{serial, slot::uint_segment, OwnedNode};
    use om_scripts::{flag, Calculation, ScriptStep};

    const AMOUNT: u64 = 3;
    const UNITS: u64 = 4;
    const EXTENDED: u64 = 5;
    let mut names = fixture::calculated_names();
    names.add_field(NOTES, AMOUNT, "Amount");
    names.add_field(NOTES, UNITS, "Units");
    let mut context = om_formula::Context::new(&names);
    context.occurrence = Some(OCCURRENCE);
    let expr = om_formula::compile("Notes::Amount + 10", &context).unwrap();
    let amount = fixture::set_field_in(NOTES_OCCURRENCE, AMOUNT, "0").field_spec();
    let mut first = ScriptStep::new(99);
    first.value = 1;
    first.flags |= flag::MENU_SELECTION | flag::NO_INTERACT | flag::SELECT_ALL;
    let mut calculated = ScriptStep::new(77);
    calculated.flags |= flag::SELECT_ALL;
    calculated.set_field_spec(0, amount);
    let expr = Calculation::new(None, om_formula::polish::encode(&expr.expr));
    calculated.set_calculation(0, Some(&expr));
    let mut text = ScriptStep::new(61);
    text.flags |= flag::SELECT_ALL;
    text.set_field_spec(0, amount);
    text.set_text(0, Some("10"));
    let mut commit = ScriptStep::new(75);
    commit.flags |= flag::NO_INTERACT;
    let mut revert = ScriptStep::new(51);
    revert.flags |= flag::NO_INTERACT;
    let mut steps = vec![fixture::on(86, true)];
    for (insert, label) in [(calculated, "calculated"), (text, "text")] {
        let report = show(&format!(r#""{label} commit: " & Get ( LastError )"#));
        let (first, commit, revert) = (first.clone(), commit.clone(), revert.clone());
        steps.extend([first, insert, commit, report, revert]);
    }
    let mut root = related_tree(&[fixture::script(1, "Insert over unread", steps)]);
    // Number fields with a value index, Extended a stored calculation.
    for (field, name, kind) in [
        (AMOUNT, "Amount", 1),
        (UNITS, "Units", 1),
        (EXTENDED, "Extended", 2),
    ] {
        fixture::add_field(&mut root, NOTES, field, name, kind, 2, 0, 0x8000_0000, 0);
    }
    let formula = (NOTES, NOTES_OCCURRENCE);
    fixture::add_formula(&mut root, &names, formula, EXTENDED, 5, "Amount * Units");
    // Note 1 is Write tests' line, its Amount a lone surrogate in masked
    // SCSU, which does not decode.
    let surrogate = [0x0e, 0xd8, 0].map(|b| b ^ 0x5a).to_vec();
    let unread = OwnedNode::leaf(uint_segment(AMOUNT), surrogate.clone());
    let note = [uint_segment(NOTES), vec![5], serial::encode(1)];
    let task = om_scripts::text_node(&uint_segment(fixture::TASK), "Write tests");
    let units = om_scripts::text_node(&uint_segment(UNITS), "2");
    for cell in [task, units, unread.clone()] {
        root.put(
            &[&note[0][..], &note[1], &note[2], &cell.segment],
            cell.clone(),
        );
    }
    // A portal of `occurrence` on Tasks' layout with `field` on its rows.
    let put_portal = |root: &mut OwnedNode, occurrence: u64, field: u64| {
        use om_layout::encode::{bytes, double, rect, uint, PORTAL};
        let occurrence = om_hbam::serial::id_of_raw(occurrence).unwrap();
        let mut options = Vec::new();
        uint(2, occurrence, &mut options);
        uint(3, 1, &mut options);
        double(6, 3.0, &mut options);
        let bounds = om_layout::Rect {
            top: 60.0,
            left: 10.0,
            bottom: 140.0,
            right: 410.0,
            ..Default::default()
        };
        let mut portal = Vec::new();
        uint(1, u64::from(PORTAL), &mut portal);
        uint(2, 2, &mut portal);
        bytes(4, &rect(&bounds), &mut portal);
        uint(6, 3, &mut portal);
        bytes(15, &options, &mut portal);
        let editor = om_layout::encode::portal_field_object(
            3,
            &om_layout::Rect {
                bottom: 20.0,
                right: 120.0,
                ..Default::default()
            },
            occurrence,
            field,
        );
        let layout = uint_segment(fixture::LAYOUT);
        let store = root.at_mut(&[&[4], &[5], &layout, &[7]]).unwrap();
        let store = store.value.as_mut().unwrap();
        *store = om_layout::encode::append_to_store(store, &[2], &[portal, editor]);
    };
    put_portal(&mut root, NOTES_OCCURRENCE, AMOUNT);
    let folder = Folder::new("insert-over-unread");
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Insert over unread");
    for label in ["calculated commit: 3", "text commit: 3"] {
        common::wait_for_label(&mut app, label);
        common::click(&mut app, "OK");
    }
    common::wait_until(&mut app, "the script's end", |app| {
        app.state().is_settled() && !app.state().script_running() && !common::unsaved(app)
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    let file = om_hbam::HbamFile::open(folder.file()).unwrap();
    let kept = om_hbam::Cell::from_owned(&unread);
    assert_eq!(file.cell(NOTES, 1, AMOUNT).unwrap(), Some(kept));
    assert_eq!(file.cell(NOTES, 1, EXTENDED).unwrap(), None);
    drop(app);

    // A self-join row is the window's own record. Task 1's Name is the
    // lone surrogate. The user types over it without saving, then Set
    // Field on the portal's row replaces what they typed: the commit's
    // Name is the step's value, refused (3) as without the typing, and
    // Echo (`Name & "!"`) is not stored.
    const OTHER: u64 = 0xd0_0005;
    const ECHO: u64 = 30;
    let set_name = fixture::set_field_in(OTHER, fixture::NAME, "\"From script\"");
    let report = show(r#""self commit: " & Get ( LastError )"#);
    let steps = vec![
        fixture::on(86, true),
        first,
        set_name,
        commit,
        report,
        revert,
    ];
    let mut root = related_tree(&[fixture::script(1, "Set over typed", steps)]);
    fixture::add_occurrence(&mut root, OTHER, "Other", fixture::TABLE);
    // Count = Count: task 1's only match is itself.
    let count = fixture::COUNT;
    fixture::add_relationship(&mut root, 4, (OCCURRENCE, count), 0, (OTHER, count));
    fixture::add_field(&mut root, fixture::TABLE, ECHO, "Echo", 2, 1, 0, 0, 0);
    let formula = (fixture::TABLE, OCCURRENCE);
    fixture::add_formula(&mut root, &names, formula, ECHO, 5, r#"Name & "!""#);
    let unread = OwnedNode::leaf(uint_segment(fixture::NAME), surrogate);
    let task = [uint_segment(fixture::TABLE), vec![5], serial::encode(1)];
    root.put(
        &[&task[0][..], &task[1], &task[2], &unread.segment],
        unread.clone(),
    );
    put_portal(&mut root, OTHER, fixture::NAME);
    let folder = Folder::new("set-over-typed-self");
    fixture::write_tree(&folder.file(), &root);
    let mut app = self::app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    replace(&mut app, "Name", "From user");
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Set over typed");
    common::wait_for_label(&mut app, "self commit: 3");
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script's end", |app| {
        app.state().is_settled() && !app.state().script_running() && !common::unsaved(app)
    });
    let file = om_hbam::HbamFile::open(folder.file()).unwrap();
    let kept = om_hbam::Cell::from_owned(&unread);
    assert_eq!(
        file.cell(fixture::TABLE, 1, fixture::NAME).unwrap(),
        Some(kept)
    );
    assert_eq!(file.cell(fixture::TABLE, 1, ECHO).unwrap(), None);
}

fn local_first_related(probe: RelatedProbe) {
    use fixture::{BODY, NAME, NOTES, NOTES_OCCURRENCE, OCCURRENCE, TABLE, TASK};
    use om_hbam::HbamFile;
    use om_scripts::{flag, Calculation, FieldSpec, ScriptStep, StoredKey};

    const RESULT: u64 = 3;
    const AMOUNT: u64 = 4;
    let replacing = matches!(probe, RelatedProbe::ReplacingAmount { .. });
    let intermediate_commit = matches!(
        probe,
        RelatedProbe::ReplacingAmount {
            intermediate_commit: true
        }
    );
    let refuses = matches!(probe, RelatedProbe::CalculatedMatchKey);
    let validated = matches!(probe, RelatedProbe::ValidatedUuidKey);
    let result_name = if replacing { "Amount" } else { "Position" };
    let mut names = fixture::calculated_names();
    names.add_field(NOTES, RESULT, result_name);
    let amount = if validated {
        names.add_field(NOTES, AMOUNT, "Amount");
        " & \"|\" & Notes::Amount"
    } else {
        ""
    };
    let calc = |text: &str| {
        let mut context = om_formula::Context::new(&names);
        context.occurrence = Some(OCCURRENCE);
        let compiled = om_formula::compile(text, &context).unwrap();
        Calculation::new(
            Some(om_formula::formatted::encode(&compiled.tokens)),
            om_formula::polish::encode(&compiled.expr),
        )
    };
    let set_related = |field, expression| {
        let mut step = ScriptStep::new(76);
        step.set_field_spec(
            0,
            Some(FieldSpec::new(
                StoredKey::from_id(NOTES_OCCURRENCE).unwrap(),
                StoredKey::from_id(field).unwrap(),
                1,
            )),
        );
        step.set_calculation(0, Some(&calc(expression)));
        step
    };
    let mut pending = show("\"\"");
    pending.set_calculation(
        1,
        Some(&calc(&format!(
            "Get ( LastError ) & \"|\" & Count ( Notes::Task ) & \"|\" & Notes::{result_name} & \"|\" & Notes::Task{amount}",
        ))),
    );
    let mut commit = ScriptStep::new(75);
    commit.flags |= flag::NO_INTERACT;
    let mut report = show("\"\"");
    report.set_calculation(
        1,
        Some(&calc(&format!(
            "Get ( LastError ) & \"|\" & Notes::{result_name}{amount}"
        ))),
    );
    let mut steps = vec![
        fixture::on(86, true),
        fixture::set_field(NAME, "\"fresh key\""),
        set_related(BODY, "\"linked\""),
        pending,
    ];
    if validated {
        steps.push(set_related(AMOUNT, "25"));
    }
    if replacing {
        if intermediate_commit {
            let mut after_commit = show("\"\"");
            after_commit.set_calculation(
                1,
                Some(&calc(
                    "\"first commit|\" & Get ( LastError ) & \"|\" & Notes::Amount",
                )),
            );
            steps.extend([commit.clone(), after_commit]);
        }
        let mut assigned = show("\"\"");
        assigned.set_calculation(
            1,
            Some(&calc(
                "\"pending|\" & Get ( LastError ) & \"|\" & Notes::Amount",
            )),
        );
        steps.extend([set_related(RESULT, "25"), assigned]);
    }
    steps.push(commit);
    steps.push(report);
    if refuses {
        let mut revert = ScriptStep::new(51);
        revert.flags |= flag::NO_INTERACT;
        steps.push(revert);
    }
    let script = fixture::script(1, "Create first match", steps);
    let mut root = related_tree(&[script]);
    fixture::set_field_options(&mut root, TABLE, NAME, 0x10000);
    let (kind, options, formula, tag) = match probe {
        RelatedProbe::Position => (2, 0x0008_0000, "Get ( RecordNumber )", "related-position"),
        RelatedProbe::IndexedPosition => (
            2,
            0x8008_0000,
            "Get ( RecordNumber )",
            "related-position-uuid",
        ),
        RelatedProbe::ValidatedUuidKey => (
            2,
            0x8008_0000,
            "Get ( RecordNumber )",
            "related-position-validated-uuid",
        ),
        RelatedProbe::CalculatedMatchKey => (
            2,
            0x8008_0000,
            "Get ( RecordNumber )",
            "related-position-calculated-key",
        ),
        RelatedProbe::ReplacingAmount {
            intermediate_commit,
        } => (
            1,
            0x0000_0088,
            "If ( IsEmpty ( Self ) ; 0 ; Self + 1 )",
            if intermediate_commit {
                "related-replacing-self"
            } else {
                "related-replacing-self-no-intermediate-commit"
            },
        ),
    };
    fixture::add_field(
        &mut root,
        NOTES,
        RESULT,
        result_name,
        kind,
        2,
        0,
        options,
        0,
    );
    fixture::add_formula(
        &mut root,
        &names,
        (NOTES, NOTES_OCCURRENCE),
        RESULT,
        5,
        formula,
    );
    if !matches!(probe, RelatedProbe::Position) {
        fixture::set_field_options(&mut root, NOTES, TASK, 0xa000_0088);
        fixture::add_formula(
            &mut root,
            &names,
            (NOTES, NOTES_OCCURRENCE),
            TASK,
            5,
            if refuses {
                "\"calculated key\""
            } else {
                "Get ( UUID )"
            },
        );
    }
    if validated {
        fixture::set_field_validation(&mut root, NOTES, TASK, 0x0000_041c);
        fixture::add_field(&mut root, NOTES, AMOUNT, "Amount", 1, 2, 0, 0x8000_0008, 0);
        fixture::add_formula(
            &mut root,
            &names,
            (NOTES, NOTES_OCCURRENCE),
            AMOUNT,
            5,
            "If ( IsEmpty ( Self ) ; 0 ; Self )",
        );
    }
    let folder = Folder::new(tag);
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Create first match");
    let initial = if refuses {
        "0|0||"
    } else if replacing {
        "0|1|0|fresh key"
    } else if validated {
        "0|1|1|fresh key|0"
    } else {
        "0|1|1|fresh key"
    };
    common::wait_for_label(&mut app, initial);
    let before_commit = HbamFile::open(folder.file())
        .unwrap()
        .records(NOTES)
        .unwrap();
    assert!(before_commit
        .iter()
        .all(|row| { row.text(BODY).transpose().unwrap().as_deref() != Some("linked") }));
    common::click(&mut app, "OK");
    if intermediate_commit {
        common::wait_for_label(&mut app, "first commit|0|0");
        let saved_rows = HbamFile::open(folder.file())
            .unwrap()
            .records(NOTES)
            .unwrap();
        let linked = saved_rows
            .iter()
            .find(|row| row.text(BODY).transpose().unwrap().as_deref() == Some("linked"))
            .unwrap();
        assert_eq!(
            linked.text(RESULT).transpose().unwrap().as_deref(),
            Some("0")
        );
        common::click(&mut app, "OK");
    }
    if replacing {
        common::wait_for_label(&mut app, "pending|0|26");
        common::click(&mut app, "OK");
    }
    let committed = if refuses {
        "3|"
    } else if replacing {
        "0|26"
    } else if validated {
        "0|1|25"
    } else {
        "0|1"
    };
    common::wait_for_label(&mut app, committed);
    common::click(&mut app, "OK");
    common::wait_until(&mut app, "the script to finish", |app| {
        !app.state().script_running()
    });
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Close");
    common::wait_until(&mut app, "the local file to close", |a| {
        !a.state().is_open()
    });
    let file = HbamFile::open(folder.file()).unwrap();
    let rows = file.records(NOTES).unwrap();
    if refuses {
        assert_eq!(rows, before_commit);
        return;
    }
    let child = rows
        .iter()
        .find(|row| row.text(BODY).transpose().unwrap().as_deref() == Some("linked"))
        .unwrap();
    assert_eq!(
        child.text(TASK).transpose().unwrap().as_deref(),
        Some("fresh key")
    );
    assert_eq!(
        child.text(RESULT).transpose().unwrap().as_deref(),
        Some(if replacing { "26" } else { "1" })
    );
    if validated {
        assert_eq!(
            child.text(AMOUNT).transpose().unwrap().as_deref(),
            Some("25")
        );
    }
}

#[test]
fn scripted_close_file_preserves_a_peer_windows_layout_draft() {
    use egui_kittest::kittest::By;
    use om_scripts::ScriptStep;

    for capture in [false, true] {
        let folder = Folder::new("close-peer-layout");
        let named_step = |id| {
            let mut step = ScriptStep::new(id);
            step.set_calculation(0, Some(&fixture::calc("\"Peer\"")));
            step
        };
        let scripts = [
            fixture::script(1, "Open peer", vec![named_step(33)]),
            fixture::script(
                2,
                "Close peer",
                vec![
                    fixture::on(86, capture),
                    named_step(34),
                    show("\"Close result \" & Get ( LastError )"),
                ],
            ),
        ];
        let mut root = fixture::tree(&scripts, true);
        fixture::add_local_accounts(&mut root);
        add_name_field(&mut root);
        fixture::write_tree(&folder.file(), &root);

        let mut peer = fixture::tree(&[fixture::script(1, "Blank", vec![])], true);
        fixture::add_local_accounts(&mut peer);
        add_name_field(&mut peer);
        fixture::write_tree(&folder.0.join("Peer.fmp12"), &peer);

        let mut app = app();
        common::show_open_file(&mut app);
        choose(&mut app, &folder.file());
        sign_in(&mut app, fixture::PASSWORD);
        wait_open(&mut app);
        let run = |app: &mut App, script| {
            app.query_all(By::new().role(egui::Role::Button).label("Scripts"))
                .next()
                .unwrap()
                .click_accesskit();
            app.run_steps(3);
            common::click(app, script);
        };
        run(&mut app, "Open peer");
        common::wait_until(&mut app, "peer window", |a| {
            !a.state().script_running()
                && a.state().window_name().starts_with("Peer")
                && a.state().is_settled()
        });
        app.get_all_by_label("Edit Layout").last().unwrap().click();
        let object = "Field: Name (object 1)";
        common::wait_for_label(&mut app, object);
        let original = app.get_by_label(object).rect();
        let from = original.center();
        let to = from + egui::vec2(40.0, 45.0);
        let left_mouse = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        app.event(egui::Event::PointerMoved(from));
        app.event(left_mouse(from, true));
        app.step();
        for quarter in 1..=4 {
            app.event(egui::Event::PointerMoved(
                from.lerp(to, quarter as f32 / 4.0),
            ));
            app.step();
        }
        app.event(left_mouse(to, false));
        app.run_steps(3);
        assert!(app.state().layout_unsaved());
        let moved = app.get_by_label(object).rect();
        assert_ne!(moved, original);

        let select = |app: &mut App, title: &str| {
            {
                let mut menus = app.query_all(By::new().role(egui::Role::Button).label("Window"));
                let menu = if title == "Tasks" {
                    menus.next_back()
                } else {
                    menus.next()
                };
                menu.unwrap().click_accesskit();
            }
            app.run_steps(3);
            app.get_by_role_and_label(egui::Role::Button, title)
                .click_accesskit();
            common::wait_until(app, title, |a| a.state().window_name().starts_with(title));
        };
        select(&mut app, "Tasks");
        run(&mut app, "Close peer");
        if !capture {
            common::wait_until(&mut app, "layout draft alert", |a| {
                a.state().error().is_some() || a.query_by_label_contains("Close result ").is_some()
            });
            assert!(app
                .state()
                .error()
                .is_some_and(|s| s.contains("Save Layout")));
            common::click(&mut app, "OK");
        }
        common::wait_until(&mut app, "Close File result", |a| {
            a.query_by_label_contains("Close result ").is_some()
        });
        assert!(app.query_by_label("Close result 3").is_some());
        common::click(&mut app, "OK");
        common::wait_until(&mut app, "script to finish", |a| {
            !a.state().script_running()
        });
        assert_eq!(app.state_mut().window_titles().len(), 2);
        select(&mut app, "Peer ()");
        assert!(app.state().layout_unsaved());
        assert_eq!(app.get_by_label(object).rect(), moved);

        common::open_menu(&mut app, "Layouts");
        common::click(&mut app, "Revert Layout");
        assert!(!app.state().layout_unsaved());
        select(&mut app, "Tasks");
        run(&mut app, "Close peer");
        common::wait_for_label(&mut app, "Close result 0");
        assert_eq!(app.state_mut().window_titles(), ["Tasks"]);
        common::click(&mut app, "OK");
    }
}

/// A field step rewrites a bare time and a date into the field's type
/// before the draft is visible; Duplicate copies a stored time alone.
/// FileMaker Pro 26.1.1 read and stored `02/28/2024` and `01/02/26` set by
/// name as `2/28/2024` and `1/2/2026` (auto-entry.md, Script locals at New
/// Record); a date that does not exist keeps its text. A date copied from
/// a Date field keeps its stored spelling, as on OpenMaker Server. When
/// the entry rules refuse only `1/2/2026`, the given text is kept if it is
/// the same date under the same index key (`01/02/2026`, which a value
/// list of a text field holds, and a find for `1/2/2026` finds); `1/2/26`
/// is not (the index keys no two-digit year), so Set Field fails with the
/// six-character limit's 511 and the field keeps its value
/// ([#2278](https://github.com/OpenMaker-Dev/openmaker/issues/2278)).
#[test]
fn field_steps_rewrite_dates_and_stamps_and_duplicate_keeps_a_time_only_stamp() {
    use fixture::{CODE, NAME, OCCURRENCE, TABLE};
    use om_hbam::slot::uint_segment;
    use om_scripts::ScriptStep;

    const STAMP: u64 = 40;
    const AT: u64 = 41;
    const DUE: u64 = 42;
    const SHORT: u64 = 43;
    const SOURCE: u64 = 44;
    let folder = Folder::new("timestamp-copy");
    let read = r#"GetAsText ( GetField ( "Tasks::Stamp" ) )"#;
    let due = r#"GetAsText ( GetField ( "Tasks::Deadline" ) )"#;
    let limited = r#"GetAsText ( GetField ( "Tasks::Short" ) )"#;
    let into = |field: &str, text: &str| {
        let mut step = ScriptStep::new(147);
        step.flags |= om_scripts::flag::FIELD_SPEC_BY_CALC;
        step.set_calculation(0, Some(&fixture::calc(text)));
        step.set_calculation(1, Some(&fixture::calc(&format!(r#""Tasks::{field}""#))));
        step
    };
    let by_name = |text: &str| into("Deadline", text);
    let mut commit = ScriptStep::new(75);
    commit.flags |= om_scripts::flag::NO_INTERACT;
    let script = fixture::script(
        1,
        "Check stamp",
        vec![
            fixture::on(86, true),
            fixture::set_variable("$original", "Get ( RecordID )"),
            ScriptStep::new(8), // Duplicate Record
            commit.clone(),
            fixture::set_variable(
                "$copy",
                &format!(r#"If ( Get ( RecordID ) <> $original ; {read} ; "no copy" )"#),
            ),
            fixture::set_field(STAMP, r#""09:41:43""#),
            fixture::set_variable("$draft", read),
            commit.clone(),
            fixture::set_variable("$saved", read),
            // A Time field holding `13` (an hour alone), which reads as
            // its stored text, is written into the Timestamp as its time,
            // not as text the Timestamp cannot read.
            fixture::set_field(STAMP, r#"GetField ( "Tasks::At" )"#),
            by_name(r#""02/28/2024""#),
            fixture::set_variable("$padded", due),
            fixture::set_field(DUE, r#""01/02/26""#),
            fixture::set_variable("$short", due),
            by_name(r#""02/30/2024""#),
            fixture::set_variable("$invalid", due),
            fixture::set_field(DUE, r#"GetField ( "Tasks::Source" )"#),
            fixture::set_variable("$copied", due),
            by_name(r#""01/02/26""#),
            into("Short", r#""1/2/26""#),
            fixture::set_variable(
                "$limited",
                &format!(r#"Get ( LastError ) & "/" & {limited}"#),
            ),
            into("Code", r#""01/02/2026""#),
            fixture::set_variable(
                "$listed",
                r#"Get ( LastError ) & "/" & GetAsText ( GetField ( "Tasks::Code" ) )"#,
            ),
            commit,
            fixture::set_variable("$committed", "Get ( LastError )"),
            ScriptStep::new(22), // Enter Find Mode
            into("Code", r#""1/2/2026""#),
            ScriptStep::new(28), // Perform Find
            fixture::set_variable("$found", r#"Get ( LastError ) & "/" & Get ( FoundCount )"#),
            show(&format!(
                r#"$copy & "|" & $draft & "|" & $saved & "|" & {read} & "|" & GetField ( "Tasks::At" ) & "|" & $padded & "|" & $short & "|" & $invalid & "|" & $copied & "|" & {due} & "|" & $limited & "|" & $listed & "|" & $committed & "|" & $found"#
            )),
        ],
    );
    let mut root = fixture::tree(&[script], true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    // A non-replacing auto-entry is copied from the original record.
    fixture::add_field(&mut root, TABLE, STAMP, "Stamp", 1, 5, 0, 8, 0);
    // A table's field names are unique; the fixture has a Due (3).
    fixture::add_field(&mut root, TABLE, DUE, "Deadline", 1, 3, 0, 0, 0);
    // At most six characters, validated Always.
    fixture::add_field(&mut root, TABLE, SHORT, "Short", 1, 3, 0, 0, 0x600);
    fixture::set_field_byte_limit(&mut root, TABLE, SHORT, 6);
    fixture::add_field(&mut root, TABLE, SOURCE, "Source", 1, 3, 0, 0, 0);
    // Code as a Date that must be one of Name's values, validated Always.
    fixture::add_field(&mut root, TABLE, CODE, "Code", 1, 3, 0, 0, 0);
    fixture::code_in_list_of(&mut root, NAME);
    fixture::add_formula(
        &mut root,
        &fixture::names(),
        (TABLE, OCCURRENCE),
        STAMP,
        5,
        r#""""#,
    );
    fixture::add_field(&mut root, TABLE, AT, "At", 1, 4, 0, 0, 0);
    for (field, text) in [
        (STAMP, "3:44:33 AM"),
        (AT, "13"),
        (SOURCE, "01/02/2026"),
        (NAME, "01/02/2026"),
    ] {
        root.put(
            &[
                &uint_segment(TABLE),
                &[5],
                &om_hbam::serial::encode(1),
                &uint_segment(field),
            ],
            om_scripts::text_node(&[], text),
        );
    }
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Check stamp");
    common::wait_for_label(
        &mut app,
        "3:44:33 AM|1/1/0001 9:41:43 AM|1/1/0001 9:41:43 AM|1/1/0001 1:00 PM|13|2/28/2024|\
         1/2/2026|02/30/2024|01/02/2026|1/2/2026|511/|0/01/02/2026|0|0/1",
    );
    common::click(&mut app, "OK");
    let rows = om_hbam::HbamFile::open(folder.file())
        .unwrap()
        .records(TABLE)
        .unwrap();
    let stored = |field| -> Vec<_> {
        rows.iter()
            .filter_map(|row| row.text(field).transpose().unwrap())
            .collect()
    };
    assert_eq!(stored(DUE), ["1/2/2026"]);
    assert!(stored(SHORT).is_empty());
    assert_eq!(stored(CODE), ["01/02/2026"]);
}

/// Set Field keeps a color or a size it gives a Text field's new text,
/// stored as a calculation's are (record-writes.md), and refuses a face,
/// a style on a Number field and the stored text in a new style alone
/// with 3, leaving the field as it was
/// ([#1990](https://github.com/OpenMaker-Dev/openmaker/issues/1990)).
/// Plain text stays an unformatted cell, and so does an auto-entered
/// account name that replaces styled text of its length. A styled global
/// is refused too, even set to itself, keeping its stored color, and so is
/// a related field, even with the value another note holds. Before Commit
/// a script reads the styled value with its color, and the saved one
/// while another field's change is held, so writing either back keeps it;
/// a stored calculation of it, computed then from its text alone, reads
/// as error 3
/// ([#2391](https://github.com/OpenMaker-Dev/openmaker/issues/2391)). So
/// does styled text an auto-entered value replaces at Commit, a replacing
/// formula's (even of the same text) or the account name: a Set Field
/// reading it returns 3 and leaves its field empty.
/// Insert Calculated Result joins its styled text to the field's text,
/// plain or styled, in the draft or stored, and a face is 3, leaving the
/// draft, as is stored text in a color whose alpha it would not keep
/// ([#2389](https://github.com/OpenMaker-Dev/openmaker/issues/2389)).
#[test]
fn set_field_saves_a_color_or_size_and_refuses_other_styles() {
    use fixture::{BODY, COUNT, NAME, NOTES, NOTES_OCCURRENCE, SETTING, TABLE, TASK};
    use om_hbam::slot::uint_segment;
    use om_hbam::{serial, OwnedNode, RidList};

    const NOTE: u64 = 40;
    const BIG: u64 = 41;
    const LOUD: u64 = 42;
    const WHO: u64 = 43;
    const OTHER: u64 = 44;
    const COPY: u64 = 45;
    const AUTO: u64 = 46;
    const TARGET: u64 = 47;
    const LINE: u64 = 48;
    const MORE: u64 = 49;
    const FAINT: u64 = 50;
    const ZERO: u64 = 51;
    let folder = Folder::new("styled-set-field");
    let mut commit = om_scripts::ScriptStep::new(75);
    commit.flags |= om_scripts::flag::NO_INTERACT;
    let error = |name: &str| fixture::set_variable(name, "Get ( LastError )");
    // Insert Calculated Result [Tasks::field; text], at the field's end.
    let insert = |field, text: &str| {
        let set = fixture::set_field(field, text);
        let mut step = om_scripts::ScriptStep::new(77);
        step.set_field_spec(0, set.field_spec());
        step.set_calculation(0, set.calculation(0).as_ref());
        step
    };
    let blue = r#"TextColor ( "blue" ; RGB ( 0 ; 0 ; 255 ) )"#;
    let script = fixture::script(
        1,
        "Style",
        vec![
            fixture::on(86, true),
            // Twice: the second sets the value the draft already holds.
            fixture::set_field(NOTE, r#"TextColor ( "Overdue" ; RGB ( 255 ; 0 ; 0 ) )"#),
            fixture::set_field(NOTE, r#"TextColor ( "Overdue" ; RGB ( 255 ; 0 ; 0 ) )"#),
            error("$red"),
            // Read before Commit with its color, and written back with it
            // (#2391).
            fixture::set_variable(
                "$css",
                r#"PatternCount ( GetAsCSS ( GetField ( "Tasks::Note" ) ) ; "FF0000" )"#,
            ),
            fixture::set_field(NOTE, r#"GetField ( "Tasks::Note" ) & "!""#),
            error("$again"),
            // A stored calculation of it, computed before Commit from its
            // text alone, is not read.
            fixture::set_variable("$copy", r#"EvaluationError ( GetField ( "Tasks::Copy" ) )"#),
            // Auto's replacing formula enters Note's red text over this
            // green one at Commit.
            fixture::set_field(AUTO, r#"TextColor ( "Overdue!" ; RGB ( 0 ; 128 ; 0 ) )"#),
            fixture::set_field(TARGET, r#"GetField ( "Tasks::Auto" ) & "!""#),
            error("$auto"),
            fixture::set_field(BIG, r#"TextSize ( "Big" ; 24 )"#),
            error("$big"),
            fixture::set_field(LOUD, r#"TextStyleAdd ( "Loud" ; Bold )"#),
            error("$bold"),
            fixture::set_field(COUNT, "TextColor ( 5 ; RGB ( 255 ; 0 ; 0 ) )"),
            error("$number"),
            // Task 1's note is note 2; note 1 already holds this value.
            fixture::set_field_in(
                NOTES_OCCURRENCE,
                BODY,
                r#"TextColor ( "Red" ; RGB ( 255 ; 0 ; 0 ) )"#,
            ),
            error("$related"),
            // The stored text in a new style alone.
            fixture::set_field(NAME, "TextColor ( Tasks::Name ; RGB ( 255 ; 0 ; 0 ) )"),
            error("$restyled"),
            fixture::set_field(NAME, r#""Plain""#),
            // Replaced by the account name, "Admin", on commit.
            fixture::set_field(WHO, r#"TextColor ( "Hello" ; RGB ( 255 ; 0 ; 0 ) )"#),
            fixture::set_field(TARGET, r#"GetField ( "Tasks::Who" ) & "!""#),
            error("$who"),
            fixture::set_field(SETTING, "Tasks::Setting"),
            error("$global"),
            // Into plain text, then into the styled text it left.
            fixture::set_field(LINE, r#""Plain ""#),
            insert(LINE, blue),
            insert(LINE, r#"TextSize ( "!" ; 24 )"#),
            // Into the stored "Red" in red.
            insert(MORE, blue),
            error("$inserted"),
            insert(MORE, r#"TextStyleAdd ( "x" ; Bold )"#),
            error("$face"),
            insert(FAINT, blue),
            error("$faint"),
            insert(ZERO, blue),
            error("$zero"),
            commit.clone(),
            error("$saved"),
            // The saved color, read while another field's change is held.
            fixture::set_field(OTHER, r#""x""#),
            fixture::set_variable(
                "$stored",
                r#"PatternCount ( GetAsCSS ( GetField ( "Tasks::Note" ) ) ; "FF0000" )"#,
            ),
            fixture::set_field(NOTE, r#"GetField ( "Tasks::Note" ) & "?""#),
            commit.clone(),
            // A new record is held in the window's record session.
            om_scripts::ScriptStep::new(7), // New Record/Request
            fixture::set_field(NOTE, r#"TextColor ( "New" ; RGB ( 255 ; 0 ; 0 ) )"#),
            commit,
            show(
                r#"$red & "|" & $css & "|" & $again & "|" & $copy & "|" & $auto & "|" & $stored & "|" & $big & "|" & $bold & "|" & $number & "|" & $related & "|" & $restyled & "|" & $who & "|" & $global & "|" & PatternCount ( GetAsCSS ( Tasks::Setting ) ; "FF0000" ) & "|" & $inserted & "|" & $face & "|" & $faint & "|" & $zero & "|" & $saved & "|" & Get ( LastError )"#,
            ),
        ],
    );
    let mut root = fixture::tree(&[script], true);
    fixture::add_local_accounts(&mut root);
    add_name_field(&mut root);
    for (id, name) in [
        (NOTE, "Note"),
        (BIG, "Big"),
        (LOUD, "Loud"),
        (OTHER, "Other"),
        (TARGET, "Target"),
        (LINE, "Line"),
        (MORE, "More"),
        (FAINT, "Faint"),
        (ZERO, "Zero"),
    ] {
        fixture::add_field(&mut root, TABLE, id, name, 1, 1, 0, 0, 0);
    }
    // Auto enters Note, replacing an existing value.
    fixture::add_field(&mut root, TABLE, AUTO, "Auto", 1, 1, 0, 0x88, 0);
    // Modification account name (variable 9).
    fixture::add_field(&mut root, TABLE, WHO, "Who", 1, 1, 9, 0x1, 0);
    // Copy, a stored Text calculation of Note.
    fixture::add_field(&mut root, TABLE, COPY, "Copy", 2, 1, 0, 0, 0);
    let mut names = fixture::names();
    names.add_field(TABLE, NOTE, "Note");
    for field in [COPY, AUTO] {
        fixture::add_formula(
            &mut root,
            &names,
            (TABLE, fixture::OCCURRENCE),
            field,
            5,
            "Note",
        );
    }
    let red = vec![0, 4, 0, 0, 0, 0, 0, 12, 255, 0, 0, 255, 0];
    // "Red" stored in red: the text's byte and character counts, its
    // SCSU bytes and one run of the style.
    let red_text = || {
        let mut runs = Vec::new();
        for word in [1u32, 0, 0, 1, 1, red.len() as u32] {
            runs.extend(word.to_be_bytes());
        }
        runs.extend(&red);
        let mut cell = OwnedNode::default();
        let header = [3u32.to_be_bytes(), 3u32.to_be_bytes()].concat();
        cell.put(&[&[0]], OwnedNode::leaf(Vec::new(), header));
        cell.put(&[&[1]], om_scripts::text_node(&[], "Red"));
        cell.put(&[&[0xff], &[1]], OwnedNode::leaf(Vec::new(), runs));
        cell
    };
    root.put(
        &[&uint_segment(TABLE), &[8], &uint_segment(SETTING)],
        red_text(),
    );
    // Record 1's More holds it too, under the header the record writer
    // reads its runs with (the byte and character counts, then 5).
    let mut more = red_text();
    let header = [3u32, 3, 5].map(u32::to_be_bytes).concat();
    more.put(&[&[0]], OwnedNode::leaf(Vec::new(), header.clone()));
    root.put(
        &[
            &uint_segment(TABLE),
            &[5],
            &serial::encode(1),
            &uint_segment(MORE),
        ],
        more,
    );
    // Its Faint holds "Red" in red at alpha 128, which a calculation reads
    // as red alone, and Zero in an explicit size of 0 points, which a
    // calculation reads as no size; each then a terminal run of the
    // default style.
    let faint = vec![0, 4, 0, 0, 0, 0, 0, 12, 255, 0, 0, 128, 0];
    let zero = vec![0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0];
    let plain = vec![0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 255, 0];
    for (field, style) in [(FAINT, &faint), (ZERO, &zero)] {
        let mut runs = Vec::new();
        for word in [2u32, 0, 1, 3, 0, 2, 1, 13] {
            runs.extend(word.to_be_bytes());
        }
        runs.extend(&plain);
        runs.extend([1u32, 13].map(u32::to_be_bytes).concat());
        runs.extend(style);
        let mut cell = red_text();
        cell.put(&[&[0]], OwnedNode::leaf(Vec::new(), header.clone()));
        cell.put(&[&[0xff], &[1]], OwnedNode::leaf(Vec::new(), runs));
        root.put(
            &[
                &uint_segment(TABLE),
                &[5],
                &serial::encode(1),
                &uint_segment(field),
            ],
            cell,
        );
    }
    // Tasks::Name = Notes::Task (relationship 1): task 1's note is note 2,
    // "w". Note 1, task 2's, holds "Red" in red.
    fixture::add_field(&mut root, NOTES, TASK, "Task", 1, 1, 0, 0, 0);
    fixture::add_relationship(
        &mut root,
        1,
        (fixture::OCCURRENCE, NAME),
        0,
        (NOTES_OCCURRENCE, TASK),
    );
    let notes = uint_segment(NOTES);
    for (record, field, cell) in [
        (1, TASK, om_scripts::text_node(&[], "Ship")),
        (1, BODY, red_text()),
        (2, TASK, om_scripts::text_node(&[], "Write tests")),
        (2, BODY, om_scripts::text_node(&[], "w")),
    ] {
        let path = [
            &notes[..],
            &[5],
            &serial::encode(record),
            &uint_segment(field),
        ];
        root.put(&path, cell);
    }
    let ids: RidList = (1..=2).collect();
    root.put(&[&notes, &[0x0d]], ids.to_node(Vec::new()));
    root.put(&[&notes, &[0]], OwnedNode::leaf(Vec::new(), vec![1, 2]));
    fixture::write_tree(&folder.file(), &root);
    let mut app = app();
    common::open_menu(&mut app, "File");
    common::click(&mut app, "Open...");
    choose(&mut app, &folder.file());
    sign_in(&mut app, fixture::PASSWORD);
    wait_open(&mut app);
    common::open_menu(&mut app, "Scripts");
    common::click(&mut app, "Style");
    common::wait_for_label(&mut app, "0|1|0|3|3|1|0|3|3|3|3|3|3|1|0|3|3|3|0|0");
    common::click(&mut app, "OK");
    let file = om_hbam::HbamFile::open(folder.file()).unwrap();
    let rows = file.records(TABLE).unwrap();
    let notes = file.records(NOTES).unwrap();
    // The text and each character run's 13-byte style.
    let styled = |row: usize, field| {
        let text = om_layout::StyledText::from_cell(&rows[row].cells[&field]).unwrap();
        let runs: Vec<_> = text
            .character_runs
            .iter()
            .map(|run| (run.range.clone(), run.style.raw.clone()))
            .collect();
        (text.text, runs)
    };
    let size = vec![0, 2, 0, 0, 0, 0, 0, 24, 0, 0, 0, 255, 0];
    // The text added after the red run, an unformatted run.
    let plain = vec![0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 255, 0];
    assert_eq!(
        styled(0, NOTE),
        (
            "Overdue!?".into(),
            vec![(0..7, red.clone()), (7..9, plain.clone())]
        )
    );
    // The commit computed Copy and Auto with Note's styles.
    assert_eq!(styled(0, COPY), styled(0, NOTE));
    assert_eq!(styled(0, AUTO), styled(0, NOTE));
    assert!(!rows[0].cells.contains_key(&TARGET));
    assert_eq!(styled(0, BIG), ("Big".into(), vec![(0..3, size.clone())]));
    assert_eq!(styled(0, NAME), ("Plain".into(), Vec::new()));
    assert_eq!(styled(0, WHO), (fixture::ACCOUNT.into(), Vec::new()));
    let blue = vec![0, 4, 0, 0, 0, 0, 0, 12, 0, 0, 255, 255, 0];
    // Unformatted text in a formatted cell takes its default style.
    assert_eq!(
        styled(0, LINE),
        (
            "Plain blue!".into(),
            vec![(0..6, plain.clone()), (6..10, blue.clone()), (10..11, size)]
        )
    );
    assert_eq!(
        styled(0, MORE),
        ("Redblue".into(), vec![(0..3, red.clone()), (3..7, blue)])
    );
    assert_eq!(styled(0, FAINT), ("Red".into(), vec![(0..3, faint)]));
    assert_eq!(styled(0, ZERO), ("Red".into(), vec![(0..3, zero)]));
    assert_eq!(styled(2, NOTE), ("New".into(), vec![(0..3, red)]));
    assert_eq!(notes[1].text(BODY).unwrap().unwrap(), "w");
    assert!(!rows[0].cells.contains_key(&LOUD));
    assert_eq!(rows[0].text(COUNT).unwrap().unwrap(), "3");
}
