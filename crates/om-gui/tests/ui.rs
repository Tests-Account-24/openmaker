//! Drive the app through its UI with the mock provider, the way a user would.

mod common;

use common::{
    click, connect_to_mock, fill, mock, open_menu, record_number, text_field, wait_for_label,
    wait_for_value, wait_until,
};
use egui_kittest::kittest::{By, NodeT as _, Queryable};
use om_gui::{Mode, ViewMode};

fn is_disabled(app: &common::App, label: &str) -> bool {
    app.get_by_label(label).accesskit_node().is_disabled()
}

#[test]
fn open_a_file_then_browse_records() {
    let mut app = mock();
    connect_to_mock(&mut app);
    assert!(app.state().is_open());
    assert_eq!(app.state().mode(), Mode::Browse);
    assert_eq!(app.state().view(), ViewMode::Form);

    // The Browse chrome: found-set count, layout bar and the first record.
    app.get_by_label("42");
    app.get_by_label("Total (Unsorted)");
    let layout = app.get_by_role_and_label(egui::Role::ComboBox, "Layout");
    assert_eq!(layout.value().as_deref(), Some("Contact Details"));
    assert_eq!(record_number(&app), "1");
    assert!(is_disabled(&app, "Previous"));
    assert!(
        is_disabled(&app, "Show All"),
        "every record is already shown"
    );

    click(&mut app, "Next");
    assert_eq!(record_number(&app), "2");
    // Table view shows record values; the mock's Form view draws only
    // layout geometry.
    click(&mut app, "Table View");
    app.get(By::new().role(egui::Role::TextInput).value("First1"));

    // Records > Go to Record > Last crosses into the next fetch window.
    open_menu(&mut app, "Records");
    click(&mut app, "Go to Record");
    click(&mut app, "Last");
    wait_for_value(&mut app, "First41");
    assert_eq!(record_number(&app), "42");
    assert!(is_disabled(&app, "Next"));

    // List view shows the window of records around the current one.
    click(&mut app, "List View");
    assert_eq!(app.state().view(), ViewMode::List);
    app.get(By::new().role(egui::Role::TextInput).value("First40"));
    app.get(By::new().role(egui::Role::TextInput).value("First26"));
}

#[test]
fn perform_find_shows_the_found_set_and_show_all_restores_it() {
    let mut app = mock();
    connect_to_mock(&mut app);
    // No record's last name has a word starting with "Smith": FileMaker's
    // dialog. Modify Find keeps Find mode and the request; Cancel goes back
    // to Browse with the found set as it was.
    click(&mut app, "Find");
    fill(&mut app, "Last Name", "Smith");
    click(&mut app, "Perform Find");
    wait_for_label(&mut app, "No records match this find criteria.");
    click(&mut app, "Modify Find");
    wait_until(&mut app, "script ended", |app| {
        !app.state().script_running()
    });
    assert_eq!(app.state().mode(), Mode::Find);
    assert_eq!(
        text_field(&app, "Last Name").value().as_deref(),
        Some("Smith")
    );
    click(&mut app, "Perform Find");
    wait_for_label(&mut app, "No records match this find criteria.");
    click(&mut app, "Cancel");
    wait_until(&mut app, "script ended", |app| {
        !app.state().script_running()
    });
    assert_eq!(app.state().mode(), Mode::Browse);
    app.get_by_label("Total (Unsorted)");
    assert!(app.state().error().is_none());

    // "Last1" starts Last1 and Last10-Last19: eleven of the 42 records.
    click(&mut app, "Find");
    fill(&mut app, "Last Name", "Last1");
    click(&mut app, "Perform Find");
    wait_until(&mut app, "found set", |app| {
        !app.state().script_running() && app.query_by_label("11").is_some()
    });
    app.get_by_label("Found (Unsorted)");
    assert_eq!(app.state().mode(), Mode::Browse);
    assert!(!is_disabled(&app, "Show All"));
    // The Find button's menu: Modify Last Find shows the last find's request
    // again, as Records > Modify Last Find does.
    click(&mut app, "Find options");
    click(&mut app, "Modify Last Find");
    wait_until(&mut app, "the last find's request", |app| {
        app.state().mode() == Mode::Find
            && text_field(app, "Last Name").value().as_deref() == Some("Last1")
    });
    click(&mut app, "Perform Find");
    wait_until(&mut app, "the same found set", |app| {
        !app.state().script_running() && app.query_by_label("11").is_some()
    });
    click(&mut app, "Show All");
    wait_until(&mut app, "every record", |app| {
        !app.state().script_running() && app.query_by_label("42").is_some()
    });
    app.get_by_label("Total (Unsorted)");
    assert!(is_disabled(&app, "Show All"));
}

#[test]
fn sort_opens_the_sort_dialog_and_sorts_the_found_set() {
    let mut app = mock();
    connect_to_mock(&mut app);
    // The sample's Contact Card has a design: the fields it shows are the
    // dialog's "Current Layout".
    common::select_layout(&mut app, "Contact Card");
    wait_for_label(&mut app, "First0 Last0");
    let first_name = |app: &common::App| text_field(app, "First Name").value();
    click(&mut app, "Sort");
    wait_for_label(&mut app, "Sort Records");
    // Cancel leaves the records as they were.
    click(&mut app, "Cancel");
    wait_until(&mut app, "sort canceled", |app| {
        !app.state().script_running()
    });
    app.get_by_label("Total (Unsorted)");
    // Descending by first name puts First9 first.
    click(&mut app, "Sort");
    wait_for_label(&mut app, "Sort Records");
    click(&mut app, "Descending order");
    // The dialog's row, drawn over the layout's own "First Name".
    app.query_all_by_label("First Name").last().unwrap().click();
    app.run_steps(2);
    click(&mut app, "Move");
    wait_for_label(&mut app, "Contacts::First Name");
    // The dialog's Sort, drawn after the toolbar's.
    app.query_all_by_label("Sort").last().unwrap().click();
    wait_until(&mut app, "sorted", |app| {
        !app.state().script_running()
            && app.query_by_label("Total (Sorted)").is_some()
            && first_name(app).as_deref() == Some("First9")
    });
    // The dialog shows that order again, and its Unsort restores creation
    // order.
    click(&mut app, "Sort");
    wait_for_label(&mut app, "Contacts::First Name");
    click(&mut app, "Unsort");
    wait_until(&mut app, "unsorted", |app| {
        !app.state().script_running()
            && app.query_by_label("Total (Unsorted)").is_some()
            && first_name(app).as_deref() == Some("First0")
    });
    open_menu(&mut app, "Records");
    assert!(!is_disabled(&app, "Sort Records..."));
}

#[test]
fn file_close_returns_to_open_network_file() {
    let mut app = mock();
    connect_to_mock(&mut app);
    open_menu(&mut app, "File");
    click(&mut app, "Close");
    assert!(!app.state().is_open());
    // The file and account stay; the password is not kept once a file
    // has opened.
    wait_for_label(&mut app, "Open Network File");
    assert_eq!(
        text_field(&app, "Path").value().as_deref(),
        Some("fmnet:/fms.example.com/Contacts.fmp12")
    );
    assert_eq!(
        text_field(&app, "Account Name").value().as_deref(),
        Some("admin")
    );
    let password = app.get_by_role_and_label(egui::Role::PasswordInput, "Password");
    assert_eq!(password.value().as_deref().unwrap_or_default(), "");
}
