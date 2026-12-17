//! Web viewers in a second window and in List rows (the `web-viewer`
//! feature): eframe's own event loop and windows, the browser's own
//! processes, WebKitGTK under X11, WKWebView on macOS or WebView2 on Windows.
//!
//! - Two records' web viewer pages are solid red and solid blue (`data:`
//!   pages calculated from each record's Color field). The app's window
//!   shows the layout in Form view: one page, the current record's, red, a
//!   child window the object's size.
//! - OnLayoutEnter opens one New Window beside it and shows it as a List.
//!   That window is another egui viewport, whose native window eframe does
//!   not give out (`web_viewer/viewports.rs` finds it): it gets one page per
//!   row, each its own record's color.
//! - First, in a process of its own (`OM_WEB_VIEWER_WINDOWS_PASS=embedded`),
//!   the same with egui's embedded viewports, as on a backend without native
//!   windows: the New Window is an egui window inside the app's window, and
//!   its rows' pages are views of the app's window where that egui window
//!   shows them. It lies over the app's own page, which hides.
//! - Then, in another (`card`), the New Window is a card (Dim parent window,
//!   a close box) over the app's window: its rows' pages are views of the
//!   app's window where the card shows them, and the app's own page, under
//!   the card, hides. The card is narrow enough for the close box to lie
//!   over the first row's viewer, whose page starts below the button: on
//!   Linux a real click (XTest) on the button closes the card, and the
//!   app's own page shows, red. An egui area of the test's own then covers
//!   it, it hides, and once the area goes the same page shows again, red.
//! - On X11, in a third (`zoom`), the app's window goes to 200% before the
//!   New Window opens beside it, at that zoom. The script then sets the New
//!   Window to 100% and back to 200%. It pauses at each zoom level, and
//!   the test clicks Continue (XTest) once it has seen the level. Its pages
//!   are edged in lime, and at each level each has the viewer's size and
//!   left edge at that zoom, lies a row's height below the one before, and
//!   fills its frame edge to edge, with none of it outside.
//!
//! `tools/xvfb-run.sh -s "-screen 0 1920x1200x24" cargo test -p om-gui --features
//! web-viewer --test web_viewer_windows_native` on Linux (the windows lie
//! side by side), skipped without a display; the same without the script on
//! macOS, which opens two windows and reads the pages' colors from the
//! system's `screencapture` of each. With `OM_WEB_VIEWER_SHOTS` set to a
//! directory, each window is saved there as PNG. Windows reads pixels
//! from the visible desktop, so leave both windows uncovered.
#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code, unused_imports, reason = "no web viewer backend to test")
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use om_data::{
    Calculation, Connection, DataError, DataProvider, Field, FieldChanges, FieldKind, HostedFile,
    LayoutInfo, Record, RecordPage, RenderLayout, Script, ScriptCatalog, ScriptStep,
};
use om_gui::OpenMakerApp;
use om_layout::{Layout, LayoutDef, LayoutObject, ObjectStore, Part, Rect};

const OCCURRENCE: u64 = 0xd0_0002;
const TABLE: u64 = 0x8002;
/// `LayoutDef.tableAliasKey` of the Rows occurrence.
const ALIAS: u64 = 0x10_4082;
const LAYOUT: u32 = 7;
/// The records' ids and their pages' colors.
const ROWS: [(i64, &str, [u8; 3]); 2] = [(1, "red", [255, 0, 0]), (2, "blue", [0, 0, 255])];
/// The web viewer's size in points (on X11 the display's scale is 1).
const SIZE: (u16, u16) = (200, 60);
/// The web viewer's left and top in points, in its row.
const VIEWER_AT: (u16, u16) = (20, 10);
/// The body part's height in points: a List row's.
const ROW_HEIGHT: u16 = 80;
/// Set to a [`Pass`]'s name in the processes that run the other passes.
const PASS: &str = "OM_WEB_VIEWER_WINDOWS_PASS";
/// The Tasks starter solution's card word (Dim parent window), with a
/// close box.
const CARD: u32 = 0xC010_0010 | 0x0200;
/// The card's width in points: its close box, at its top right corner,
/// lies over the first row's viewer (at `VIEWER_AT`, `SIZE` wide).
const CARD_WIDTH: u16 = 220;
/// The zoom pass's New Window's zoom levels in percent, in turn: it opens
/// at the first, the app's window's, and the script pauses at each until
/// the test continues it. Each differs from the one before, so that pages
/// seen at one cannot pass for the next.
const ZOOMS: [u16; 3] = [200, 100, 200];

/// How the New Window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// A window of its own beside the app's.
    Windows,
    /// An egui window inside the app's (egui's embedded viewports).
    Embedded,
    /// A card over the app's window.
    Card,
    /// A window of its own whose zoom changes (X11 only).
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "the zoom pass runs on X11 only")
    )]
    Zoom,
}

impl Pass {
    #[cfg(target_os = "linux")]
    const OTHERS: &[Pass] = &[Pass::Embedded, Pass::Card, Pass::Zoom];
    #[cfg(not(target_os = "linux"))]
    const OTHERS: &[Pass] = &[Pass::Embedded, Pass::Card];

    fn name(self) -> &'static str {
        match self {
            Pass::Windows => "windows",
            Pass::Embedded => "embedded",
            Pass::Card => "card",
            Pass::Zoom => "zoom",
        }
    }

    fn current() -> Pass {
        let pass = std::env::var(PASS).unwrap_or_default();
        Pass::OTHERS
            .iter()
            .copied()
            .find(|p| p.name() == pass)
            .unwrap_or(Pass::Windows)
    }
}

struct Provider(Pass);

fn names() -> om_formula::NameTable {
    let mut names = om_formula::NameTable::default();
    names.add_occurrence(OCCURRENCE, "Rows", TABLE);
    names.add_field(TABLE, 1, "Color");
    names
}

fn compiled(text: &str) -> om_formula::Compiled {
    let names = names();
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(OCCURRENCE);
    om_formula::compile(text, &ctx).unwrap_or_else(|e| panic!("{text}: {e:?}"))
}

fn calc(text: &str) -> Calculation {
    let compiled = compiled(text);
    Calculation::new(
        Some(om_formula::formatted::encode(&compiled.tokens)),
        om_formula::polish::encode(&compiled.expr),
    )
}

fn step(id: u16, calcs: &[(u16, &str)]) -> ScriptStep {
    let mut step = ScriptStep::new(id);
    for (index, text) in calcs {
        step.set_calculation(*index, Some(&calc(text)));
    }
    step
}

/// Set Zoom Level to `percent`.
fn zoom(percent: u16) -> ScriptStep {
    const CHOICES: [u16; 8] = [25, 50, 75, 100, 150, 200, 300, 400];
    let mut step = ScriptStep::new(97);
    step.value = CHOICES.iter().position(|p| *p == percent).map_or_else(
        || fail(format!("no zoom level {percent}%")),
        |i| i as u16 + 1,
    );
    step
}

/// OnLayoutEnter: the first window to enter the layout opens one more
/// beside itself, or as a card over itself, as a List.
fn scripts(pass: Pass) -> ScriptCatalog {
    let mut mark = step(141, &[(1, "1")]);
    mark.set_text(0, Some("$$second"));
    // Height, width, top and left.
    let new_window = if pass == Pass::Card {
        let width = CARD_WIDTH.to_string();
        let mut card = step(122, &[(1, "400"), (2, &width), (3, "100"), (4, "100")]);
        card.set_number(0, Some(CARD as i32));
        card
    } else {
        step(122, &[(1, "600"), (2, "900"), (3, "0"), (4, "920")])
    };
    let mut list = ScriptStep::new(30);
    list.value = 2;
    let mut steps = vec![step(68, &[(0, "IsEmpty ( $$second )")]), mark];
    if pass == Pass::Zoom {
        // The app's window's zoom, which the New Window opens at.
        steps.push(zoom(ZOOMS[0]));
    }
    steps.extend([new_window, list]);
    if pass == Pass::Zoom {
        // Paused indefinitely at each zoom level, the same window shown at
        // each: the test clicks Continue once it has seen the level, and
        // the script sets the next.
        steps.push(ScriptStep::new(62));
        for percent in &ZOOMS[1..] {
            steps.extend([zoom(*percent), ScriptStep::new(62)]);
        }
    }
    steps.push(ScriptStep::new(70));
    let mut script = Script {
        id: 1,
        name: "Open second window".into(),
        ..Default::default()
    };
    script.insert_steps(0, steps).expect("nests");
    ScriptCatalog {
        scripts: vec![script],
        writable: true,
        unavailable_reason: None,
    }
}

fn layout(pass: Pass) -> Layout {
    let page = if pass == Pass::Zoom {
        // Edged in lime, so that a page that is not its frame's size or
        // not in its place shows (`Native::fills`).
        "\"data:text/html,<!doctype html><body style='margin:0;height:100vh;box-sizing:border-box;\
         border:4px solid lime;background:\" & Rows::Color & \"'></body>\""
    } else {
        "\"data:text/html,<!doctype html><style>body{color:#123}</style><body style='margin:0;background:\" & Rows::Color \
         & \"'></body>\""
    };
    let compiled = compiled(page);
    let viewer = LayoutObject {
        id: 2,
        object_type: 13,
        name: Some("wv".into()),
        bounds: Some(Rect {
            top: f64::from(VIEWER_AT.1),
            left: f64::from(VIEWER_AT.0),
            bottom: f64::from(VIEWER_AT.1 + SIZE.1),
            right: f64::from(VIEWER_AT.0 + SIZE.0),
            ..Default::default()
        }),
        external: Some(om_layout::ExternalObject {
            type_code: om_layout::ExternalObject::WEB_VIEWER,
            // On Windows exercise literal HTML with a CSS hash before
            // the body. A URL fragment would cut off the row's color.
            flags: if cfg!(windows) { 0x8021 } else { 0x8001 },
            ..Default::default()
        }),
        calcs: om_layout::calcs::ObjectCalcs {
            web_address: Some(om_formula::Formula {
                context: None,
                formatted: Some(compiled.tokens),
                polish: compiled.expr,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut layout = Layout {
        id: u64::from(LAYOUT),
        name: "Web".into(),
        def: Some(LayoutDef {
            base_width: 400.0,
            table_alias_key: ALIAS,
            ..Default::default()
        }),
        parts: vec![Part {
            id: 1,
            part_type: 4,
            top: 0.0,
            height: f64::from(ROW_HEIGHT),
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![2],
            objects: vec![viewer],
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(layout.objects.get(2).and_then(|o| o.web_viewer()).is_some());
    layout.triggers.push(om_layout::ScriptTrigger {
        event: 101,
        script: Some(1),
        modes: 1,
        file_reference: None,
        external: false,
        option: 0,
        extra: vec![],
        parameter: None,
    });
    layout
}

fn schema() -> om_data::host::CalcSchema {
    use om_data::host::{CalcSchema, FieldDef};
    let mut schema = CalcSchema::new("Web", om_data::calc::Locale::en_us());
    schema.add_table(TABLE, "Rows");
    schema.add_occurrence(OCCURRENCE, "Rows", TABLE);
    schema.add_field(
        TABLE,
        FieldDef::data(1, "Color", om_data::calc::ValueType::Text),
    );
    schema
}

impl DataProvider for Provider {
    fn list_files(&mut self, _: &str, _: u16) -> Result<Vec<HostedFile>, DataError> {
        Ok(vec![])
    }
    fn open(&mut self, _: &Connection) -> Result<(), DataError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn layouts(&mut self) -> Result<Vec<LayoutInfo>, DataError> {
        Ok(vec![LayoutInfo {
            id: LAYOUT,
            name: "Web".into(),
        }])
    }
    fn scripts(&mut self) -> Result<ScriptCatalog, DataError> {
        Ok(scripts(self.0))
    }
    fn calc_schema(&mut self) -> Result<Option<Arc<om_data::host::CalcSchema>>, DataError> {
        Ok(Some(Arc::new(schema())))
    }
    fn calc_data(
        &mut self,
        needs: &[om_data::host::CalcNeed],
    ) -> Result<om_data::host::CalcData, DataError> {
        use om_data::host::{MemorySource, RecordValues, Recorder};
        let schema = schema();
        let cx = om_data::calc::Ctx::new(
            &schema.locale,
            om_data::calc::Date::from_ymd(2026, 11, 19).unwrap(),
        );
        let mut source = MemorySource::new();
        for (id, color, _) in ROWS {
            let mut values = RecordValues::default();
            values.set(1, 1, om_data::calc::Value::text(color));
            source.put_record(TABLE, id as u64, values);
        }
        let recorder = Recorder::new(&source);
        for need in needs {
            recorder
                .fetch(&schema, need, &cx)
                .map_err(|e| DataError::new(e.to_string()))?;
        }
        Ok(recorder.take())
    }
    fn records(&mut self, _: u32, offset: u64, limit: u32) -> Result<RecordPage, DataError> {
        Ok(RecordPage {
            versions: Default::default(),
            fields: vec![Field {
                name: "Color".into(),
                kind: FieldKind::Text,
            }],
            records: ROWS
                .iter()
                .map(|(id, color, _)| Record {
                    id: *id,
                    values: vec![Some((*color).into())],
                })
                .skip(offset as usize)
                .take(limit as usize)
                .collect(),
            total: ROWS.len() as u64,
        })
    }
    fn update_record(&mut self, _: u32, _: i64, _: FieldChanges) -> Result<Record, DataError> {
        Err(DataError::new("read-only test file"))
    }
    fn render_layout(&mut self, _: u32) -> Result<Option<RenderLayout>, DataError> {
        Ok(Some(RenderLayout {
            layout: layout(self.0),
            field_bindings: BTreeMap::new(),
        }))
    }
}

fn fail(message: String) -> ! {
    eprintln!("FAIL: {message}");
    std::process::exit(1);
}

/// What the test asks of the window system: a window and a page are ids.
#[cfg(target_os = "linux")]
mod native {
    use std::time::Duration;

    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{self, ConnectionExt as _};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    use super::{fail, SIZE};

    pub struct Native {
        x11: RustConnection,
        root: u32,
    }

    impl Native {
        /// Connect to the X server; `None` without a display.
        pub fn start() -> Option<Self> {
            if std::env::var_os("DISPLAY").is_none() {
                println!("skipped: no X display (run under tools/xvfb-run.sh)");
                return None;
            }
            // This test is the X11 backend's, which a Wayland session
            // would not choose by default.
            std::env::set_var("OPENMAKER_WEB_VIEWER_BACKEND", "x11");
            let (x11, screen) = x11rb::connect(None).expect("X display");
            let root = x11.setup().roots[screen].root;
            Some(Native { x11, root })
        }

        pub fn first(frame: &eframe::Frame) -> u64 {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match frame.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Xlib(h)) => h.window,
                Ok(RawWindowHandle::Xcb(h)) => u64::from(h.window.get()),
                other => fail(format!("not an X11 window: {other:?}")),
            }
        }

        /// The mapped child windows of `parent` the web viewer's size, top
        /// to bottom: one per List row. `None` when they do not share one
        /// column. A page under a card's close box starts below it, shorter.
        pub fn pages(&self, parent: u64) -> Option<Vec<u64>> {
            let mut pages: Vec<(i32, i32, u32)> = self
                .mapped(parent)
                .into_iter()
                .filter(|&(_, [_, _, width, height])| {
                    width == i32::from(SIZE.0) && (1..=i32::from(SIZE.1)).contains(&height)
                })
                .map(|(child, [x, y, _, _])| (y, x, child))
                .collect();
            pages.sort_unstable();
            pages
                .windows(2)
                .all(|pair| pair[0].1 == pair[1].1 && pair[0].0 < pair[1].0)
                .then(|| pages.into_iter().map(|(_, _, w)| u64::from(w)).collect())
        }

        /// The color at the middle of each of `parent`'s `pages`.
        pub fn colors(&mut self, _parent: u64, pages: &[u64]) -> Vec<Option<[u8; 3]>> {
            pages.iter().map(|&page| self.color(page as u32)).collect()
        }

        fn color(&self, window: u32) -> Option<[u8; 3]> {
            let geometry = self.x11.get_geometry(window).ok()?.reply().ok()?;
            self.pixel(
                window,
                (geometry.width / 2) as i16,
                (geometry.height / 2) as i16,
            )
        }

        /// The color at `x`, `y` pixels in `window`.
        fn pixel(&self, window: u32, x: i16, y: i16) -> Option<[u8; 3]> {
            let image = self
                .x11
                .get_image(xproto::ImageFormat::Z_PIXMAP, window, x, y, 1, 1, !0)
                .ok()?
                .reply()
                .ok()?;
            // 32 bits per pixel: blue, green, red, unused.
            let [blue, green, red, _] = image.data.get(..4)?.try_into().ok()?;
            Some([red, green, blue])
        }

        /// `parent`'s mapped child windows with their geometry (left, top,
        /// width, height).
        pub fn mapped(&self, parent: u64) -> Vec<(u32, [i32; 4])> {
            let Ok(Ok(tree)) = self.x11.query_tree(parent as u32).map(|c| c.reply()) else {
                return Vec::new();
            };
            tree.children
                .into_iter()
                .filter_map(|child| {
                    let g = self.x11.get_geometry(child).ok()?.reply().ok()?;
                    let attributes = self.x11.get_window_attributes(child).ok()?.reply().ok()?;
                    let place = [g.x.into(), g.y.into(), g.width.into(), g.height.into()];
                    (attributes.map_state == xproto::MapState::VIEWABLE).then_some((child, place))
                })
                .collect()
        }

        /// Whether `page` shows its zoom pass page whole: `color` in the
        /// middle and the page's lime edge a pixel in from each corner and
        /// from the middle of each side, so the page is its frame's size
        /// along both axes and lies in it.
        pub fn fills(&self, page: u64, color: [u8; 3]) -> bool {
            const LIME: [u8; 3] = [0, 255, 0];
            let mut whole = vec![Some(color)];
            whole.resize(9, Some(LIME));
            self.fill(page) == whole
        }

        /// The colors in `page` at its middle, then a pixel in from each
        /// corner, then a pixel in from the middle of each side.
        pub fn fill(&self, page: u64) -> Vec<Option<[u8; 3]>> {
            let page = page as u32;
            let Ok(Ok(g)) = self.x11.get_geometry(page).map(|c| c.reply()) else {
                return vec![None];
            };
            let (right, bottom) = (g.width as i16 - 2, g.height as i16 - 2);
            let (x, y) = ((g.width / 2) as i16, (g.height / 2) as i16);
            [
                (x, y),
                (1, 1),
                (right, 1),
                (1, bottom),
                (right, bottom),
                (x, 1),
                (x, bottom),
                (1, y),
                (right, y),
            ]
            .into_iter()
            .map(|(x, y)| self.pixel(page, x, y))
            .collect()
        }

        /// The colors in `parent` two pixels outside each corner of its
        /// child `page`.
        pub fn around(&self, parent: u64, page: u64) -> Vec<Option<[u8; 3]>> {
            let Ok(Ok(g)) = self.x11.get_geometry(page as u32).map(|c| c.reply()) else {
                return vec![None];
            };
            let (left, top) = (g.x - 3, g.y - 3);
            let (right, bottom) = (g.x + g.width as i16 + 2, g.y + g.height as i16 + 2);
            [(left, top), (right, top), (left, bottom), (right, bottom)]
                .into_iter()
                .map(|(x, y)| self.pixel(parent as u32, x, y))
                .collect()
        }

        /// The New Window's X11 window: the other top-level window eframe's
        /// own connection made (its id carries that connection's resource-id
        /// base, which the first window's shows), wherever a window manager
        /// put it.
        pub fn second_window(&self, first: u64) -> Option<u64> {
            let first = first as u32;
            let mask = self.x11.setup().resource_id_mask;
            let ours = |window: u32| window & !mask == first & !mask;
            let mut pending = vec![(self.root, 0)];
            let mut found = Vec::new();
            while let Some((window, depth)) = pending.pop() {
                let Ok(Ok(tree)) = self.x11.query_tree(window).map(|c| c.reply()) else {
                    continue;
                };
                for child in tree.children {
                    if ours(child) {
                        if child != first {
                            found.push(child);
                        }
                    } else if depth < 2 {
                        pending.push((child, depth + 1));
                    }
                }
            }
            // eframe makes no other top-level window here.
            match found[..] {
                [window] => Some(u64::from(window)),
                [] => None,
                _ => fail(format!("more than one other eframe window: {found:x?}")),
            }
        }

        /// A real click (XTest) at `x`, `y` pixels in `window`. The pointer
        /// moves, presses and releases from a thread of its own, so that
        /// the app draws frames in between; `false` when it cannot.
        pub fn click(&self, window: u64, x: i16, y: i16) -> bool {
            let Ok(Ok(at)) = self
                .x11
                .translate_coordinates(window as u32, self.root, x, y)
                .map(|c| c.reply())
            else {
                return false;
            };
            let root = self.root;
            std::thread::spawn(move || {
                let (x11, _) = x11rb::connect(None).expect("X display");
                for (kind, detail) in [
                    (xproto::MOTION_NOTIFY_EVENT, 0),
                    (xproto::BUTTON_PRESS_EVENT, 1),
                    (xproto::BUTTON_RELEASE_EVENT, 1),
                ] {
                    x11.xtest_fake_input(
                        kind,
                        detail,
                        x11rb::CURRENT_TIME,
                        root,
                        at.dst_x,
                        at.dst_y,
                        0,
                    )
                    .and_then(|_| x11.flush())
                    .unwrap_or_else(|e| fail(format!("no XTest click: {e}")));
                    std::thread::sleep(Duration::from_millis(200));
                }
            });
            println!("clicking at root ({}, {})", at.dst_x, at.dst_y);
            true
        }

        /// Print `window`'s child windows: geometry, mapped, middle color.
        pub fn describe(&mut self, window: u64) {
            let Ok(Ok(tree)) = self.x11.query_tree(window as u32).map(|c| c.reply()) else {
                return;
            };
            for child in tree.children {
                let geometry = self
                    .x11
                    .get_geometry(child)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|g| (g.x, g.y, g.width, g.height));
                let mapped = self
                    .x11
                    .get_window_attributes(child)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|a| a.map_state);
                println!(
                    "child {child:#x} of {window:#x}: {geometry:?} {mapped:?} middle {:?}",
                    self.color(child)
                );
            }
        }

        /// Save window `window` as PNG in `OM_WEB_VIEWER_SHOTS` when it is
        /// set.
        pub fn shot(&mut self, window: u64, name: &str) {
            let Some(dir) = std::env::var_os("OM_WEB_VIEWER_SHOTS") else {
                return;
            };
            let window = window as u32;
            let Ok(Ok(geometry)) = self.x11.get_geometry(window).map(|c| c.reply()) else {
                return;
            };
            let (width, height) = (geometry.width, geometry.height);
            let Ok(Ok(image)) = self
                .x11
                .get_image(
                    xproto::ImageFormat::Z_PIXMAP,
                    window,
                    0,
                    0,
                    width,
                    height,
                    !0,
                )
                .map(|c| c.reply())
            else {
                return;
            };
            let mut rgb = image::RgbImage::new(u32::from(width), u32::from(height));
            for (pixel, [blue, green, red, _]) in
                rgb.pixels_mut().zip(image.data.as_chunks::<4>().0)
            {
                *pixel = image::Rgb([*red, *green, *blue]);
            }
            let path = std::path::Path::new(&dir).join(format!("{name}.png"));
            match rgb.save(&path) {
                Ok(()) => println!("screenshot {}", path.display()),
                Err(error) => println!("screenshot {name} failed: {error}"),
            }
        }
    }
}

/// What the test asks of the window system: a window is its AppKit window
/// number, a page its container view.
#[cfg(target_os = "macos")]
mod native {
    use std::time::{Duration, Instant};

    use objc2::rc::Retained;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSView, NSWindow};

    use super::{fail, ROWS, SIZE};

    /// A window's capture: the window, when, of which pages, and their
    /// colors.
    type Sample = (u64, Instant, Vec<u64>, Vec<Option<[u8; 3]>>);

    pub struct Native {
        /// Each window's last capture. The screen is read at most twice a
        /// second per window, and a window's last sample stands in
        /// meanwhile.
        captured: Vec<Sample>,
    }

    fn windows() -> Vec<Retained<NSWindow>> {
        let Some(mtm) = MainThreadMarker::new() else {
            return Vec::new();
        };
        NSApplication::sharedApplication(mtm)
            .windows()
            .iter()
            .collect()
    }

    fn window(number: u64) -> Option<Retained<NSWindow>> {
        windows()
            .into_iter()
            .find(|w| w.windowNumber() as u64 == number)
    }

    /// The containers of `window`'s pages that show, with their frames in
    /// points from the content view's top left.
    fn containers(window: &NSWindow) -> Vec<(Retained<NSView>, f64, f64, f64, f64)> {
        let Some(content) = window.contentView() else {
            return Vec::new();
        };
        let height = content.frame().size.height;
        content
            .subviews()
            .iter()
            .filter(|view| !view.isHidden())
            .map(|view| {
                let frame = view.frame();
                let top = if content.isFlipped() {
                    frame.origin.y
                } else {
                    height - frame.origin.y - frame.size.height
                };
                (
                    view,
                    frame.origin.x,
                    top,
                    frame.size.width,
                    frame.size.height,
                )
            })
            .collect()
    }

    /// The window as the system's `screencapture` saves it, without its
    /// shadow.
    fn capture(number: u64, path: &std::path::Path) -> bool {
        std::process::Command::new("screencapture")
            .args(["-x", "-o", &format!("-l{number}")])
            .arg(path)
            .status()
            .is_ok_and(|s| s.success())
    }

    impl Native {
        pub fn start() -> Option<Self> {
            Some(Native {
                captured: Vec::new(),
            })
        }

        pub fn first(frame: &eframe::Frame) -> u64 {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let Ok(RawWindowHandle::AppKit(handle)) = frame.window_handle().map(|h| h.as_raw())
            else {
                fail("not an AppKit window".into());
            };
            let view = handle.ns_view.as_ptr() as usize;
            windows()
                .into_iter()
                .find(|w| {
                    w.contentView()
                        .is_some_and(|c| Retained::as_ptr(&c) as usize == view)
                })
                .map_or_else(
                    || fail("the app's window is not found".into()),
                    |w| w.windowNumber() as u64,
                )
        }

        /// The containers in `window` the web viewer's size, top to bottom:
        /// one per List row. `None` when they do not share one column. A
        /// page under a card's close box starts below it, shorter.
        pub fn pages(&self, window: u64) -> Option<Vec<u64>> {
            let window = self::window(window)?;
            let mut pages: Vec<(i64, i64, u64)> = containers(&window)
                .into_iter()
                .filter(|(_, _, _, w, h)| {
                    w.round() == f64::from(SIZE.0) && (1.0..=f64::from(SIZE.1)).contains(&h.round())
                })
                .map(|(view, x, y, _, _)| {
                    (
                        y.round() as i64,
                        x.round() as i64,
                        Retained::as_ptr(&view) as u64,
                    )
                })
                .collect();
            pages.sort_unstable();
            pages
                .windows(2)
                .all(|pair| pair[0].1 == pair[1].1 && pair[0].0 < pair[1].0)
                .then(|| pages.into_iter().map(|(_, _, page)| page).collect())
        }

        /// The color at the middle of each of `window`'s `pages`, from a
        /// capture of the window: one of the rows' colors when it is close
        /// to it (the capture is in the display's color space).
        pub fn colors(&mut self, number: u64, pages: &[u64]) -> Vec<Option<[u8; 3]>> {
            let recent = self.captured.iter().find(|(w, at, p, _)| {
                *w == number && p == pages && at.elapsed() < Duration::from_millis(500)
            });
            if let Some((_, _, _, colors)) = recent {
                return colors.clone();
            }
            let colors = self.capture(number, pages);
            self.captured.retain(|(w, ..)| *w != number);
            self.captured
                .push((number, Instant::now(), pages.to_vec(), colors.clone()));
            colors
        }

        fn capture(&self, number: u64, pages: &[u64]) -> Vec<Option<[u8; 3]>> {
            let none = vec![None; pages.len()];
            let Some(window) = window(number) else {
                return none;
            };
            let path = std::env::temp_dir().join(format!(
                "openmaker-web-viewer-windows-{}-{number}.png",
                std::process::id()
            ));
            if !capture(number, &path) {
                return none;
            }
            let image = image::open(&path).ok().map(|i| i.to_rgb8());
            let _ = std::fs::remove_file(&path);
            let Some(image) = image else {
                return none;
            };
            let frame = window.frame().size;
            let scale = f64::from(image.width()) / frame.width;
            let title_bar = frame.height
                - window
                    .contentView()
                    .map_or(frame.height, |content| content.frame().size.height);
            let found = containers(&window);
            pages
                .iter()
                .map(|page| {
                    let (_, x, y, w, h) = found
                        .iter()
                        .find(|c| Retained::as_ptr(&c.0) as u64 == *page)?;
                    let px = ((x + w / 2.0) * scale) as u32;
                    let py = ((title_bar + y + h / 2.0) * scale) as u32;
                    let pixel = image.get_pixel_checked(px, py)?.0;
                    let close = |c: &[u8; 3]| {
                        c.iter()
                            .zip(pixel)
                            .all(|(a, b)| (i16::from(*a) - i16::from(b)).abs() < 64)
                    };
                    Some(
                        ROWS.iter()
                            .map(|(_, _, color)| *color)
                            .find(|c| close(c))
                            .unwrap_or(pixel),
                    )
                })
                .collect()
        }

        /// The New Window's AppKit window: the app's other visible window.
        pub fn second_window(&self, first: u64) -> Option<u64> {
            let others: Vec<u64> = windows()
                .into_iter()
                .filter(|w| w.isVisible())
                .map(|w| w.windowNumber() as u64)
                .filter(|number| *number != first)
                .collect();
            match others[..] {
                [window] => Some(window),
                [] => None,
                _ => fail(format!("more than one other window: {others:?}")),
            }
        }

        /// No real click here: the card pass does not click its close box.
        pub fn click(&self, _window: u64, _x: i16, _y: i16) -> bool {
            false
        }

        /// Print `window`'s containers: frame and whether they show.
        pub fn describe(&mut self, number: u64) {
            let Some(window) = window(number) else {
                return;
            };
            for (view, x, y, w, h) in containers(&window) {
                println!(
                    "container {:#x} of {number}: ({x}, {y}) {w}x{h}",
                    Retained::as_ptr(&view) as usize
                );
            }
        }

        /// Save window `window` as PNG in `OM_WEB_VIEWER_SHOTS` when it is
        /// set.
        pub fn shot(&mut self, window: u64, name: &str) {
            let Some(dir) = std::env::var_os("OM_WEB_VIEWER_SHOTS") else {
                return;
            };
            let path = std::path::Path::new(&dir).join(format!("{name}.png"));
            if capture(window, &path) {
                println!("screenshot {}", path.display());
            } else {
                println!("screenshot {name} failed");
            }
        }
    }
}

#[cfg(windows)]
mod native {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::os::windows::process::CommandExt;

    pub struct Native;

    fn windows() -> Vec<winsafe::HWND> {
        let mut found = Vec::new();
        winsafe::EnumThreadWindows(winsafe::GetCurrentThreadId(), |w| {
            if w.GetClassName().as_deref() == Ok("Window Class") {
                found.push(w);
            }
            true
        })
        .unwrap();
        found
    }

    impl Native {
        pub fn start() -> Option<Self> {
            Some(Self)
        }

        pub fn first(frame: &eframe::Frame) -> u64 {
            let RawWindowHandle::Win32(hwnd) = frame.window_handle().unwrap().as_raw() else {
                panic!("expected Win32");
            };
            hwnd.hwnd.get() as u64
        }

        pub fn second_window(&self, first: u64) -> Option<u64> {
            windows()
                .into_iter()
                .map(|w| w.ptr() as u64)
                .find(|id| *id != first)
        }

        pub fn pages(&self, window: u64) -> Option<Vec<u64>> {
            let parent = windows().into_iter().find(|w| w.ptr() as u64 == window)?;
            let mut found = Vec::new();
            parent.EnumChildWindows(|child| {
                if child.GetClassName().as_deref() == Ok("WRY_WEBVIEW") && child.IsWindowVisible() {
                    let r = child.GetWindowRect().unwrap();
                    found.push((r.top, r.left, child.ptr() as u64));
                }
                true
            });
            found.sort_unstable();
            found
                .windows(2)
                .all(|p| p[0].1 == p[1].1 && p[0].0 < p[1].0)
                .then(|| found.into_iter().map(|(_, _, id)| id).collect())
        }

        pub fn colors(&mut self, window: u64, pages: &[u64]) -> Vec<Option<[u8; 3]>> {
            if pages.is_empty() {
                return Vec::new();
            }
            let mut script = String::from(
                r#"
                Add-Type -AssemblyName System.Drawing
                $image = New-Object System.Drawing.Bitmap(1, 1)
                $g = [System.Drawing.Graphics]::FromImage($image)
                function Read-PageColor($x, $y) {
                    $g.CopyFromScreen($x, $y, 0, 0, $image.Size)
                    $p = $image.GetPixel(0,0)
                    "$($p.R) $($p.G) $($p.B)"
                }
            "#,
            );
            let Some(parent) = windows().into_iter().find(|w| w.ptr() as u64 == window) else {
                return Vec::new();
            };
            for id in pages {
                parent.EnumChildWindows(|w| {
                    if w.ptr() as u64 == *id {
                        let r = w.GetWindowRect().unwrap();
                        script.push_str(&format!(
                            "Read-PageColor {} {}\n",
                            (r.left + r.right) / 2,
                            (r.top + r.bottom) / 2
                        ));
                        return false;
                    }
                    true
                });
            }
            let out = std::process::Command::new("powershell.exe")
                .creation_flags(0x0800_0000)
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|line| {
                    let rgb: Vec<u8> = line
                        .split_whitespace()
                        .filter_map(|s| s.parse().ok())
                        .collect();
                    rgb.try_into().ok()
                })
                .collect()
        }

        /// No real click here: the card pass does not click its close box.
        pub fn click(&self, _window: u64, _x: i16, _y: i16) -> bool {
            false
        }

        pub fn describe(&mut self, window: u64) {
            eprintln!("WebView2 pages of {window:#x}: {:?}", self.pages(window));
        }

        pub fn shot(&mut self, _: u64, _: &str) {}
    }
}

/// The card pass once its close box was clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterCard {
    /// Until the card closes and the app's page shows.
    Closing,
    /// The test's area covers this page, until it hides.
    Covered(u64),
    /// The area is gone, until the page shows again.
    Uncovered(u64),
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct Driver {
    app: OpenMakerApp,
    native: native::Native,
    deadline: Instant,
    pass: Pass,
    pixels_per_point: f32,
    /// The card's rows' pages, once the card pass clicked its close box.
    clicked: Option<Vec<u64>>,
    after_card: AfterCard,
    /// The zoom pass's New Window's pages showed at this many of
    /// [`ZOOMS`].
    #[cfg(target_os = "linux")]
    zoomed: usize,
    /// The zoom pass: the pause bar's Continue as last drawn
    /// ([`ContinueButton`]).
    #[cfg(target_os = "linux")]
    continue_at: Option<(egui::ViewportId, egui::Rect)>,
    /// The zoom pass: when the test last clicked Continue.
    #[cfg(target_os = "linux")]
    continued: Option<Instant>,
}

/// Where the pause bar's Continue button was last drawn: its viewport and
/// its rect in points. It is found by its role and accessible name, as the
/// kittest tests find it.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct ContinueButton(Option<(egui::ViewportId, egui::Rect)>);

#[cfg(target_os = "linux")]
impl egui::Plugin for ContinueButton {
    fn debug_name(&self) -> &'static str {
        "web viewer windows test: Continue"
    }

    fn on_end_pass(&mut self, ui: &mut egui::Ui) {
        use egui::accesskit::Role;
        let viewport = ui.ctx().viewport_id();
        let found = ui.ctx().viewport(|state| {
            let nodes = &state.this_pass.accesskit_state.as_ref()?.nodes;
            let bounds = nodes
                .values()
                .find(|n| n.role() == Role::Button && n.label() == Some("Continue"))?
                .bounds()?;
            Some(egui::Rect::from_min_max(
                egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
            ))
        });
        match found {
            Some(rect) => self.0 = Some((viewport, rect)),
            None if self.0.is_some_and(|(shown, _)| shown == viewport) => self.0 = None,
            None => {}
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Driver {
    /// The colors of `window`'s pages, top row first, once each shows red
    /// or blue.
    fn page_colors(&mut self, window: u64) -> Option<Vec<[u8; 3]>> {
        let pages = self.native.pages(window)?;
        let colors: Vec<[u8; 3]> = self
            .native
            .colors(window, &pages)
            .into_iter()
            .flatten()
            .collect();
        let painted = colors.len() == pages.len()
            && colors
                .iter()
                .all(|c| ROWS.iter().any(|(_, _, color)| color == c));
        painted.then_some(colors)
    }

    fn step(&mut self, first: u64) {
        #[cfg(target_os = "linux")]
        if self.pass == Pass::Zoom {
            return self.step_zoom(first);
        }
        if self.pass != Pass::Windows {
            return self.step_one_window(first);
        }
        // The List's rows in record order, and Form view's current record.
        let rows = ROWS.map(|(_, _, color)| color).to_vec();
        let current = vec![ROWS[0].2];
        let first_colors = self.page_colors(first);
        let second = self.native.second_window(first);
        let second_colors = second.and_then(|w| self.page_colors(w));
        if Instant::now() > self.deadline {
            for (name, window) in [("timeout-first", Some(first)), ("timeout-second", second)] {
                let Some(window) = window else { continue };
                self.native.shot(window, name);
                self.native.describe(window);
            }
            fail(format!(
                "timed out: first window {first:#x} pages {:?} colors {first_colors:?}; \
                 second window {second:x?} colors {second_colors:?}; error {:?}",
                self.native.pages(first),
                self.app.error(),
            ));
        }
        let (Some(first_colors), Some(second), Some(second_colors)) =
            (first_colors, second, second_colors)
        else {
            return;
        };
        if first_colors != current || second_colors.len() < rows.len() {
            return;
        }
        println!(
            "first window {first:#x}: pages {:?}, colors {first_colors:?}",
            self.native.pages(first)
        );
        println!(
            "second window {second:#x}: pages {:?}, colors {second_colors:?}",
            self.native.pages(second)
        );
        if second_colors != rows {
            fail(format!(
                "the second window's rows show {second_colors:?}, not each its own record's \
                 page ({rows:?})"
            ));
        }
        self.native.shot(first, "1-first-window-form");
        self.native.shot(second, "2-second-window-list");
        println!("PASS");
        std::process::exit(0);
    }

    /// The zoom pass: the New Window opens at 200%, changes to 100% (as
    /// View > Actual Size does) and back to 200%, its script paused at each
    /// level. At each, its List's rows' pages have the viewer's size and
    /// left edge at that zoom and lie a row's height apart, each fills its
    /// frame along both axes, and none shows outside it; then the test
    /// clicks Continue
    /// ([#1046](https://github.com/OpenMaker-Dev/openmaker/issues/1046)).
    #[cfg(target_os = "linux")]
    fn step_zoom(&mut self, first: u64) {
        let rows: Vec<[u8; 3]> = ROWS.map(|(_, _, color)| color).to_vec();
        let percent = ZOOMS[self.zoomed];
        let scaled = |points: u16| i32::from(points) * i32::from(percent) / 100;
        let second = self.native.second_window(first);
        // The New Window's shown child windows, top to bottom.
        let mut pages = second.map(|w| self.native.mapped(w)).unwrap_or_default();
        pages.sort_unstable_by_key(|&(_, [_, top, _, _])| top);
        let ids: Vec<u64> = pages.iter().map(|(page, _)| u64::from(*page)).collect();
        let listed: Vec<String> = pages
            .iter()
            .map(|(page, place)| format!("{page:#x} at {place:?}"))
            .collect();
        if Instant::now() > self.deadline {
            for (name, window) in [
                ("timeout-zoom", Some(first)),
                ("timeout-zoom-second", second),
            ] {
                let Some(window) = window else { continue };
                self.native.shot(window, name);
                self.native.describe(window);
            }
            let fill: Vec<_> = ids.iter().map(|p| self.native.fill(*p)).collect();
            fail(format!(
                "timed out (zoom): second window {second:x?} at {percent}%: pages {listed:?}, \
                 middle, corners and sides {fill:?}; paused {}, Continue {:?}; error {:?}",
                self.app.script_paused(),
                self.continue_at,
                self.app.error(),
            ));
        }
        let Some(second) = second else {
            return;
        };
        // One page per row and no other window, each the viewer's size at
        // this zoom, at its left (the layout starts at the window's left
        // edge) and a row's height below the one before.
        let first_top = pages.first().map_or(0, |(_, [_, top, _, _])| *top);
        let placed = pages.len() == rows.len()
            && pages.iter().enumerate().all(|(row, (_, place))| {
                let top = first_top + row as i32 * scaled(ROW_HEIGHT);
                *place == [scaled(VIEWER_AT.0), top, scaled(SIZE.0), scaled(SIZE.1)]
            });
        if !placed {
            return;
        }
        // Each page fills its frame, and no page's color shows around it.
        let filled = ids
            .iter()
            .zip(&rows)
            .all(|(page, color)| self.native.fills(*page, *color));
        let around = ids.iter().all(|page| {
            self.native
                .around(second, *page)
                .iter()
                .all(|c| c.is_some_and(|c| !rows.contains(&c)))
        });
        if !(filled && around) {
            return;
        }
        // The script paused at this level, its Continue in the New Window.
        let button = self
            .continue_at
            .filter(|(viewport, _)| *viewport != egui::ViewportId::ROOT);
        let Some((_, button)) = button.filter(|_| self.app.script_paused()) else {
            return;
        };
        let since = self.continued.map_or(String::new(), |at| {
            format!(", {} ms after Continue", at.elapsed().as_millis())
        });
        println!(
            "zoom: second window {second:#x} at {percent}%: pages {listed:?} fill their \
             frames{since}"
        );
        self.native
            .shot(second, &format!("{}-zoom-{percent}", 7 + self.zoomed));
        self.zoomed += 1;
        if self.zoomed == ZOOMS.len() {
            println!("PASS (zoom)");
            std::process::exit(0);
        }
        let at = button.center() * self.pixels_per_point;
        if !self
            .native
            .click(second, at.x.round() as i16, at.y.round() as i16)
        {
            fail("zoom: no click on the pause bar's Continue".into());
        }
        self.continued = Some(Instant::now());
    }

    /// With embedded viewports or a card: the List's rows' pages in the
    /// app's own window, once the New Window covers its Form page, which
    /// hides (a page of it still shown would be another column).
    fn step_one_window(&mut self, first: u64) {
        if let Some(card_pages) = self.clicked.clone() {
            return self.card_closed(first, &card_pages);
        }
        let pass = self.pass.name();
        let rows = ROWS.map(|(_, _, color)| color).to_vec();
        let colors = self.page_colors(first);
        if Instant::now() > self.deadline {
            self.native.shot(first, &format!("timeout-{pass}"));
            self.native.describe(first);
            fail(format!(
                "timed out ({pass}): window {first:#x} pages {:?} colors {colors:?}; error {:?}",
                self.native.pages(first),
                self.app.error(),
            ));
        }
        let Some(colors) = colors.filter(|c| c.len() >= rows.len()) else {
            return;
        };
        println!(
            "{pass}: window {first:#x}: pages {:?}, colors {colors:?}",
            self.native.pages(first)
        );
        if let Some(other) = self.native.second_window(first) {
            fail(format!("{pass}, but another window {other:#x}"));
        }
        if self.pass == Pass::Card && self.app.cards().len() != 1 {
            fail(format!("no card over the window: {:?}", self.app.cards()));
        }
        if colors != rows {
            fail(format!(
                "the {pass} List's rows show {colors:?}, not each its own record's page \
                 ({rows:?})"
            ));
        }
        if self.pass != Pass::Card {
            self.native.shot(first, "3-embedded-window-list");
            println!("PASS ({pass})");
            std::process::exit(0);
        }
        self.native.shot(first, "4-card-list");
        // The first row's page is shown, below the close box: a click at
        // the button's middle reaches the card, not the page.
        let Some(button) = self.app.cards().first().and_then(|c| c.close_box) else {
            fail("the card has no close box".into());
        };
        let at = button.center() * self.pixels_per_point;
        if !self
            .native
            .click(first, at.x.round() as i16, at.y.round() as i16)
        {
            println!("{pass}: no real click on this platform; the close box is not clicked");
            println!("PASS ({pass})");
            std::process::exit(0);
        }
        self.clicked = Some(self.native.pages(first).unwrap_or_default());
    }

    /// After the click on the card's close box: the card closes, its pages
    /// go, and the app's own page (Form view's, hidden since the card
    /// opened over it) shows, red. Then the test's area covers it, and it
    /// hides; the area goes, and the same page shows again, red
    /// ([#2409](https://github.com/OpenMaker-Dev/openmaker/issues/2409)).
    fn card_closed(&mut self, first: u64, card_pages: &[u64]) {
        let cards = self.app.cards();
        let pages = self.native.pages(first);
        if Instant::now() > self.deadline {
            self.native.shot(first, "timeout-card-close");
            self.native.describe(first);
            fail(format!(
                "after the click on the card's close box ({:?}): cards {cards:?}, window \
                 {first:#x} pages {pages:?}; error {:?}",
                self.after_card,
                self.app.error(),
            ));
        }
        let red = self.page_colors(first) == Some(vec![ROWS[0].2]);
        match (self.after_card, pages.as_deref()) {
            (AfterCard::Closing, Some(&[page]))
                if cards.is_empty() && !card_pages.contains(&page) && red =>
            {
                println!("card: closed by its close box; window {first:#x}: page {page:#x}");
                self.native.shot(first, "5-card-closed");
                self.after_card = AfterCard::Covered(page);
            }
            (AfterCard::Covered(page), Some([])) => {
                println!("card: page {page:#x} hid under the test's area");
                self.after_card = AfterCard::Uncovered(page);
            }
            (AfterCard::Uncovered(page), Some(&[shown])) if shown == page && red => {
                println!("card: page {page:#x} shown again");
                self.native.shot(first, "6-page-shown-again");
                println!("PASS (card)");
                std::process::exit(0);
            }
            _ => {}
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl eframe::App for Driver {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        eframe::App::ui(&mut self.app, ui, frame);
        #[cfg(target_os = "linux")]
        if self.pass == Pass::Zoom {
            self.continue_at = ui
                .ctx()
                .with_plugin(|button: &mut ContinueButton| button.0)
                .flatten();
        }
        if let AfterCard::Covered(_) = self.after_card {
            // Over the whole window, above the app's layers: its pages hide.
            let size = ui.ctx().content_rect().size();
            egui::Area::new(egui::Id::unique("test-cover"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::Pos2::ZERO)
                .show(ui.ctx(), |ui| ui.allocate_space(size));
        }
        self.pixels_per_point = ui.ctx().pixels_per_point();
        self.step(native::Native::first(frame));
        ui.ctx().request_repaint_after(Duration::from_millis(50));
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn main() {
    println!("skipped: no web viewer backend on this platform");
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn main() {
    let Some(native) = native::Native::start() else {
        return;
    };
    let pass = Pass::current();
    if pass == Pass::Windows {
        // A process runs one event loop: each other pass has its own.
        let exe = std::env::current_exe().unwrap_or_else(|e| fail(format!("no executable: {e}")));
        for other in Pass::OTHERS {
            let name = other.name();
            // Its watchdog starts only once it has its display: this bounds
            // the wait before that too.
            let mut child = std::process::Command::new(&exe)
                .env(PASS, name)
                .spawn()
                .unwrap_or_else(|e| fail(format!("the {name} run did not start: {e}")));
            let deadline = Instant::now() + Duration::from_secs(240);
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    other => {
                        let _ = child.kill();
                        let _ = child.wait();
                        fail(format!("the {name} run did not end: {other:?}"));
                    }
                }
            };
            if !status.success() {
                fail(format!("the {name} run: {status}"));
            }
        }
    }
    // As `om_gui::run` does, before any other thread starts.
    om_gui::prepare_web_viewers();
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(180));
        eprintln!("FAIL: watchdog");
        std::process::exit(3);
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OpenMaker web viewer windows test")
            .with_inner_size([900.0, 600.0])
            .with_position([0.0, 0.0]),
        // The app's own options, which put the windows on X11 for the X11
        // backend, also with a `WAYLAND_DISPLAY` inherited from a session.
        ..om_gui::native_options().expect("a display to open the windows on")
    };
    let result = eframe::run_native(
        "OpenMaker web viewer windows test",
        options,
        Box::new(move |cc| {
            om_gui::install_theme(&cc.egui_ctx);
            if pass == Pass::Embedded {
                cc.egui_ctx.set_embed_viewports(true);
            }
            #[cfg(target_os = "linux")]
            if pass == Pass::Zoom {
                // For the pause bar's Continue (`ContinueButton`).
                cc.egui_ctx.enable_accesskit();
                cc.egui_ctx.add_plugin(ContinueButton::default());
            }
            let app = OpenMakerApp::new(Box::new(Provider(pass))).open_on_launch(Connection {
                host: "web-viewer.test.invalid".into(),
                port: 5003,
                file: "Rows.fmp12".into(),
                account: "Admin".into(),
                password: String::new(),
            });
            Ok(Box::new(Driver {
                app,
                native,
                deadline: Instant::now() + Duration::from_secs(120),
                pass,
                pixels_per_point: 1.0,
                clicked: None,
                after_card: AfterCard::Closing,
                #[cfg(target_os = "linux")]
                zoomed: 0,
                #[cfg(target_os = "linux")]
                continue_at: None,
                #[cfg(target_os = "linux")]
                continued: None,
            }))
        }),
    );
    fail(format!("the event loop ended first: {result:?}"));
}
