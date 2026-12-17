//! A few desktop integration checks over the existing synthetic report provider.
use super::*;
use crate::page_setup::{
    tests::{landscape, scaled, A4, STORED_LETTER},
    Settings,
};
use crate::scripting::Prompt;

fn setup(dialog: bool, turned: bool) -> ScriptStep {
    restore(dialog, &if turned { landscape(A4) } else { A4.to_vec() })
}
/// Print Setup [Restore] of the page format `bytes`.
fn restore(dialog: bool, bytes: &[u8]) -> ScriptStep {
    let mut step = ScriptStep::new(42);
    step.flags = flag::RESTORE | if dialog { 0 } else { flag::NO_INTERACT };
    step.set_data_leaf(0x87, Some(om_data::scripts::bytes_node(&[0x87], bytes)));
    step
}
fn pdf(path: &std::path::Path) -> ScriptStep {
    let mut step = ScriptStep::new(144);
    step.value = 1;
    step.flags = flag::NO_INTERACT | flag::FILE_PATH;
    step.set_slot_child(
        0,
        0x82,
        Some(om_data::text_node(
            &[0x82],
            &crate::scripting::files::file_line(path),
        )),
    );
    step
}
#[test]
fn page_setup_script_restore_drives_pdf_and_external_file_ownership() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join("page-setup-a4-landscape.pdf");
    let mut last = ScriptStep::new(16);
    last.value = 2;
    let mut c = Client::new(
        vec![
            setup(false, true),
            ScriptStep::new(122),
            open("Peer", false),
            call("Peer source::Run"),
            pdf(&path),
            ScriptStep::new(41),
            last,
            exit("Get ( LastError ) & \"|\" & Get ( PageNumber )"),
        ],
        vec![setup(false, false), exit("Get ( LastError )")],
    );
    c.server.lock().unwrap().pdf_rows = vec![7, 2, 9, 4, 8, 1, 6, 3, 5];
    c.run();
    assert_eq!(c.result(), "0|5");
    assert_eq!(c.session.s.file.window.state.preview_page, 4);
    let root = c.session.s.file.page_setup.as_ref().unwrap();
    assert_eq!(
        root.paper.orientation,
        om_layout::paper::Orientation::Landscape
    );
    assert_eq!(
        c.files
            .peers
            .values()
            .next()
            .unwrap()
            .state
            .page_setup
            .as_ref()
            .unwrap()
            .paper
            .orientation,
        om_layout::paper::Orientation::Portrait
    );
    assert_eq!(c.session.s.file.others.len(), 1);
    let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    assert!(
        text.contains("/Count 5"),
        "A4 landscape fits two complete bodies per page"
    );
    assert!(
        text.contains("/MediaBox [0 0 841.86 595.27]"),
        "{text:.400}"
    );
    assert_eq!(
        c.events()
            .iter()
            .filter(|e| matches!(e, ScriptEvent::PaperSettings { .. }))
            .count(),
        2
    );
}

#[test]
fn page_setup_dialog_cancel_invalid_restore_and_current_noop_preserve_dirty_record() {
    let mut invalid = setup(false, true);
    let bad = scaled(A4, 0.0);
    invalid.set_data_leaf(0x87, Some(om_data::scripts::bytes_node(&[0x87], &bad)));
    let mut noop = invalid.clone();
    noop.flags &= !flag::RESTORE;
    let mut c = Client::new(
        vec![
            setup(true, true),
            var("$cancel", "Get ( LastError )"),
            invalid,
            var("$invalid", "Get ( LastError )"),
            noop,
            exit("$cancel & \"|\" & $invalid & \"|\" & Get ( LastError )"),
        ],
        vec![],
    );
    let previous = Settings::restored(A4).unwrap();
    c.session.s.file.page_setup = Some(previous.clone());
    let events = std::mem::replace(&mut c.events, mpsc::channel().1);
    let jobs = c._keep_jobs.clone();
    let cancel = std::thread::spawn(move || {
        while let Ok(response) = events.recv_timeout(std::time::Duration::from_secs(30)) {
            if let worker::Reply::Script(ScriptEvent::Prompt {
                id,
                prompt: Prompt::PageSetup(settings),
            }) = response.reply
            {
                assert_eq!(
                    settings.paper.orientation,
                    om_layout::paper::Orientation::Landscape
                );
                jobs.send(Job {
                    epoch: 1,
                    window: 1,
                    ctx: Default::default(),
                    request: Request::Answer {
                        prompt: id,
                        answer: Answer::PageSetup(None),
                    },
                })
                .unwrap();
                return;
            }
        }
        panic!("Page Setup did not show a dialog");
    });
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(1),
        index: 0,
        drafts: [("Text".into(), Some("unsaved".into()))].into(),
        focus: Some("Text".into()),
        ..Default::default()
    });
    cancel.join().unwrap();
    assert_eq!(c.result(), "1|3|0");
    assert_eq!(c.session.s.file.page_setup, Some(previous));
    assert_eq!(
        c.session.s.file.window.state.drafts["Text"].as_deref(),
        Some("unsaved")
    );
    assert_eq!(c.session.s.file.window.state.focus.as_deref(), Some("Text"));
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|e| e.ends_with(":write")));
}

/// A file that stores a page setup (`[2, 87]`) prints on its paper before
/// any Page Setup in the session (A4 landscape here: its PDF's pages), and
/// one accepted in the session takes its place. Print Setup without
/// Restore or dialog leaves both as they are.
#[test]
fn a_files_stored_page_setup_is_its_paper_until_another_is_accepted() {
    let temporary = tempfile::tempdir().unwrap();
    let (stored, accepted) = (
        temporary.path().join("stored.pdf"),
        temporary.path().join("accepted.pdf"),
    );
    let mut noop = ScriptStep::new(42);
    noop.flags = flag::NO_INTERACT;
    let mut c = Client::new(
        vec![
            noop,
            pdf(&stored),
            setup(false, false),
            pdf(&accepted),
            exit("Get ( LastError )"),
        ],
        Vec::new(),
    );
    c.server.lock().unwrap().page_format = Some(landscape(A4));
    c.server.lock().unwrap().pdf_rows = vec![1, 2, 3];
    c.run();
    assert_eq!(c.result(), "0");
    let text = |path: &std::path::Path| {
        String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
    };
    assert!(text(&stored).contains("/MediaBox [0 0 841.86 595.27]"));
    assert!(text(&accepted).contains("/MediaBox [0 0 595.27 841.86]"));
    let accepted = c.session.s.file.page_setup.as_ref().unwrap();
    assert_eq!(
        accepted.paper.orientation,
        om_layout::paper::Orientation::Portrait
    );
}

/// Page Setup's scale draws the layout smaller on the same sheet (#112). At
/// 50% a page holds twice as much of it each way, so the nine records take
/// fewer pages. Save Records as PDF writes each page in layout points, the
/// sheet divided by the scale, and draws the layout at its own size: what
/// FileMaker Pro 26 wrote for US Letter landscape at 50%, a 1584 x 1224
/// page whose printable area starts 36 points from its left and top
/// (file-format.md 3.8, #954).
#[test]
fn a_scaled_page_setup_draws_more_of_the_layout_on_each_sheet() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let (full, half, letter) = (
        output.join("page-setup-a4-100.pdf"),
        output.join("page-setup-a4-50.pdf"),
        output.join("page-setup-letter-landscape-50.pdf"),
    );
    let mut c = Client::new(
        vec![
            setup(false, false),
            pdf(&full),
            restore(false, &scaled(A4, 0.5)),
            pdf(&half),
            restore(false, &scaled(&landscape(STORED_LETTER), 0.5)),
            pdf(&letter),
            exit("Get ( LastError )"),
        ],
        Vec::new(),
    );
    c.server.lock().unwrap().pdf_rows = vec![7, 2, 9, 4, 8, 1, 6, 3, 5];
    c.run();
    assert_eq!(c.result(), "0");
    assert_eq!(
        c.session.s.file.page_setup.as_ref().unwrap().paper.scale,
        0.5
    );
    let text = |path: &std::path::Path| {
        String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
    };
    let (full, half, letter) = (text(&full), text(&half), text(&letter));
    assert!(full.contains("/Count 3"), "{full:.400}");
    assert!(full.contains("/MediaBox [0 0 595.27 841.86]"));
    assert!(half.contains("/Count 1"), "{half:.400}");
    assert!(
        half.contains("/MediaBox [0 0 1190.54 1683.72]"),
        "{half:.400}"
    );
    assert!(
        letter.contains("/MediaBox [0 0 1584 1224]"),
        "{letter:.400}"
    );
    for pdf in [&full, &half, &letter] {
        assert!(!pdf.contains("0.5 0 0 0.5 0 0 cm"), "{pdf:.400}");
    }
    // The first part's clip, as wide as the printable area, starts where
    // Pro's page clip does: 36 from the left and the top. Pro's ends at
    // 1504 across and 1188 down, where OpenMaker's landscape margins do
    // not turn (#2226).
    let stream = &letter[letter.find("stream\n").unwrap()..];
    let clip = stream.lines().find(|line| line.ends_with(" re")).unwrap();
    let [x, y, _, height] = clip
        .split_whitespace()
        .take(4)
        .map(|n| n.parse::<f64>().unwrap())
        .collect::<Vec<_>>()[..]
    else {
        panic!("{clip}")
    };
    assert_eq!((x, 1224.0 - (y + height)), (36.0, 36.0), "{clip}");
}
