//! Drive the app through its UI with the mock provider, the way a user would.

mod common;

use common::{
    click, connect_to_mock, fill, harness, mock, open_menu, record_number, select_layout,
    text_field, wait_for_label, wait_for_value, wait_until,
};
use egui_kittest::kittest::{By, NodeT as _, Queryable};
use om_gui::{Mode, ViewMode};

fn is_disabled(app: &common::App, label: &str) -> bool {
    app.get_by_label(label).accesskit_node().is_disabled()
}

/// Whether the toggle-style control `label` is on.
fn is_on(app: &common::App, label: &str) -> bool {
    app.get_by_label(label).accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)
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
fn find_mode_edits_requests() {
    let mut app = mock();
    connect_to_mock(&mut app);
    click(&mut app, "Find");
    assert_eq!(app.state().mode(), Mode::Find);
    app.get_by_label("Find Requests");
    assert!(
        is_disabled(&app, "Delete Request"),
        "one request always stays"
    );

    // Criteria go into the layout's fields; operators into the last one used.
    fill(&mut app, "Last Name", "Smith");
    click(&mut app, "Operators");
    click(&mut app, "==   match entire field");
    let field = text_field(&app, "Last Name");
    assert_eq!(field.value().as_deref(), Some("Smith=="));

    // Requests > Revert Request... (#871): Pro's alert, then the request's
    // criteria go, and with nothing typed the item is disabled.
    common::open_menu(&mut app, "Requests");
    click(&mut app, "Revert Request...");
    wait_for_label(&mut app, om_data::scripts::revert_record::REQUEST_MESSAGE);
    click(&mut app, "Revert");
    wait_until(&mut app, "the request reverted", |app| {
        !app.state().script_running()
    });
    assert_eq!(
        text_field(&app, "Last Name").value().unwrap_or_default(),
        ""
    );
    common::open_menu(&mut app, "Requests");
    assert!(is_disabled(&app, "Revert Request..."), "nothing typed");
    app.key_press(egui::Key::Escape);
    app.run_steps(2);

    click(&mut app, "New Request");
    app.get_by_label("2");
    assert!(!is_disabled(&app, "Delete Request"));
    click(&mut app, "Omit");
    assert!(is_on(&app, "Omit"));
    click(&mut app, "Delete Request");
    assert!(is_disabled(&app, "Delete Request"));

    click(&mut app, "Cancel Find");
    assert_eq!(app.state().mode(), Mode::Browse);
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

/// Table view: Tab and Shift-Tab move across the current record's cells
/// and wrap within its row, never to another record, as FileMaker Pro
/// 26.0.3 does on the Tasks starter (#848's readings; #858). The keys
/// typed after a Tab reach the cell entered, after its text.
#[test]
fn tab_moves_across_the_row_in_table_view() {
    let mut app = mock();
    connect_to_mock(&mut app);
    click(&mut app, "Table View");
    app.run_steps(4);
    app.query_all(By::new().role(egui::Role::TextInput).label("First Name"))
        .next()
        .unwrap()
        .focus();
    app.run_steps(3);
    let tab = |app: &mut common::App, shift: bool, typed: &str| {
        let modifiers = if shift {
            egui::Modifiers::SHIFT
        } else {
            egui::Modifiers::NONE
        };
        let key = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        app.event_modifiers(key, modifiers);
        if !typed.is_empty() {
            app.event(egui::Event::Text(typed.to_owned()));
        }
        app.run_steps(4);
        app.query_all(By::new().role(egui::Role::TextInput))
            .find(|field| field.is_focused())
            .and_then(|field| Some((field.accesskit_node().label()?, field.value()?)))
    };
    let at = |label: &str, value: &str| Some((label.to_owned(), value.to_owned()));
    assert_eq!(tab(&mut app, false, "x"), at("Last Name", "Last0x"));
    assert_eq!(tab(&mut app, false, ""), at("Email", "user0@example.com"));
    let created = tab(&mut app, false, "").map(|(label, _)| label);
    assert_eq!(created.as_deref(), Some("Created"));
    // From the last cell, back to the first of the same row.
    assert_eq!(tab(&mut app, false, ""), at("First Name", "First0"));
    // Shift-Tab from the first cell wraps to the row's last.
    let back = tab(&mut app, true, "").map(|(label, _)| label);
    assert_eq!(back.as_deref(), Some("Created"));
    assert_eq!(tab(&mut app, true, ""), at("Email", "user0@example.com"));
    assert_eq!(common::record_number(&app), "1");
    // Find mode's criteria in Table view: the same order, wrapping.
    app.query_all(By::new().role(egui::Role::Button).label("Find"))
        .next()
        .unwrap()
        .click();
    wait_for_label(&mut app, "Perform Find");
    app.query_all(By::new().role(egui::Role::TextInput).label("Created"))
        .next()
        .unwrap()
        .focus();
    app.run_steps(3);
    assert_eq!(tab(&mut app, false, "F"), at("First Name", "F"));
    assert_eq!(tab(&mut app, true, ""), at("Created", ""));
}

#[test]
fn open_errors_show_an_alert() {
    let mut app = harness(Box::new(common::FailingProvider));
    fill(&mut app, "Path", "fmnet:/fms.example.com/Contacts.fmp12");
    click(&mut app, "Open");
    let message = "The account name and password you entered could not be authenticated.";
    wait_for_label(&mut app, message);
    assert!(!app.state().is_open());
    assert_eq!(app.state().error(), Some(message));
    // The dialog is usable again once the alert is dismissed.
    click(&mut app, "OK");
    assert!(app.query_by_label(message).is_none());
    assert!(!is_disabled(&app, "Open"));

    // A message taller than the window scrolls, and a click on OK still
    // closes it (#981): it had grown past the window's bottom edge.
    let long = ["A line of a long message, wrapped in the alert."; 60].join("\n");
    let mut app = harness(Box::new(common::FailingWith(long)));
    fill(&mut app, "Path", "fmnet:/fms.example.com/Contacts.fmp12");
    click(&mut app, "Open");
    wait_until(&mut app, "the alert", |app| app.state().error().is_some());
    // The modal takes a few frames to size its scrolled message.
    app.run_steps(6);
    click(&mut app, "OK");
    assert_eq!(app.state().error(), None);
}

#[test]
fn layout_selection_inspects_real_geometry_and_objects_search() {
    let mut app = mock();
    connect_to_mock(&mut app);
    click(&mut app, "Edit Layout");
    // The actual mock layout includes header/footer and 36 pt field spacing;
    // Layout mode must use that geometry, not synthesize a new field list.
    for part in ["Header", "Body", "Footer"] {
        app.get_by_label(part);
    }
    let first = app.get_by_label("Field: First Name (object 5)").rect();
    let second = app.get_by_label("Field: Last Name (object 7)").rect();
    assert!((second.top() - first.top() - 36.0).abs() < 0.01);
    click(&mut app, "Field: First Name (object 5)");
    assert_eq!(
        text_field(&app, "Object Left").value().as_deref(),
        Some("132.00")
    );
    assert_eq!(
        text_field(&app, "Object Top").value().as_deref(),
        Some("92.00")
    );
    assert_eq!(
        text_field(&app, "Object Width").value().as_deref(),
        Some("288.00")
    );
    click(&mut app, "Measurement Units");
    click(&mut app, "in");
    assert_eq!(
        text_field(&app, "Object Width").value().as_deref(),
        Some("4.000")
    );
    click(&mut app, "Data");
    app.get_by_label("First Name");
    app.get_by_label("Type: Text");
    click(&mut app, "Objects");
    app.get_by_label("Layout Objects");
    fill(&mut app, "Search Objects", "email");
    app.get_by_label("1 of 12 objects");
    assert!(app.query_by_label("Field - First Name").is_none());
    click(&mut app, "Field - Email");
    app.get_by_label("Email");
    click(&mut app, "Position");
    assert_eq!(
        text_field(&app, "Object Top").value().as_deref(),
        Some("2.278")
    );
    select_layout(&mut app, "Contacts List");
    wait_for_label(
        &mut app,
        "Object information is unavailable for this layout.",
    );
    app.get_by_label("No object selected");
    assert_eq!(
        text_field(&app, "Object Top")
            .value()
            .as_deref()
            .unwrap_or_default(),
        ""
    );
}

#[test]
fn manage_layouts_search_opens_a_layout_and_blocks_document_shortcuts() {
    let mut app = mock();
    connect_to_mock(&mut app);
    open_menu(&mut app, "File");
    click(&mut app, "Manage");
    click(&mut app, "Layouts...");
    wait_for_label(&mut app, "Manage Layouts");
    app.get_by_label("Associated Table");
    // Delete acts on the selected layout, the window's.
    assert!(!is_disabled(&app, "Delete"));
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::L);
    app.run_steps(2);
    assert_eq!(app.state().mode(), Mode::Browse);
    fill(&mut app, "Search Layouts", "missing");
    app.get_by_label("No layouts match the search.");
    assert!(is_disabled(&app, "Open"));
    app.key_press(egui::Key::Enter);
    app.run_steps(2);
    app.get_by_label("Manage Layouts");
    text_field(&app, "Search Layouts").focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    text_field(&app, "Search Layouts").type_text("LIST");
    app.run_steps(2);
    // The sample has three layouts; one name contains "list".
    app.get_by_label("1 of 3 layouts");
    click(&mut app, "Open");
    wait_for_value(&mut app, "First0");
    assert!(app.query_by_label("Manage Layouts").is_none());
    let layout = app.get_by_role_and_label(egui::Role::ComboBox, "Layout");
    assert_eq!(layout.value().as_deref(), Some("Contacts List"));
    click(&mut app, "Edit Layout");
    open_menu(&mut app, "Layouts");
    click(&mut app, "Manage Layouts...");
    wait_for_label(&mut app, "Manage Layouts");
    app.key_press(egui::Key::Escape);
    app.run_steps(2);
    assert!(app.query_by_label("Manage Layouts").is_none());
    assert_eq!(app.state().mode(), Mode::Layout);
}

/// Records > Omit Multiple asks how many records to omit, from the current
/// one: three of the 42 leave the found set; Cancel omits none.
#[test]
fn omit_multiple_asks_how_many_records_to_omit() {
    let mut app = mock();
    connect_to_mock(&mut app);
    open_menu(&mut app, "Records");
    click(&mut app, "Omit Multiple...");
    wait_for_label(
        &mut app,
        "Omit how many records, starting with the current one?",
    );
    click(&mut app, "Cancel");
    wait_until(&mut app, "the command to end", |app| {
        !app.state().script_running()
    });
    app.get_by_label("Total (Unsorted)");
    open_menu(&mut app, "Records");
    click(&mut app, "Omit Multiple...");
    wait_for_label(
        &mut app,
        "Omit how many records, starting with the current one?",
    );
    let field = text_field(&app, "Records to omit");
    assert_eq!(field.value().as_deref(), Some("1"));
    field.focus();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    app.event(egui::Event::Text("3".into()));
    app.run_steps(2);
    click(&mut app, "Omit");
    wait_until(&mut app, "39 found", |app| {
        !app.state().script_running() && app.query_by_label("39").is_some()
    });
    app.get_by_label("Found (Unsorted)");
    assert!(app.state().error().is_none(), "{:?}", app.state().error());
}

/// A focused chrome control's ring paints only its bar's own surface: not
/// a caption or glyph, not the layout bar's rules. Layout mode's
/// tool palette runs into Manage's column at 946 pt; the layout bar leaves
/// 4.5 pt above and below its 16 pt controls.
#[test]
fn focus_rings_paint_only_their_bars_surface() {
    // `theme::TOOLBAR_BG` and `theme::LAYOUT_BAR_BG`.
    const TOOLBAR: [u8; 3] = [0xF4, 0xF4, 0xF4];
    const LAYOUT_BAR: [u8; 3] = [0xDE, 0xDE, 0xDF];
    let mut faults = Vec::new();
    // The layout tool active in Layout mode. At 944 pt Manage's ring has to
    // stay clear of Part Tool's highlight, and at 928 pt of its glyph.
    for (width, pixels_per_point, tool) in [
        (946.0, 1.0, "Selection"),
        (946.0, 2.0, "Selection"),
        (1060.0, 1.0, "Selection"),
        (1060.0, 2.0, "Selection"),
        (944.0, 1.0, "Part Tool"),
        (944.0, 2.0, "Part Tool"),
        (928.0, 1.0, "Selection"),
        (928.0, 2.0, "Selection"),
    ] {
        common::use_svg_worker();
        let mut app = egui_kittest::Harness::builder()
            .with_size(egui::vec2(width, 600.0))
            .with_pixels_per_point(pixels_per_point)
            .renderer(common::renderer())
            .build_eframe(|_| {
                om_gui::OpenMakerApp::new(Box::new(om_data::mock::MockProvider::new()))
            });
        connect_to_mock(&mut app);
        assert_eq!(app.ctx.content_rect().width(), width);
        let mut check = |app: &mut common::App, label, surface, inside| {
            if let Err(fault) = ring_on_surface(app, label, surface, inside) {
                faults.push(format!(
                    "{width} pt at {pixels_per_point}x, {tool}: {fault}"
                ));
            }
        };
        // A layout bar control's ring may cover the control's own edge.
        for label in ["Layout", "Preview", "Edit Layout", "List View"] {
            let control = app.get_by_label(label).rect();
            check(&mut app, label, LAYOUT_BAR, control);
        }
        click(&mut app, "Find");
        // A segment's, its neighbour's edge too.
        let control = app.get_by_label("Include").rect();
        let control = control.union(app.get_by_label("Omit").rect());
        check(&mut app, "Omit", LAYOUT_BAR, control);
        click(&mut app, "Cancel Find");
        click(&mut app, "Edit Layout");
        click(&mut app, tool);
        for label in ["New Layout / Report", "Manage", "Inspector"] {
            check(&mut app, label, TOOLBAR, egui::Rect::NOTHING);
        }
        // At 906 pt Manage's chevron ring lies inside Part Tool's highlight,
        // the ring's own color, so no ring can keep to the toolbar's surface
        // there: it only has to show.
        if tool == "Part Tool" {
            app.set_size(egui::vec2(906.0, 600.0));
            app.run_steps(2);
            let part_tool = app.get_by_label("Part Tool").accesskit_node().toggled();
            assert_eq!(part_tool, Some(egui::accesskit::Toggled::True));
            if let Err(fault) = ring_visible(&mut app, "Manage") {
                faults.push(format!("906 pt at {pixels_per_point}x, {tool}: {fault}"));
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// The window rendered before and after focusing `label`, which then gives
/// the focus up again.
fn focus_renders(app: &mut common::App, label: &str) -> (image::RgbaImage, image::RgbaImage) {
    let before = common::rendered(app);
    app.get_by_label(label).focus();
    let after = common::rendered(app);
    if let Some(id) = app.ctx.memory(|memory| memory.focused()) {
        app.ctx.memory_mut(|memory| memory.surrender_focus(id));
    }
    app.run_steps(2);
    (before, after)
}

/// A tint of 16 or less in each channel (a ring's faintest antialiased
/// edge) is not paint.
fn painted(before: [u8; 4], after: [u8; 4]) -> bool {
    (0..3).any(|i| after[i].abs_diff(before[i]) > 16)
}

/// Focusing `label` paints at least half the 96 pt² of a ring around
/// Manage's chevron, the smallest toolbar ring.
fn ring_visible(app: &mut common::App, label: &str) -> Result<(), String> {
    let (before, after) = focus_renders(app, label);
    let ppp = app.ctx.pixels_per_point();
    let painted = after
        .enumerate_pixels()
        .filter(|&(x, y, pixel)| painted(before.get_pixel(x, y).0, pixel.0))
        .count();
    let wanted = (48.0 * ppp * ppp) as usize;
    if painted < wanted {
        return Err(format!(
            "focusing {label:?} paints {painted} pixels, not the {wanted} of a visible ring"
        ));
    }
    Ok(())
}

/// Focus `label` and compare the window with the one rendered before:
/// every pixel the ring paints outside `inside` (the part of the control
/// it may cover) was `surface`, and so were its neighbours outside
/// `inside`, so the ring keeps a pixel of the surface between itself and
/// anything else.
fn ring_on_surface(
    app: &mut common::App,
    label: &str,
    surface: [u8; 3],
    inside: egui::Rect,
) -> Result<(), String> {
    let (before, after) = focus_renders(app, label);
    let ppp = app.ctx.pixels_per_point();
    let inside = |x: u32, y: u32| {
        let center = egui::pos2(x as f32 + 0.5, y as f32 + 0.5);
        inside.contains(center / ppp)
    };
    let on_surface = |x: u32, y: u32| {
        let pixel = before.get_pixel(x, y).0;
        (0..3).all(|i| pixel[i].abs_diff(surface[i]) <= 8)
    };
    let (mut changed, mut covered) = (0, Vec::new());
    for (x, y, pixel) in after.enumerate_pixels() {
        if !painted(before.get_pixel(x, y).0, pixel.0) || inside(x, y) {
            continue;
        }
        changed += 1;
        let near = (x.saturating_sub(1)..=x + 1)
            .flat_map(|nx| (y.saturating_sub(1)..=y + 1).map(move |ny| (nx, ny)))
            .filter(|&(nx, ny)| nx < before.width() && ny < before.height() && !inside(nx, ny));
        if let Some((nx, ny)) = near.into_iter().find(|&(nx, ny)| !on_surface(nx, ny)) {
            covered.push((nx, ny));
        }
    }
    if changed == 0 {
        return Err(format!("{label:?} draws no focus ring"));
    }
    match covered.first() {
        None => Ok(()),
        Some((x, y)) => Err(format!(
            "{label:?}'s ring touches {} pixels besides its bar's surface, first at ({x}, {y}) px",
            covered.len()
        )),
    }
}
