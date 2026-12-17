//! Focused end-to-end acceptance through the real desktop script host.
use super::*;
use crate::scripting::{PdfDialog, Prompt};
use om_layout::{
    Color, DataFormat, FieldObject, Layout, LayoutDef, LayoutObject, NumberFormat, ObjectStore,
    ObjectStyle, Part, Property, Rect, StyleSet,
};

fn style(size: f64, bold: bool, background: Option<Color>) -> ObjectStyle {
    let mut props = vec![
        Property {
            id: 69,
            length: Some(om_layout::Length {
                value: size,
                ..Default::default()
            }),
            ..Default::default()
        },
        Property {
            id: 65,
            int: Some(if bold { 700 } else { 400 }),
            ..Default::default()
        },
    ];
    if let Some(color) = background {
        props.push(Property {
            id: 7,
            color: Some(color),
            ..Default::default()
        });
    }
    ObjectStyle {
        local_styles: Some(StyleSet {
            components: vec![om_layout::style::ComponentStyle {
                component: 1,
                state: 1,
                properties: props,
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    }
}
/// `style` with every corner rounded to `radius` in `unit` (6 pt, 1 %) and
/// a solid border of `width` points in `color` on every side (style
/// properties 32-35, 28-31, 20-23 and 24-27; layout-model.md 6.5).
fn rounded(style: &mut ObjectStyle, radius: f64, unit: i32, width: f64, color: Color) {
    let properties = &mut style.local_styles.as_mut().unwrap().components[0].properties;
    for side in 0..4 {
        let length = |value, unit| {
            Some(om_layout::Length {
                value,
                unit,
                ..Default::default()
            })
        };
        properties.extend([
            Property {
                id: 32 + side,
                length: length(radius, unit),
                ..Default::default()
            },
            Property {
                id: 28 + side,
                length: length(width, 6),
                ..Default::default()
            },
            Property {
                id: 20 + side,
                color: Some(color),
                ..Default::default()
            },
            Property {
                id: 24 + side,
                int: Some(5),
                ..Default::default()
            },
        ]);
    }
}
fn rect(left: f64, top: f64, width: f64, height: f64) -> Rect {
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
        ..Default::default()
    }
}
fn label(id: u64, value: &str, bounds: Rect, size: f64, bold: bool) -> LayoutObject {
    LayoutObject {
        id,
        object_type: 2,
        text: Some(value.into()),
        bounds: Some(bounds),
        style: Some(style(size, bold, None)),
        rich_text: Some(om_layout::StyledText {
            text: value.into(),
            character_runs: vec![om_layout::StyledRun {
                range: 0..value.len(),
                style: om_layout::CharacterStyle {
                    font_size: Some(size),
                    faces: Some(if bold { 256 } else { 0 }),
                    face_mask: Some(256),
                    ..Default::default()
                },
            }],
            paragraph_runs: vec![om_layout::StyledRun {
                range: 0..value.len(),
                style: om_layout::ParagraphStyle {
                    line_height: Some(1.0),
                    line_height_unit: Some(0),
                    ..Default::default()
                },
            }],
        }),
        ..Default::default()
    }
}
fn field(id: u64, key: u64, bounds: Rect) -> LayoutObject {
    LayoutObject {
        id,
        object_type: 1,
        bounds: Some(bounds),
        style: Some(style(12.0, false, None)),
        field_obj: Some(FieldObject {
            num_of_reps: 1,
            field_spec: Some(om_layout::FieldSpec {
                table_key: 5,
                field_key: key,
                repetition: 1,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}
pub(super) fn document() -> RenderLayout {
    let mut amount = field(5, 3, rect(360.0, 138.0, 150.0, 28.0));
    amount.data_format = Some(DataFormat {
        number: NumberFormat {
            flags: 0x080e,
            decimal_places: 2,
            symbol: "$".into(),
            decimal_separator: '.',
            thousands_separator: ',',
            ..Default::default()
        },
        font_height: 12,
        date: Default::default(),
        time: Default::default(),
        raw: Vec::new(),
    });
    let mut objects = vec![
        label(
            1,
            "Synthetic records report",
            rect(12.0, 6.0, 500.0, 32.0),
            18.0,
            true,
        ),
        label(
            2,
            "Label / calculated row context",
            rect(12.0, 44.0, 500.0, 22.0),
            10.0,
            false,
        ),
        field(3, 1, rect(12.0, 86.0, 330.0, 26.0)),
        field(4, 4, rect(12.0, 112.0, 500.0, 26.0)),
        amount,
        label(
            6,
            "Wrapped text stays within the body part and continues onto its next line.",
            rect(12.0, 148.0, 290.0, 52.0),
            11.0,
            false,
        ),
        LayoutObject {
            id: 7,
            object_type: 5,
            bounds: Some(rect(320.0, 148.0, 24.0, 24.0)),
            style: Some(style(
                12.0,
                false,
                Some(Color {
                    red: 0.2,
                    green: 0.4,
                    blue: 0.7,
                    alpha: 1.0,
                }),
            )),
            ..Default::default()
        },
        LayoutObject {
            id: 8,
            object_type: 4,
            bounds: Some(rect(12.0, 212.0, 500.0, 0.0)),
            ..Default::default()
        },
        label(
            9,
            "Repeated footer",
            rect(12.0, 226.0, 300.0, 24.0),
            11.0,
            false,
        ),
    ];
    let mut page_number = label(10, "Page", rect(400.0, 226.0, 110.0, 24.0), 11.0, false);
    page_number.text_runs = vec![
        om_layout::TextRun::Literal("Page ".into()),
        om_layout::TextRun::MergeField("Page".into()),
    ];
    objects.push(page_number);
    RenderLayout {
        layout: Layout {
            id: 1,
            name: "Synthetic report".into(),
            def: Some(LayoutDef {
                base_width: 540.0,
                table_alias_key: 5,
                ..Default::default()
            }),
            parts: vec![
                Part {
                    part_type: 1,
                    top: 0.0,
                    height: 80.0,
                    ..Default::default()
                },
                Part {
                    part_type: 4,
                    top: 80.0,
                    height: 140.0,
                    ..Default::default()
                },
                Part {
                    part_type: 7,
                    top: 220.0,
                    height: 40.0,
                    ..Default::default()
                },
            ],
            objects: ObjectStore {
                root: objects.iter().map(|o| o.id).collect(),
                objects,
                ..Default::default()
            },
            ..Default::default()
        },
        field_bindings: Default::default(),
    }
}

pub(super) fn title_grand_document() -> RenderLayout {
    let mut document = document();
    let layout = &mut document.layout;
    let mut top = 0.0;
    layout.parts = [
        (0, 80.0),
        (1, 40.0),
        (2, 100.0),
        (4, 140.0),
        (6, 500.0),
        (7, 40.0),
        (8, 60.0),
    ]
    .into_iter()
    .map(|(part_type, height)| {
        let part = Part {
            part_type,
            top,
            height,
            ..Default::default()
        };
        top += height;
        part
    })
    .collect();
    layout.objects.objects.retain(|o| (3..=8).contains(&o.id));
    for object in &mut layout.objects.objects {
        let bounds = object.bounds.as_mut().unwrap();
        bounds.top += 140.0;
        bounds.bottom += 140.0;
    }
    for (id, prefix, field, top) in [
        (20, "Title header / ", "Caption", 8.0),
        (21, "Header / ", "Caption", 88.0),
        (22, "Leading total ", "TotalAmount", 128.0),
        (23, "Leading page ", "Page", 156.0),
        (24, "Trailing total ", "TotalAmount", 368.0),
        (25, "Grand record / ", "Caption", 396.0),
        (26, "Grand page ", "Page", 424.0),
        (27, "Page total ", "TotalPage", 452.0),
        (28, "SQL page total ", "SqlTotalPage", 480.0),
        (29, "Footer / ", "Caption", 868.0),
        (30, "Title footer / ", "Caption", 908.0),
    ] {
        let mut object = label(id, prefix, rect(12.0, top, 510.0, 26.0), 12.0, false);
        object.text_runs = vec![
            om_layout::TextRun::Literal(prefix.into()),
            om_layout::TextRun::MergeField(field.into()),
        ];
        layout.objects.objects.push(object);
    }
    layout.objects.root = layout.objects.objects.iter().map(|o| o.id).collect();
    document
}

/// The ordinary report as layout 3, whose tab panels decide which pages
/// Preview draws (#1368). Its header prints on the first page only, with a
/// field showing two repetitions of the field's one, refused there. A tab
/// control in the body shows Alpha by default, whose label has an object
/// option reports refuse on every page; Beta prints.
pub(super) fn tabbed_document() -> RenderLayout {
    let mut document = document();
    let layout = &mut document.layout;
    layout.id = 3;
    layout.name = "Tabbed".into();
    layout.parts[0].part_type = 0;
    layout.objects.objects.retain(|o| o.id != 2);
    layout.objects.root.retain(|id| *id != 2);
    let mut repeated = field(40, 1, rect(12.0, 44.0, 330.0, 26.0));
    repeated.field_obj.as_mut().unwrap().num_of_reps = 2;
    let control = LayoutObject {
        id: 50,
        object_type: 11,
        bounds: Some(rect(350.0, 168.0, 160.0, 42.0)),
        tab: Some(om_layout::TabObject {
            tab_height: 18,
            default_panel_key: 51,
            ..Default::default()
        }),
        children: vec![51, 52],
        ..Default::default()
    };
    let panel = |id: u64, name: &str, left: i32, content: u64| LayoutObject {
        id,
        object_type: 12,
        parent: Some(50),
        bounds: Some(rect(0.0, 0.0, 160.0, 42.0)),
        text: Some(name.into()),
        tab_panel: Some(om_layout::TabPanelObject {
            tab_left_edge: left,
            tab_width: 80,
            ..Default::default()
        }),
        children: vec![content],
        ..Default::default()
    };
    let content = |id: u64, text: &str, panel: u64| LayoutObject {
        parent: Some(panel),
        ..label(id, text, rect(6.0, 20.0, 148.0, 18.0), 11.0, false)
    };
    // An object option no report prints (`printed_flags`), and nothing
    // else reads.
    let alpha = LayoutObject {
        flags: 0x0010_0000,
        ..content(53, "Alpha content", 51)
    };
    layout.objects.root.extend([40, 50]);
    layout.objects.objects.extend([
        repeated,
        control,
        panel(51, "Alpha", 0, 53),
        panel(52, "Beta", 80, 54),
        alpha,
        content(54, "Beta content", 52),
    ]);
    document
}

/// The ordinary fixture with static PNG/JPEG pictures in every part.
pub(super) fn picture_document() -> RenderLayout {
    let mut document = document();
    crate::report::tests::add_pictures(&mut document.layout);
    document
}

/// A field beside a button and a group with a caption over a filled
/// rounded rectangle at the group's origin (#263).
pub(super) fn button_group_document() -> RenderLayout {
    let mut document = document();
    let fill = Color {
        red: 0.85,
        green: 0.92,
        blue: 0.85,
        alpha: 1.0,
    };
    let mut backdrop_style = style(12.0, false, Some(fill));
    rounded(&mut backdrop_style, 12.0, 6, 2.0, BLUE);
    let backdrop = LayoutObject {
        id: 21,
        object_type: 6,
        flags: 0x2, // Locked in Layout mode, still printable.
        bounds: Some(rect(0.0, 0.0, 260.0, 56.0)),
        style: Some(backdrop_style),
        parent: Some(20),
        ..Default::default()
    };
    let mut caption = label(
        22,
        "Grouped caption",
        rect(10.0, 16.0, 220.0, 24.0),
        12.0,
        false,
    );
    caption.parent = Some(20);
    let group = LayoutObject {
        id: 20,
        object_type: 8,
        bounds: Some(rect(12.0, 120.0, 260.0, 56.0)),
        group: Some(om_layout::GroupObject::default()),
        children: vec![21, 22],
        ..Default::default()
    };
    let mut button = label(
        30,
        "Print button",
        rect(300.0, 120.0, 160.0, 32.0),
        12.0,
        false,
    );
    button.object_type = 10;
    button.button = Some(om_layout::ButtonObject::default());
    button.style = Some(style(
        12.0,
        false,
        Some(Color {
            red: 0.8,
            green: 0.85,
            blue: 0.95,
            alpha: 1.0,
        }),
    ));
    // A theme button's rounded corners and its border.
    rounded(
        button.style.as_mut().unwrap(),
        8.0,
        6,
        1.0,
        Color {
            red: 0.2,
            green: 0.3,
            blue: 0.6,
            alpha: 1.0,
        },
    );
    // Some vertical captions store their turn only in the local style.
    let mut vertical = label(
        31,
        "Side label",
        rect(482.0, 120.0, 16.0, 56.0),
        10.0,
        false,
    );
    vertical
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .push(Property {
            id: 613,
            int: Some(900),
            ..Default::default()
        });
    let layout = &mut document.layout;
    layout.name = "Buttons and groups".into();
    // The ordinary report's header and footer labels and its name field.
    layout
        .objects
        .objects
        .retain(|o| [1, 2, 3, 9].contains(&o.id));
    layout
        .objects
        .objects
        .extend([group, backdrop, caption, button, vertical]);
    layout.objects.root = vec![1, 2, 3, 20, 30, 31, 9];
    document
}

/// One PDF page drawn on white at a pixel per point, independently of the
/// writer (as om-calc renders PDF containers).
fn raster(bytes: &[u8], index: usize) -> image::RgbaImage {
    use hayro::hayro_interpret::{hayro_syntax::Pdf, InterpreterSettings};
    let pdf = Pdf::new(Arc::new(bytes.to_vec())).unwrap();
    let pixmap = hayro::render(
        &pdf.pages()[index],
        &hayro::RenderCache::new(),
        &InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: 1.0,
            y_scale: 1.0,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    image::RgbaImage::from_raw(
        u32::from(pixmap.width()),
        u32::from(pixmap.height()),
        pixmap.data_as_u8_slice().to_vec(),
    )
    .unwrap()
}

#[test]
fn static_pictures_embed_once_in_pdf_and_fake_print_and_bad_images_refuse_atomically() {
    use crate::report::tests::{add_pictures, assert_pictures, png, JPEG_KEY, PNG_KEY};
    use om_layout::{LibraryImage, LibraryImageFormat};
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join("pictures.pdf");
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$pdfError", "Get ( LastError )"),
        print,
        exit("$pdfError & \"|\" & Get ( LastError ) & \"|\" & Get ( RecordID )"),
    ]);
    c.server.lock().unwrap().refresh_render = Some(picture_document());
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    let window = || WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    };
    c.run_in(window());
    assert_eq!(c.result(), "0|0|9");
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(fake.jobs.lock().unwrap()[0].bytes, saved);
    let text = String::from_utf8_lossy(&saved);
    assert!(text.contains("/Count 3"));
    // Seven static formats, including a PNG alpha mask, are embedded once
    // for the whole report, however many parts, pages and image fills
    // repeat them.
    assert_eq!(text.matches("/Subtype /Image").count(), 8);
    assert_eq!(text.matches("/SMask").count(), 1);
    // The header PNG's unit square, top row first, covers its whole frame
    // (layout 320, 16 to 480, 64, inside the printer's margins).
    let margins = om_layout::paper::PaperSettings::default().printer_margins();
    assert!(text.contains(&format!(
        "160 0 0 48 {} {} cm",
        margins.left + 320.0,
        792.0 - margins.top - 64.0
    )));
    // So does the first body's image fill (object 46, layout 488, 172 to
    // 532, 208), the JPEG the body's picture embeds.
    assert!(text.contains(&format!(
        "44 0 0 36 {} {} cm",
        margins.left + 488.0,
        792.0 - margins.top - 208.0
    )));

    let layout = &picture_document().layout;
    let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap();
    let plan = om_layout::pagination::paginate(layout, 9, paper.clone(), &[]).unwrap();
    for (page, parts) in [(0, 6), (2, 3)] {
        let raster = raster(&saved, page);
        raster
            .save(output.join(format!("pictures-hayro-page-{}.png", page + 1)))
            .unwrap();
        let sampled = assert_pictures(layout, &plan, page, "PDF", |x, y| {
            let pixel = raster.get_pixel(x as u32, y as u32);
            [pixel[0], pixel[1], pixel[2]]
        });
        assert_eq!(sampled, parts, "header, every body and footer");
    }

    // Damaged and missing pictures refuse both outputs: the saved PDF stays
    // and nothing is spooled.
    for (key, image, reason) in [
        (
            PNG_KEY,
            Some(png()[..40].to_vec()),
            "Library image 7 could not be decoded",
        ),
        (
            JPEG_KEY,
            None,
            "The picture of report object 44 (library image 8) is missing",
        ),
    ] {
        let mut broken = picture_document();
        broken.layout.library_images.remove(&key);
        if let Some(data) = image {
            broken.layout.library_images.insert(
                key,
                LibraryImage {
                    format: LibraryImageFormat::Png,
                    data,
                },
            );
        }
        c.server.lock().unwrap().refresh_render = Some(broken);
        c.session.s.file.rendered.clear();
        c.run_in(window());
        assert_eq!(c.result(), "3|3|9");
        assert!(
            crate::scripting::host::last_failure()
                .as_deref()
                .is_some_and(|f| f.starts_with(reason)),
            "{:?}",
            crate::scripting::host::last_failure()
        );
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(fake.jobs.lock().unwrap().len(), 1);
    }
    // Mismatched format bytes, tints and grouped pictures stay refused.
    let mut layout = document().layout;
    add_pictures(&mut layout);
    layout.library_images.get_mut(&PNG_KEY).unwrap().format = LibraryImageFormat::Svg;
    let refuse = |layout: &Layout| {
        crate::report::render_pdf(layout, 1, paper.clone(), &[], |o, _| {
            Ok(o.text.clone().unwrap_or_default())
        })
        .unwrap_err()
        .message
    };
    assert!(refuse(&layout).contains("could not be decoded"));
    layout = picture_document().layout;
    layout
        .objects
        .objects
        .iter_mut()
        .find(|o| o.id == 45)
        .unwrap()
        .graphic
        .as_mut()
        .unwrap()
        .mix_color = 1;
    assert_eq!(refuse(&layout), "Unsupported report picture options: 45");
    layout = picture_document().layout;
    layout
        .objects
        .objects
        .iter_mut()
        .find(|o| o.id == 45)
        .unwrap()
        .parent = Some(40);
    assert_eq!(refuse(&layout), "Nested report objects are unsupported");
    // An image fill whose image is missing refuses as a picture does.
    layout = picture_document().layout;
    layout
        .objects
        .objects
        .iter_mut()
        .find(|o| o.id == 46)
        .unwrap()
        .style = crate::report::tests::image_filled(9);
    assert_eq!(
        refuse(&layout),
        "The image fill of report object 46 (library image 9) is missing"
    );
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|e| e.ends_with(":write")));
}

/// The synthetic Region of a report row: the found order 7 2 9 | 4 8 1 6 |
/// 3 5 is sorted by it.
pub(super) fn region(id: i64) -> &'static str {
    match id {
        7 | 2 | 9 => "East",
        4 | 8 | 1 | 6 => "North",
        _ => "West",
    }
}

/// Header, leading and trailing sub-summaries by Region (field 10 of
/// occurrence 5), body, trailing grand summary and footer.
pub(super) fn grouped_document() -> RenderLayout {
    let mut document = document();
    let layout = &mut document.layout;
    let region = vec![0x06, 0x05, 0x00, 0x01, 0x05, 0x01, 10];
    let mut top = 0.0;
    layout.parts = [
        (1, 40.0),
        (3, 60.0),
        (4, 140.0),
        (5, 60.0),
        (6, 40.0),
        (7, 40.0),
    ]
    .into_iter()
    .map(|(part_type, height)| {
        let part = Part {
            part_type,
            top,
            height,
            break_field_key: if matches!(part_type, 3 | 5) {
                region.clone()
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        top += height;
        part
    })
    .collect();
    layout.objects.objects.retain(|o| (3..=8).contains(&o.id));
    for object in &mut layout.objects.objects {
        let bounds = object.bounds.as_mut().unwrap();
        bounds.top += 20.0;
        bounds.bottom += 20.0;
    }
    use om_layout::TextRun::{Literal, MergeField};
    let merge = |name: &str| MergeField(name.into());
    let text = |s: &str| Literal(s.into());
    for (id, top, runs) in [
        (40, 8.0, vec![text("Grouped / "), merge("Caption")]),
        (
            41,
            44.0,
            vec![
                text("Leading "),
                merge("Region"),
                text(" "),
                merge("TotalAmount"),
                text(" from "),
                merge("Caption"),
            ],
        ),
        (42, 72.0, vec![text("Leading page "), merge("Page")]),
        (
            43,
            244.0,
            vec![
                text("Trailing "),
                merge("Region"),
                text(" "),
                merge("TotalAmount"),
                text(" to "),
                merge("Caption"),
            ],
        ),
        (
            44,
            272.0,
            vec![
                text("Trailing page "),
                merge("Page"),
                text(" group "),
                merge("TotalPage"),
                text(" sql "),
                merge("SqlTotalPage"),
            ],
        ),
        (
            45,
            306.0,
            vec![
                text("Grand total "),
                merge("TotalAmount"),
                text(" page "),
                merge("Page"),
            ],
        ),
        (46, 346.0, vec![text("Footer page "), merge("Page")]),
    ] {
        let mut object = label(id, "", rect(12.0, top, 510.0, 26.0), 12.0, false);
        object.rich_text = None;
        object.text_runs = runs;
        layout.objects.objects.push(object);
    }
    // A merge field with its object's own currency format, as the Assets
    // starter's Asset Details header shows <<Price>> (#648).
    let mut formatted = label(47, "", rect(300.0, 306.0, 210.0, 26.0), 12.0, false);
    formatted.rich_text = None;
    formatted.text_runs = vec![text("Formatted "), merge("TotalAmount")];
    formatted.data_format = Some(DataFormat {
        number: NumberFormat {
            flags: 0x080e,
            decimal_places: 2,
            symbol: "$".into(),
            decimal_separator: '.',
            thousands_separator: ',',
            ..Default::default()
        },
        font_height: 12,
        date: Default::default(),
        time: Default::default(),
        raw: Vec::new(),
    });
    layout.objects.objects.push(formatted);
    layout.objects.root = layout.objects.objects.iter().map(|o| o.id).collect();
    document
}

pub(super) fn add_grand_fields(schema: &mut om_data::host::CalcSchema) {
    use om_data::host::{FieldClass, SummaryDef, SummaryKind};
    for (id, name, source) in [(7, "TotalAmount", 3), (8, "TotalPage", 6)] {
        schema.add_field(
            5,
            FieldDef {
                class: FieldClass::Summary,
                summary: Some(SummaryDef::new(SummaryKind::Total, source)),
                ..FieldDef::data(id, name, ValueType::Number)
            },
        );
    }
    let cx = om_data::formula::Context::new(schema.names());
    let compiled = om_data::formula::compile(
        r#"GetValue ( ExecuteSQL ( "SELECT \"TotalPage\" FROM \"Rows\"" ; "" ; "" ) ; 1 )"#,
        &cx,
    )
    .unwrap();
    schema.add_field(
        5,
        FieldDef::calculation(
            9,
            "SqlTotalPage",
            ValueType::Number,
            om_data::formula::Formula {
                context: None,
                formatted: Some(compiled.tokens),
                polish: compiled.expr,
            },
            false,
        ),
    );
}

#[test]
fn title_grand_pdf_and_fake_print_share_complete_report_and_physical_page_context() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join("title-grand.pdf");
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$pdfError", "Get ( LastError )"),
        print,
        exit("$pdfError & \"|\" & Get ( LastError ) & \"|\" & Get ( RecordID ) & \"|\" & Get ( RecordNumber ) & \"|\" & Get ( PageNumber )"),
    ]);
    {
        let mut server = c.server.lock().unwrap();
        server.report_grands = true;
        let mut doc = title_grand_document();
        // A fixed label hides above a label set to slide up. No field
        // in the trailing grand summary can shrink (layout-model.md 5.8).
        let mut hidden = label(
            31,
            "Hidden rate",
            rect(12.0, 510.0, 200.0, 20.0),
            12.0,
            false,
        );
        hidden.flags |= 0x4;
        hidden.calcs.hide = Some(conditional_formula("1"));
        let mut signature = label(32, "Signature", rect(12.0, 540.0, 200.0, 20.0), 12.0, false);
        signature.flags |= om_layout::sliding::UP;
        let objects = &mut doc.layout.objects;
        objects.root.extend([hidden.id, signature.id]);
        objects.objects.extend([hidden, signature]);
        server.refresh_render = Some(doc);
    }
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    assert_eq!(c.result(), "0|0|9|3|");
    let saved = std::fs::read(&path).unwrap();
    let jobs = fake.jobs.lock().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].bytes, saved);
    assert!(!jobs[0].path.exists());
    let text = String::from_utf8_lossy(&saved);
    assert!(text_origins(&text, 4, "Hidden rate").is_empty());
    let signature = text_origins(&text, 4, "Signature");
    let total = text_origins(&text, 4, "Trailing total 5625");
    assert_eq!(signature.len(), 1);
    assert_eq!(signature[0].0, 3);
    assert!((total[0].2 - signature[0].2 - (540.0 - 368.0)).abs() < 0.01);
    assert!(text.contains("/Count 4"));
    assert!(text.contains("/MediaBox [0 0 612 792]"));
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    for expected in [
        "Title header / Row 07 - café / record 1",
        "Title footer / Row 05 - café / record 9",
        "Leading total 5625",
        "Trailing total 5625",
        "Grand record / Row 05 - café / record 9",
        "Grand page 4",
        "Page total 36",
        "SQL page total 36",
    ] {
        let glyphs: String = expected
            .chars()
            .map(|ch| format!("{:04X}", font.glyph_index(ch).unwrap().0))
            .collect();
        assert!(
            text.contains(&format!("<{glyphs}> Tj")),
            "Missing report text: {expected}"
        );
    }
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|e| e.ends_with(":write")));
    drop(jobs);
    // A fixed total can extend 2 pt past the trailing grand summary.
    // It stays on the last page and keeps its position in the part.
    let edge = |overhang: f64| {
        let mut report = title_grand_document();
        let total = report
            .layout
            .objects
            .objects
            .iter_mut()
            .find(|o| o.id == 24)
            .unwrap();
        total.bounds = Some(rect(12.0, 843.0 + overhang, 510.0, 17.0));
        report
    };
    c.server.lock().unwrap().refresh_render = Some(edge(2.0));
    c.session.s.file.rendered.clear();
    c.run();
    assert!(c.result().starts_with("0|0|"));
    let existing = std::fs::read(&path).unwrap();
    let moved = String::from_utf8_lossy(&existing);
    let total = |pdf: &str| {
        let positions = text_origins(pdf, 4, "Trailing total 5625");
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].0, 3);
        positions[0].2
    };
    assert_eq!(total(&text) - total(&moved), 845.0 - 368.0);
    assert_eq!(fake.jobs.lock().unwrap()[1].bytes, existing);

    // Unsupported part options preserve the file and never spool.
    let mut invalid = title_grand_document();
    invalid.layout.parts[4].flags = 1;
    c.server.lock().unwrap().refresh_render = Some(invalid);
    c.session.s.file.rendered.clear();
    c.run();
    assert!(c.result().starts_with("3|3|"));
    assert_eq!(std::fs::read(&path).unwrap(), existing);
    assert_eq!(fake.jobs.lock().unwrap().len(), 2);
}
#[test]
fn grouped_pdf_print_and_preview_pages_share_sorted_sub_summaries() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join("grouped-sub-summaries.pdf");
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut last_page = ScriptStep::new(16);
    last_page.value = 2;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$pdfError", "Get ( LastError )"),
        print,
        var("$printError", "Get ( LastError )"),
        last_page,
        exit("$pdfError & \"|\" & $printError & \"|\" & Get ( LastError ) & \"|\" & Get ( PageNumber ) & \"|\" & Get ( RecordID )"),
    ]);
    {
        let mut server = c.server.lock().unwrap();
        server.report_grands = true;
        server.report_groups = true;
        server.report_sort = vec![10];
        server.refresh_render = Some(grouped_document());
    }
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    let state = WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        mode: om_data::runtime::Mode::Preview,
        placement: Some(crate::desktop::placement(
            &egui::Context::default(),
            None,
            true,
            0.0,
            false,
            0.0,
        )),
        ..Default::default()
    };
    c.run_in(state.clone());
    // Preview's page count comes from the same grouped plan as the output.
    assert_eq!(c.result(), "0|0|0|3|9");
    assert_eq!(c.session.s.file.window.state.record, Some(9));
    let saved = std::fs::read(&path).unwrap();
    std::fs::write(output.join("grouped-sorted.pdf"), &saved).unwrap();
    let jobs = fake.jobs.lock().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].bytes, saved);
    drop(jobs);
    let text = String::from_utf8_lossy(&saved).into_owned();
    assert!(text.contains("/Count 3"));
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let shown = |pdf: &str, expected: &str| {
        let glyphs: String = expected
            .chars()
            .map(|ch| format!("{:04X}", font.glyph_index(ch).unwrap().0))
            .collect();
        pdf.contains(&format!("<{glyphs}> Tj"))
    };
    let shows = |expected: &str| shown(&text, expected);
    // Group totals (East 2250, North 2375, West 1000) differ from the grand
    // total 5625. North's heading would fit at the foot of page 1 but its
    // first record would not, so it opens page 2 with that record, as
    // FileMaker Pro 26 prints a group heading (#263); North closes on page 3. The group's
    // first/last record anchors other fields; summaries in calculations
    // and nested SQL keep the found set and the physical page.
    for expected in [
        "Leading East 2250 from Row 07 - café / record 1",
        "Trailing East 2250 to Row 09 - café / record 3",
        "Trailing page 1 group 3 sql 9",
        "Leading North 2375 from Row 04 - café / record 4",
        "Trailing North 2375 to Row 06 - café / record 7",
        "Trailing page 3 group 12 sql 27",
        "Leading West 1000 from Row 03 - café / record 8",
        "Trailing West 1000 to Row 05 - café / record 9",
        "Trailing page 3 group 6 sql 27",
        "Grand total 5625 page 3",
        "Formatted $5,625.00",
    ] {
        assert!(shows(expected), "Missing report text: {expected}");
    }
    assert!(shows("Leading page 2"), "North opens on page 2");

    // Unsorted by the break field, sub-summaries do not print.
    let reset = |c: &mut Client, sort: Vec<u64>| {
        c.server.lock().unwrap().report_sort = sort;
        *c.session.s.file.cache.borrow_mut() = Default::default();
    };
    reset(&mut c, Vec::new());
    c.run_in(state.clone());
    assert_eq!(c.result(), "0|0|0|3|9");
    let unsorted = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    assert!(unsorted.contains("/Count 3") && shown(&unsorted, "Grand total 5625 page 3"));
    assert!(
        !shown(&unsorted, "Leading page 1") && !shown(&unsorted, "Trailing page 3 group 6 sql 27")
    );
    // A break after a related sort key is refused: the previous PDF stays
    // and nothing is spooled.
    let existing = std::fs::read(&path).unwrap();
    reset(&mut c, vec![om_data::host::UNRESOLVED_SORT_FIELD, 10]);
    c.run_in(state.clone());
    assert!(c.result().starts_with("3|3|3|"), "{}", c.result());
    assert_eq!(std::fs::read(&path).unwrap(), existing);
    assert_eq!(fake.jobs.lock().unwrap().len(), 2);

    // The local sort and the related break share a field number. Neither
    // sub-summary should print, just as for the unsorted report.
    let mut related = grouped_document();
    for part in &mut related.layout.parts {
        if !part.break_field_key.is_empty() {
            part.break_field_key = vec![6, 5, 0, 1, 7, 1, 10];
        }
    }
    c.server.lock().unwrap().refresh_render = Some(related);
    c.session.s.file.rendered.clear();
    reset(&mut c, vec![10]);
    c.run_in(state.clone());
    assert_eq!(c.result(), "0|0|0|3|9");
    assert_eq!(std::fs::read(&path).unwrap(), existing);
    assert_eq!(fake.jobs.lock().unwrap()[2].bytes, existing);

    // An unresolved key might be the related break itself.
    reset(&mut c, vec![om_data::host::UNRESOLVED_SORT_FIELD]);
    c.run_in(state);
    assert!(c.result().starts_with("3|3|3|"), "{}", c.result());
    assert_eq!(std::fs::read(&path).unwrap(), existing);
    assert_eq!(fake.jobs.lock().unwrap().len(), 3);
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|e| e.ends_with(":write") || e.contains(":found:")));
}

/// A report row's synthetic Street, Suite (empty for even ids) and Notes
/// (`id % 4` lines, none for multiples of 4).
pub(super) fn address(id: i64) -> (String, String, String) {
    let notes: Vec<String> = (1..=id % 4)
        .map(|line| format!("Note {line} of {id}"))
        .collect();
    (
        format!("{id} Synthetic Way"),
        if id % 2 == 0 {
            String::new()
        } else {
            format!("Suite {id}")
        },
        notes.join("\r"),
    )
}

/// An address block that closes up, grouped by Region (field 10). Header
/// (0-40) with the page number, leading sub-summary (40-70), body (70-210)
/// and footer (210-250). In the body, Name (1), Street (11), Suite (12) and
/// Notes (13) slide up on the objects directly above them and resize the
/// part; a fixed label to their right holds the blue patch below it, which
/// slides on the objects directly above it; a separator line slides on all
/// objects above it and resizes the body.
pub(super) fn sliding_document() -> RenderLayout {
    use om_layout::sliding::{DIRECTLY_ABOVE, RESIZE_PART, UP};
    let mut document = document();
    let layout = &mut document.layout;
    let region = vec![0x06, 0x05, 0x00, 0x01, 0x05, 0x01, 10];
    layout.parts = [
        (1, 0.0, 40.0),
        (3, 40.0, 30.0),
        (4, 70.0, 140.0),
        (7, 210.0, 40.0),
    ]
    .into_iter()
    .map(|(part_type, top, height)| Part {
        part_type,
        top,
        height,
        break_field_key: if part_type == 3 {
            region.clone()
        } else {
            Vec::new()
        },
        ..Default::default()
    })
    .collect();
    use om_layout::TextRun::{Literal, MergeField};
    let merged = |id, top, runs: Vec<om_layout::TextRun>| {
        let mut object = label(id, "", rect(12.0, top, 400.0, 24.0), 12.0, false);
        object.text_runs = runs;
        object
    };
    let column = UP | RESIZE_PART | DIRECTLY_ABOVE;
    let slide = |mut object: LayoutObject, flags| {
        object.flags |= flags;
        object
    };
    let mut objects = vec![
        merged(
            50,
            8.0,
            vec![Literal("Sliding / page ".into()), MergeField("Page".into())],
        ),
        merged(
            51,
            44.0,
            vec![Literal("Region ".into()), MergeField("Region".into())],
        ),
        slide(field(52, 1, rect(12.0, 76.0, 300.0, 18.0)), column),
        slide(field(53, 11, rect(12.0, 96.0, 300.0, 18.0)), column),
        slide(field(54, 12, rect(12.0, 116.0, 300.0, 18.0)), column),
        slide(field(55, 13, rect(12.0, 136.0, 300.0, 48.0)), column),
        label(56, "Fixed", rect(330.0, 76.0, 150.0, 18.0), 12.0, false),
        slide(
            LayoutObject {
                id: 57,
                object_type: 5,
                bounds: Some(rect(330.0, 98.0, 24.0, 16.0)),
                style: Some(style(12.0, false, Some(BLUE))),
                ..Default::default()
            },
            UP | DIRECTLY_ABOVE,
        ),
        slide(
            LayoutObject {
                id: 58,
                object_type: 4,
                bounds: Some(rect(12.0, 194.0, 500.0, 0.0)),
                ..Default::default()
            },
            UP | RESIZE_PART,
        ),
        label(
            59,
            "Sliding footer",
            rect(12.0, 216.0, 300.0, 24.0),
            12.0,
            false,
        ),
    ];
    // A smaller font in Notes changes this row's height and shifts
    // every following record on the same page.
    let notes = objects.iter_mut().find(|o| o.id == 55).unwrap();
    notes.calcs.conditions.push(om_layout::ConditionalFormat {
        formula: Some(conditional_formula("Get ( RecordID ) = 9")),
        condition: om_layout::CfCondition {
            flags: 0x11,
            style: Some(style(10.0, false, None)),
            ..Default::default()
        },
        kind: None,
    });
    for object in &mut objects {
        object.flags |= 0x3000_0000;
    }
    layout.objects = ObjectStore {
        root: objects.iter().map(|o| o.id).collect(),
        objects,
        ..Default::default()
    };
    document
}
const BLUE: Color = Color {
    red: 0.2,
    green: 0.4,
    blue: 0.8,
    alpha: 1.0,
};

/// How far below its text box's top a 12-point Inter line's first
/// baseline sits (the ascent, rounded to a whole point), and its line
/// height: the sliding fixture's fields are 18 high (Notes 48), with
/// 2-point gaps between them.
pub(super) fn sliding_metrics() -> (f64, f64) {
    let metrics = sliding_metrics_at(12.0);
    assert!(metrics.1 > 14.4 && metrics.1 < 18.0);
    metrics
}

fn sliding_metrics_at(size: f64) -> (f64, f64) {
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let unit = size / f64::from(font.units_per_em());
    let ascent = f64::from(font.ascender()) * unit;
    let line = ascent - f64::from(font.descender()) * unit;
    (ascent.round(), line)
}

/// How far a sliding fixture row's Notes rose plus shrank: its separator
/// rises and its body shrinks by that.
pub(super) fn sliding_lift(id: i64) -> f64 {
    let line = sliding_metrics().1;
    let shrink = 18.0 - line;
    let suite = if id % 2 == 0 {
        2.0 * shrink + 18.0
    } else {
        3.0 * shrink
    };
    let note_line = if id == 9 {
        sliding_metrics_at(10.0).1
    } else {
        line
    };
    suite + 48.0 - (id % 4) as f64 * note_line
}

/// Where each line showing `expected` starts, (x, y) in PDF user space, by
/// page: every page's content stream precedes the fonts and images.
pub(super) fn text_origins(pdf: &str, pages: usize, expected: &str) -> Vec<(usize, f64, f64)> {
    let needle = shown_text(expected);
    let mut origins = Vec::new();
    for (page, content) in pdf.split("endstream").take(pages).enumerate() {
        for (at, _) in content.match_indices(&needle) {
            let matrix = content[..at].trim_end().lines().last().unwrap();
            let numbers: Vec<f64> = matrix
                .split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect();
            assert!(matrix.ends_with("Tm") && numbers.len() == 6, "{matrix}");
            origins.push((page, numbers[4], numbers[5]));
        }
    }
    origins
}

/// The operator showing `expected` in Inter.
fn shown_text(expected: &str) -> String {
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let glyphs: String = expected
        .chars()
        .map(|ch| format!("{:04X}", font.glyph_index(ch).unwrap().0))
        .collect();
    format!("<{glyphs}> Tj")
}

/// The matrix of the last `cm` before the first line showing `expected`:
/// a turned object's text layer turn.
fn text_turn(pdf: &str, expected: &str) -> [f64; 6] {
    let at = pdf.find(&shown_text(expected)).unwrap();
    let matrix = pdf[..at]
        .lines()
        .rev()
        .find(|line| line.ends_with(" cm"))
        .unwrap();
    let numbers: Vec<f64> = matrix
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    numbers.try_into().unwrap()
}

#[test]
fn report_cells_keep_the_starting_repetition_and_blank_slots() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("cells.pdf");
    let mut report = document();
    let mut row = field(3, 14, rect(12.0, 86.0, 490.0, 26.0));
    row.flags |= om_layout::sliding::UP;
    let across = row.field_obj.as_mut().unwrap();
    across.num_of_reps = -7;
    across.field_spec.as_mut().unwrap().repetition = 2;
    report.layout.objects.objects[2] = row;
    let mut column = field(4, 14, rect(12.0, 112.0, 100.0, 36.0));
    column.field_obj.as_mut().unwrap().num_of_reps = 2;
    report.layout.objects.objects[3] = column;
    let mut follower = field(5, 1, rect(160.0, 112.0, 200.0, 26.0));
    follower.flags |= om_layout::sliding::UP;
    report.layout.objects.objects[4] = follower;
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$saved", "Get ( LastError )"),
        print,
        exit(r#"$saved & "|" & Get ( LastError )"#),
    ]);
    c.server.lock().unwrap().refresh_render = Some(report.clone());
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    c.run();
    assert_eq!(c.result(), "0|0");
    let saved = std::fs::read(&path).unwrap();
    assert!(fake.jobs.lock().unwrap()[0].bytes == saved);
    let pdf = String::from_utf8_lossy(&saved);
    let positions = |label| text_origins(&pdf, 3, label);
    let oak = positions("Oak");
    assert_eq!(oak.len(), 18);
    let (_, x, y) = oak[0];
    assert_eq!(positions("Elm")[0], (0, x + 140.0, y));
    assert_eq!(positions("Ash")[0], (0, x + 420.0, y));
    let (_, left, top) = positions("Skip")[0];
    assert_eq!(oak[1], (0, left, top - 18.0));
    // Only the sliding follower rises into the space the row gave up.
    let after = positions("Row 07 - café")[0].2;
    assert!(top < after && after < y);

    let original = report.clone();
    // With the same upper row, a lower row overlapping it by one
    // point should end up one point above the touching follower.
    let objects = &mut report.layout.objects;
    objects.objects.retain(|o| !(5..=8).contains(&o.id));
    objects.root.retain(|id| !(5..=8).contains(id));
    objects.objects[2].flags |= om_layout::sliding::RESIZE_PART;
    let mut lower = field(4, 14, rect(12.0, 111.0, 490.0, 26.0));
    lower.flags |= om_layout::sliding::UP | om_layout::sliding::RESIZE_PART;
    lower.field_obj.as_mut().unwrap().num_of_reps = -7;
    objects.objects[3] = lower;
    c.server.lock().unwrap().refresh_render = Some(report.clone());
    c.session.s.file.rendered.clear();
    c.run();
    assert_eq!(c.result(), "0|0");
    let pair = std::fs::read(&path).unwrap();
    assert!(fake.jobs.lock().unwrap()[1].bytes == pair);
    let lower_y = |bytes: &[u8]| text_origins(&String::from_utf8_lossy(bytes), 1, "Skip")[0].2;
    assert!((lower_y(&pair) - after - 1.0).abs() < 0.01);

    // A fixed lower row keeps both its position and the full body
    // height, even when there is room below it for the body to shrink.
    let mut fixed = report.clone();
    fixed.layout.objects.objects[3].flags &=
        !(om_layout::sliding::UP | om_layout::sliding::RESIZE_PART);
    c.server.lock().unwrap().refresh_render = Some(fixed);
    c.session.s.file.rendered.clear();
    c.run();
    assert_eq!(c.result(), "0|0");
    let fixed_pdf = std::fs::read(&path).unwrap();
    assert!(fake.jobs.lock().unwrap()[2].bytes == fixed_pdf);
    let rows = text_origins(&String::from_utf8_lossy(&fixed_pdf), 1, "Skip");
    assert_eq!(rows[0].2, y - 25.0);
    assert_eq!(rows[0].2 - rows[1].2, report.layout.parts[1].height);

    // Repetitions 5 and 6 are empty. The lower row may reach the
    // original top of the upper row, but cannot pass it.
    for object in &mut report.layout.objects.objects[2..4] {
        object.field_obj.as_mut().unwrap().num_of_reps = -2;
    }
    report.layout.objects.objects[2]
        .field_obj
        .as_mut()
        .unwrap()
        .field_spec
        .as_mut()
        .unwrap()
        .repetition = 5;
    c.server.lock().unwrap().refresh_render = Some(report.clone());
    c.session.s.file.rendered.clear();
    c.run();
    assert_eq!(c.result(), "0|0");
    let previous = std::fs::read(&path).unwrap();
    assert_eq!(lower_y(&previous), y);

    // A fixed label beside the shared edge could hold back the
    // lower row. A deeper overlap is also outside the measured case.
    let mut beside = report.clone();
    let objects = &mut beside.layout.objects;
    objects.root.push(5);
    objects
        .objects
        .push(label(5, "Day", rect(504.0, 86.0, 26.0, 26.0), 9.0, false));
    report.layout.objects.objects[3]
        .bounds
        .as_mut()
        .unwrap()
        .top -= 1.0;
    for unsupported in [beside, report] {
        c.server.lock().unwrap().refresh_render = Some(unsupported);
        c.session.s.file.rendered.clear();
        c.run();
        assert_eq!(c.result(), "3|3");
        assert_eq!(std::fs::read(&path).unwrap(), previous);
        assert_eq!(fake.jobs.lock().unwrap().len(), 4);
    }

    // Repetition 4 occupies the third cell. Its larger text sets the
    // whole row's height, but only that cell takes the yellow fill.
    // Leave room below the row for the part to shrink too.
    let mut report = original;
    let objects = &mut report.layout.objects;
    objects.objects.retain(|o| ![6, 7, 8].contains(&o.id));
    objects.root.retain(|o| ![6, 7, 8].contains(o));
    let row = &mut objects.objects[2];
    row.flags |= om_layout::sliding::RESIZE_PART;
    row.calcs.conditions.push(om_layout::ConditionalFormat {
        formula: Some(conditional_formula(
            r#"Self = "Elm" and Get ( CalculationRepetitionNumber ) = 4
                and Rows::Cells = "Elm" and not IsEmpty ( Rows::Text )"#,
        )),
        condition: om_layout::CfCondition {
            flags: 0x15,
            style: Some(style(16.0, false, Some(CONDITION_FILL))),
            ..Default::default()
        },
        kind: None,
    });
    // A fixed field displaying just repetition 4 sees the same inputs.
    let mut single = field(30, 14, rect(380.0, 112.0, 100.0, 26.0));
    single
        .field_obj
        .as_mut()
        .unwrap()
        .field_spec
        .as_mut()
        .unwrap()
        .repetition = 4;
    single.calcs.conditions.clone_from(&row.calcs.conditions);
    objects.root.push(single.id);
    objects.objects.push(single);
    c.server.lock().unwrap().refresh_render = Some(report.clone());
    c.session.s.file.rendered.clear();
    c.run();
    assert_eq!(c.result(), "0|0");
    let formatted = std::fs::read(&path).unwrap();
    assert!(fake.jobs.lock().unwrap()[4].bytes == formatted);
    let output = String::from_utf8_lossy(&formatted);
    assert!(text_origins(&output, 3, "Row 07 - café")[0].2 < after);
    // The vertical column also prints Oak between the two rows.
    let rows = text_origins(&output, 1, "Oak");
    assert!(rows[0].2 - rows[2].2 < 140.0);
    let page = raster(&formatted, 0);
    let (_, single_x, single_y) = text_origins(&output, 1, "Elm")[1];
    assert!(single_x > x + 350.0);
    assert!(page.get_pixel(single_x as u32 + 80, page.height() - single_y as u32 - 4)[2] < 100);
    for cell in 0..7 {
        let pixel = page.get_pixel(x as u32 + cell * 70 + 60, page.height() - y as u32 - 4);
        assert_eq!(pixel[2] < 100, cell == 2);
    }

    // Even a fixed row must not silently use a fallback format.
    let row = &mut report.layout.objects.objects[2];
    row.flags &= !(om_layout::sliding::UP | om_layout::sliding::RESIZE_PART);
    row.calcs.conditions[0].formula = Some(conditional_formula("Get ( TriggerKeystroke )"));
    c.server.lock().unwrap().refresh_render = Some(report);
    c.session.s.file.rendered.clear();
    c.run();
    assert_eq!(c.result(), "3|3");
    assert_eq!(std::fs::read(&path).unwrap(), formatted);
    assert_eq!(fake.jobs.lock().unwrap().len(), 5);

    // #1388: a field decides Hide object when once, in its first displayed
    // repetition (layout-model.md 5.4). A row, a single cell and a stack
    // each start at repetition 2 ("Oak"); the upper conditions are false
    // there and the lower ones true. A subscript reads its repetition
    // wherever it is. Rows::Setting is a non-repeating global, as in
    // FileMaker's third trial.
    let mut jobs = 5;
    for (upper, lower) in [
        (
            "Get ( CalculationRepetitionNumber ) = 0",
            "Get ( CalculationRepetitionNumber ) = 2",
        ),
        (r#"Rows::Cells = "Skip""#, r#"Rows::Cells = "Oak""#),
        (r#"Rows::Cells[1] = "Oak""#, r#"Rows::Cells[2] = "Oak""#),
        ("IsEmpty ( Rows::Setting )", "not IsEmpty ( Rows::Setting )"),
    ] {
        let mut hiding = document();
        let objects = &mut hiding.layout.objects.objects;
        objects.truncate(2);
        for (id, left, top, reps, source) in [
            (3, 12.0, 86.0, -7, upper),
            (4, 12.0, 112.0, -7, lower),
            (5, 12.0, 140.0, 1, upper),
            (6, 120.0, 140.0, 1, lower),
            (7, 230.0, 140.0, 2, upper),
            (8, 340.0, 140.0, 2, lower),
        ] {
            let width = if reps < 0 { 490.0 } else { 100.0 };
            let mut cells = field(id, 14, rect(left, top, width, 26.0 * reps.max(1) as f64));
            cells.style = Some(style(12.0, false, Some(CONDITION_FILL)));
            let shown = cells.field_obj.as_mut().unwrap();
            shown.num_of_reps = reps;
            shown.field_spec.as_mut().unwrap().repetition = 2;
            cells.flags |= 0x4;
            cells.calcs.hide = Some(conditional_formula(source));
            objects.push(cells);
        }
        hiding.layout.objects.root = objects.iter().map(|o| o.id).collect();
        // A hidden field leaves nothing on the page, not even its fill.
        let mut shown = hiding.clone();
        let objects = &mut shown.layout.objects;
        objects.objects.retain(|o| o.id < 3 || o.id % 2 == 1);
        objects.root.retain(|id| *id < 3 || id % 2 == 1);
        for object in &mut objects.objects {
            object.flags &= !0x4;
            object.calcs.hide = None;
        }
        let mut printed = Vec::new();
        for report in [hiding, shown] {
            c.server.lock().unwrap().refresh_render = Some(report);
            c.session.s.file.rendered.clear();
            c.run();
            assert_eq!(c.result(), "0|0", "{upper}");
            let saved = std::fs::read(&path).unwrap();
            assert!(fake.jobs.lock().unwrap()[jobs].bytes == saved);
            jobs += 1;
            printed.push(saved);
        }
        let output = String::from_utf8_lossy(&printed[1]);
        assert_eq!(text_origins(&output, 3, "Oak").len(), 27, "{upper}");
        assert!(printed[0] == printed[1], "{upper}");
    }
}

#[test]
fn sliding_address_blocks_close_up_and_resize_parts_in_pdf_print_and_preview_pages() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join("sliding.pdf");
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut last_page = ScriptStep::new(16);
    last_page.value = 2;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$pdfError", "Get ( LastError )"),
        print,
        var("$printError", "Get ( LastError )"),
        last_page,
        exit("$pdfError & \"|\" & $printError & \"|\" & Get ( LastError ) & \"|\" & Get ( PageNumber ) & \"|\" & Get ( RecordID )"),
    ]);
    {
        let mut server = c.server.lock().unwrap();
        server.report_groups = true;
        server.report_slides = true;
        server.report_sort = vec![10];
        server.refresh_render = Some(sliding_document());
    }
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    let state = WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        mode: om_data::runtime::Mode::Preview,
        placement: Some(crate::desktop::placement(
            &egui::Context::default(),
            None,
            true,
            0.0,
            false,
            0.0,
        )),
        ..Default::default()
    };
    c.run_in(state.clone());
    // Preview's page movement counts the same two measured pages.
    assert_eq!(c.result(), "0|0|0|2|9");
    assert_eq!(c.session.s.file.window.state.record, Some(9));
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(fake.jobs.lock().unwrap()[0].bytes, saved);
    let text = String::from_utf8_lossy(&saved).into_owned();
    assert!(text.contains("/Count 2"));

    let (ascent, line) = sliding_metrics();
    let lift = sliding_lift;
    let body = |id: i64| 140.0 - lift(id);
    // Fixed bodies would need three pages; measured ones fit two, and
    // record 6 (North continues) opens page 2.
    let fixed = om_layout::pagination::paginate(
        &sliding_document().layout,
        9,
        om_layout::pagination::PageSize::default(),
        &[om_layout::pagination::BreakGroups {
            field: om_layout::BreakField {
                occurrence: 5,
                field: 10,
            },
            depth: 0,
            groups: vec![0, 0, 0, 1, 1, 1, 1, 2, 2],
        }],
    )
    .unwrap();
    assert_eq!(fixed.pages.len(), 3);
    // US Letter's printer margins, a 40-point header and footer.
    let margins = om_layout::paper::PaperSettings::default().printer_margins();
    let (first, footer) = (margins.top + 40.0, 792.0 - margins.bottom - 40.0);
    let mut tops = Vec::new();
    let mut top = first;
    for (id, opens) in [
        (7, true),
        (2, false),
        (9, false),
        (4, true),
        (8, false),
        (1, false),
    ] {
        top += if opens { 30.0 } else { 0.0 };
        tops.push((0, id, top));
        top += body(id);
    }
    assert!(top <= footer && top + body(6) > footer, "{top}");
    tops.push((1, 6, first));
    tops.push((1, 3, first + body(6) + 30.0));
    tops.push((1, 5, first + body(6) + 30.0 + body(3)));
    let y = |top: f64| 792.0 - (top + ascent);
    let near = |a: f64, b: f64| (a - b).abs() < 0.01;
    for &(page, id, top) in &tops {
        let name = format!("Row {id:02} - café");
        let origins = text_origins(&text, 2, &name);
        assert_eq!(origins.len(), 1, "{name}");
        let (on, x, at) = origins[0];
        assert!(
            on == page && near(x, margins.left + 12.0) && near(at, y(top + 6.0)),
            "{name}: {origins:?}, top {top}"
        );
        // Street follows Name's shrink; an empty Suite collapses, keeping
        // the 2-point gaps around it; Notes follows.
        let street = text_origins(&text, 2, &format!("{id} Synthetic Way"))[0];
        assert!(
            near(street.2, y(top + 6.0 + line + 2.0)),
            "{id}: {street:?}"
        );
        let notes_top = if id % 2 == 0 {
            assert!(text_origins(&text, 2, &format!("Suite {id}")).is_empty());
            top + 6.0 + 2.0 * line + 6.0
        } else {
            let suite = text_origins(&text, 2, &format!("Suite {id}"))[0];
            assert!(
                near(suite.2, y(top + 6.0 + 2.0 * line + 4.0)),
                "{id}: {suite:?}"
            );
            top + 6.0 + 3.0 * line + 6.0
        };
        let (note_ascent, note_line) = if id == 9 {
            sliding_metrics_at(10.0)
        } else {
            (ascent, line)
        };
        for n in 1..=id % 4 {
            let note = text_origins(&text, 2, &format!("Note {n} of {id}"))[0];
            let baseline = notes_top + (n - 1) as f64 * note_line + note_ascent;
            assert!(near(note.2, 792.0 - baseline), "{id} note {n}: {note:?}");
        }
    }
    // Headers keep the physical page; a group opens only where it starts.
    for (page, expected) in [(0, "Sliding / page 1"), (1, "Sliding / page 2")] {
        assert_eq!(text_origins(&text, 2, expected)[0].0, page);
    }
    let regions: Vec<_> = ["Region East", "Region North", "Region West"]
        .iter()
        .map(|r| text_origins(&text, 2, r)[0].0)
        .collect();
    assert_eq!(regions, [0, 0, 1]);
    // The footer label is a text object: its text is 1 point inside it.
    assert!(text_origins(&text, 2, "Sliding footer")
        .iter()
        .all(|&(_, _, at)| near(at, y(footer + 6.0 + 1.0))));

    // Pixels: the blue patch stays below the fixed label in every body; the
    // separator line rises with Notes, keeping its 10-point gap.
    for page in 0..2 {
        let raster = raster(&saved, page);
        raster
            .save(output.join(format!("sliding-hayro-page-{}.png", page + 1)))
            .unwrap();
        for &(_, id, top) in tops.iter().filter(|t| t.0 == page) {
            let blue = raster.get_pixel((margins.left + 342.0) as u32, (top + 36.0) as u32);
            assert!(
                blue[2] > 180 && blue[0] < 80,
                "page {} patch of {id}: {blue:?}",
                page + 1
            );
            let rule = top + 124.0 - lift(id);
            let dark =
                (rule as u32 - 1..=rule as u32 + 1).any(|row| raster.get_pixel(356, row)[0] < 200);
            assert!(dark, "page {} rule of {id} at {rule}", page + 1);
            let clear = raster.get_pixel(356, (rule - 6.0) as u32);
            assert!(clear[0] > 200, "page {} above rule of {id}", page + 1);
        }
    }

    // A shrinking field cannot rely on a selector the measurement host
    // cannot answer, `Self` of a calculated field (Stamped), ExecuteSQL or
    // a variable: their answers on the checking host need not be what
    // prints. Output keeps the PDF and the one recorded job intact; page
    // movement in Preview, which checks no rules beforehand, keeps its own
    // behavior.
    for (key, rule) in [
        (13, "Get ( TriggerKeystroke )"),
        (16, r#"Self = "by:Run""#),
        (
            13,
            r#"GetValue ( ExecuteSQL ( "SELECT \"Stamped\" FROM \"Rows\"" ; "" ; "" ) ; 1 ) = "by:Run""#,
        ),
        (13, "$$remember = Get ( RecordID )"),
    ] {
        let mut unknown = sliding_document();
        let notes = (unknown.layout.objects.objects.iter_mut())
            .find(|o| o.id == 55)
            .unwrap();
        let field = notes.field_obj.as_mut().unwrap();
        field.field_spec.as_mut().unwrap().field_key = key;
        notes.calcs.conditions[0].formula = Some(conditional_formula(rule));
        {
            let mut server = c.server.lock().unwrap();
            server.refresh_render = Some(unknown);
            server.report_variables = true;
        }
        c.session.s.file.schema = None;
        c.session.s.file.rendered.clear();
        c.run_in(state.clone());
        assert!(c.result().starts_with("3|3|"), "{rule}: {}", c.result());
        assert!(
            crate::scripting::host::last_failure()
                .as_deref()
                .is_some_and(|f| f.contains("conditional format reads what")),
            "{rule}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), saved, "{rule}");
        assert_eq!(fake.jobs.lock().unwrap().len(), 1, "{rule}");
    }
    c.server.lock().unwrap().report_variables = false;
    c.session.s.file.schema = None;

    // Unsupported sliding refuses atomically: the PDF stays, nothing spools.
    let mut left = sliding_document();
    left.layout.objects.objects[2].flags |= om_layout::sliding::LEFT;
    c.server.lock().unwrap().refresh_render = Some(left);
    c.session.s.file.rendered.clear();
    c.run_in(state.clone());
    assert!(c.result().starts_with("3|3|3|"), "{}", c.result());
    assert!(crate::scripting::host::last_failure()
        .as_deref()
        .is_some_and(|f| f.contains("slide left and up in one part")));
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert_eq!(fake.jobs.lock().unwrap().len(), 1);
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|e| e.ends_with(":write") || e.contains(":found:")));

    // The measurement reads the step's script answers
    // ([#1366](https://github.com/OpenMaker-Dev/openmaker/issues/1366)):
    // "Launch" performs "Report" with the parameter "Private", and Notes
    // shrinks to the same 10-point lines on record 9 only when the rule
    // also asks for both. Page movement in Preview has no script answers,
    // so this run only saves and prints.
    let mut named = sliding_document();
    let notes = (named.layout.objects.objects.iter_mut())
        .find(|o| o.id == 55)
        .unwrap();
    notes.calcs.conditions[0].formula = Some(conditional_formula(
        r#"Get ( ScriptName ) = "Report" and Get ( ScriptParameter ) = "Private"
            and Get ( RecordID ) = 9"#,
    ));
    let measured = output.join("sliding-named.pdf");
    let mut perform = ScriptStep::new(1);
    perform.set_script_key(StoredKey::from_id(2));
    perform.set_calculation(0, Some(&calc(r#""Private""#)));
    let mut launch = script(vec![perform, exit("Get ( ScriptResult )")]);
    (launch.id, launch.name) = (3, "Launch".into());
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut report = script(vec![
        pdf(&crate::scripting::files::file_line(&measured), false),
        var("$pdfError", "Get ( LastError )"),
        print,
        exit(r#"$pdfError & "|" & Get ( LastError )"#),
    ]);
    (report.id, report.name) = (2, "Report".into());
    {
        let mut server = c.server.lock().unwrap();
        let scripts = server.scripts.get_mut("Root.fmp12").unwrap();
        scripts.extend([report, launch]);
        server.refresh_render = Some(named);
    }
    c.session.s.file.rendered.clear();
    c.start_in(state, Start::Script { id: 3 });
    assert_eq!(
        c.result(),
        "0|0",
        "{:?}",
        crate::scripting::host::last_failure()
    );
    assert!(std::fs::read(&measured).unwrap() == saved);
    assert!(fake.jobs.lock().unwrap()[1].bytes == saved);
}

/// Sliding left closes up a line, as Claris describes it: a field set to
/// slide left narrows to the width its text needs, and an object set to
/// slide left moves by the least its nearest objects on its left moved and
/// narrowed, keeping the gaps between them; an object that does not slide
/// holds. What is unmeasured refuses: sliding left in a header, a part
/// where objects slide both left and up, and a field of several lines.
#[test]
fn sliding_left_closes_up_a_line_of_fields() {
    use om_layout::sliding::{LEFT, UP};
    let paper = om_layout::pagination::PageSize::default();
    let slide = |mut object: LayoutObject, flags| {
        object.flags |= 0x3000_0000 | flags;
        object
    };
    let layout = |objects: Vec<LayoutObject>, part_type| Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type,
            height: 60.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: objects.iter().map(|o| o.id).collect(),
            objects,
            ..Default::default()
        },
        ..Default::default()
    };
    let line = |first_flags| {
        vec![
            slide(field(1, 1, rect(10.0, 10.0, 100.0, 18.0)), first_flags),
            slide(field(2, 11, rect(115.0, 10.0, 100.0, 18.0)), LEFT),
            slide(
                label(3, "!", rect(220.0, 10.0, 20.0, 18.0), 12.0, false),
                LEFT,
            ),
        ]
    };
    let render = |layout: &Layout, first: &str| {
        let first = first.to_owned();
        crate::report::render_pdf(layout, 1, paper.clone(), &[], move |o, _| {
            Ok(match o.id {
                1 => first.clone(),
                2 => "Lovelace".into(),
                _ => o.text.clone().unwrap_or_default(),
            })
        })
        .map(|report| String::from_utf8_lossy(&report.bytes).into_owned())
        .map_err(|e| e.message)
    };
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let width = |text: &str| {
        text.chars()
            .map(|ch| {
                let glyph = font.glyph_index(ch).unwrap();
                f64::from(font.glyph_hor_advance(glyph).unwrap()) * 12.0
                    / f64::from(font.units_per_em())
            })
            .sum::<f64>()
    };
    let pdf = render(&layout(line(LEFT), 4), "Ada").unwrap();
    let x = |text: &str| text_origins(&pdf, 1, text)[0].1;
    // First narrows to "Ada"; Last keeps its 5-point gap after it and
    // narrows to "Lovelace"; the label keeps its 5-point gap after Last
    // (its text 1 point into its frame).
    assert!((x("Lovelace") - x("Ada") - (width("Ada") + 5.0)).abs() < 0.05);
    assert!(
        (x("!") - x("Lovelace") - (width("Lovelace") + 5.0 + 1.0)).abs() < 0.05,
        "{} {}",
        x("!"),
        x("Lovelace")
    );
    // A first field that does not slide holds the line where it is placed.
    let held = render(&layout(line(0), 4), "Ada").unwrap();
    let held_x = |text: &str| text_origins(&held, 1, text)[0].1;
    assert!((held_x("Lovelace") - held_x("Ada") - 105.0).abs() < 0.05);
    // Refused: a header (Claris says only that it never slides up), a part
    // that slides both ways, and a field of more than one line.
    let mut headed = layout(line(LEFT), 1);
    headed.parts.push(Part {
        part_type: 4,
        top: 60.0,
        height: 20.0,
        ..Default::default()
    });
    let header = render(&headed, "Ada").unwrap_err();
    assert!(header.contains("header, footer or title part"), "{header}");
    assert!(render(&layout(line(LEFT | UP), 4), "Ada")
        .unwrap_err()
        .contains("slide left and up in one part"));
    assert!(render(&layout(line(LEFT), 4), "Ada\rKing")
        .unwrap_err()
        .contains("more than one line"));
    // So does one whose one line is wider than the field (it would wrap),
    // whatever its text's colour.
    assert!(render(&layout(line(LEFT), 4), &"Ada King ".repeat(6))
        .unwrap_err()
        .contains("more than one line"));
}

#[test]
fn sliding_left_keeps_centered_italic_ink_inside_the_field() {
    use crate::report::{prepare_page, ContentContext, Pictures, ReportFace};
    let mut italic = field(1, 1, rect(10.0, 10.0, 100.0, 120.0));
    italic.flags |= om_layout::sliding::LEFT;
    let mut text_style = style(96.0, false, None);
    text_style.local_styles.as_mut().unwrap().components[0]
        .properties
        .extend([
            Property {
                id: 64,
                string: Some("Arial".into()),
                ..Default::default()
            },
            Property {
                id: 67,
                int: Some(2), // Italic
                ..Default::default()
            },
            Property {
                id: 74,
                int: Some(2), // Centered
                ..Default::default()
            },
        ]);
    italic.style = Some(text_style);
    let mut layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 140.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1],
            objects: vec![italic],
            ..Default::default()
        },
        ..Default::default()
    };
    let mut content = |_: &LayoutObject, _: ContentContext| Ok("f".into());
    let paper = om_layout::pagination::PageSize::default();
    let plan = crate::report::plan_report(&layout, 1, paper, &[], &mut content).unwrap();
    let pictures = Pictures::default();
    let page = prepare_page(&layout, &plan, 0, &pictures, &mut content).unwrap();
    let object = page
        .parts
        .iter()
        .flat_map(|part| &part.objects)
        .next()
        .unwrap();
    let [line] = object.text.as_slice() else {
        panic!("expected one line of text");
    };
    assert_eq!(line.face, ReportFace::SansItalic);
    assert_eq!(line.size, 96.0);
    let face = line.face.face();
    let ink = face
        .glyph_bounding_box(face.glyph_index('f').unwrap())
        .unwrap();
    let right_ink = line.x + f64::from(ink.x_max) * line.size / f64::from(face.units_per_em());
    assert!(object.bounds.width() < 100.0);
    assert!(right_ink <= object.bounds.right);
    assert!(line.clip.is_none());

    // Right alignment pins the advance at the right inset, so extra width
    // cannot make room for the same glyph's right overhang.
    layout.objects.objects[0]
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .last_mut()
        .unwrap()
        .int = Some(3);
    let error = prepare_page(&layout, &plan, 0, &pictures, &mut content).unwrap_err();
    assert_eq!(error.code, 3);
    assert!(error
        .message
        .contains("aligned text whose ink does not fit"));
}

#[test]
fn sliding_refuses_unsupported_options_overlaps_and_cut_off_objects() {
    let paper = om_layout::pagination::PageSize::default();
    let refuse = |layout: &Layout| {
        crate::report::render_pdf(layout, 2, paper.clone(), &[], |o, _| {
            Ok(o.text.clone().unwrap_or_default())
        })
        .unwrap_err()
        .message
    };
    let mut ungrouped = sliding_document().layout;
    // A navigation part does not print.
    ungrouped.parts[1].part_type = 12;
    // The plain text source cannot tell which formats apply.
    assert!(refuse(&ungrouped).contains("conditional formatting was not evaluated"));
    find(&mut ungrouped, 55).calcs.conditions.clear();
    let with = |change: &dyn Fn(&mut Layout)| {
        let mut layout = ungrouped.clone();
        change(&mut layout);
        layout
    };
    fn find(layout: &mut Layout, id: u64) -> &mut LayoutObject {
        layout
            .objects
            .objects
            .iter_mut()
            .find(|o| o.id == id)
            .unwrap()
    }
    // Empty fields collapse and the body shrinks; the rule would rise 102
    // points with Notes but stops at the fixed patch above it (part-relative
    // 44), so the body is 140 - (124 - 44) high.
    let plan = crate::report::render_pdf(&ungrouped, 2, paper.clone(), &[], |o, _| {
        Ok(o.text.clone().unwrap_or_default())
    })
    .unwrap()
    .plan;
    assert_eq!(plan.pages[0][1].height, 60.0);
    assert_eq!(plan.pages[0][2].top, plan.pages[0][1].top + 60.0);
    // The rule follows the lower edge of the caption and field together
    // (layout-model.md 5.8). The empty field leaves the 12 pt caption.
    let mut row = ungrouped.clone();
    let mut rule = find(&mut row, 58).clone();
    rule.bounds = Some(rect(8.0, 130.0, 502.0, 0.0));
    let objects = vec![
        label(60, "Notes", rect(9.0, 96.0, 63.0, 12.0), 9.0, false),
        field(61, 1, rect(63.0, 96.0, 447.0, 33.0)),
        rule,
    ];
    row.objects = ObjectStore {
        root: objects.iter().map(|o| o.id).collect(),
        objects,
        ..Default::default()
    };
    for o in &mut row.objects.objects {
        o.flags |= om_layout::sliding::UP | om_layout::sliding::RESIZE_PART;
    }
    let plan = crate::report::render_pdf(&row, 2, paper.clone(), &[], |o, context| {
        Ok(if o.id == 61 && context.record == 1 {
            "One\rTwo\rThree".to_owned()
        } else {
            o.text.clone().unwrap_or_default()
        })
    })
    .unwrap()
    .plan;
    assert_eq!(plan.pages[0][1].height, 119.0);
    assert_eq!(plan.pages[0][2].height, 140.0);
    let mut variable = row.clone();
    let caption = find(&mut variable, 60);
    caption.text = Some("<<$note>>".into());
    caption.text_runs = vec![om_layout::TextRun::Literal("<<$note>>".into())];
    assert!(refuse(&variable).contains("overlap"));
    find(&mut row, 60).flags |= om_layout::sliding::DIRECTLY_ABOVE;
    assert!(refuse(&row).contains("overlap"));
    // Without a shrinking field, even a line through the field stays put.
    find(&mut row, 61).flags = 0;
    find(&mut row, 58).bounds = Some(rect(8.0, 128.0, 502.0, 0.0));
    let printed = |layout: &Layout| {
        crate::report::render_pdf(layout, 1, paper.clone(), &[], |o, _| {
            Ok(o.text.clone().unwrap_or_else(|| "Fixed".to_owned()))
        })
        .unwrap()
        .bytes
    };
    let stationary = printed(&row);
    for o in &mut row.objects.objects {
        o.flags &= !(om_layout::sliding::UP | om_layout::sliding::RESIZE_PART);
    }
    assert_eq!(stationary, printed(&row));
    for (change, reason) in [
        (
            &(|l: &mut Layout| find(l, 53).flags |= om_layout::sliding::LEFT)
                as &dyn Fn(&mut Layout),
            "slide left and up in one part",
        ),
        (
            &|l: &mut Layout| find(l, 56).flags |= om_layout::sliding::NON_PRINTING,
            "hidden when printing",
        ),
        (
            &|l: &mut Layout| {
                let fixed = find(l, 56);
                fixed.flags |= 0x4;
                fixed.calcs.hide = Some(conditional_formula("1"));
            },
            "conditionally hidden objects",
        ),
        // The patch moved into Notes' frame.
        (
            &|l: &mut Layout| find(l, 57).bounds = Some(rect(300.0, 140.0, 24.0, 16.0)),
            "overlap",
        ),
        // A fixed label at the body's foot is cut off when the body shrinks.
        (
            &|l: &mut Layout| {
                l.objects.root.push(60);
                l.objects.objects.push(LayoutObject {
                    id: 60,
                    object_type: 5,
                    flags: 0x3000_0000,
                    bounds: Some(rect(515.0, 190.0, 20.0, 18.0)),
                    ..Default::default()
                });
            },
            "would print below its resized part",
        ),
        (
            &|l: &mut Layout| find(l, 55).rotation = 90,
            "Unsupported report object",
        ),
    ] {
        let message = refuse(&with(change));
        assert!(message.contains(reason), "{reason}: {message}");
    }
    // Headers, footers and title parts never shrink or slide up (Claris):
    // objects there set to slide up (and resize their part) print exactly
    // as the same objects without the options. Among them: a rectangle over
    // the header's merge text (an overlap a slider may not have), an empty
    // field that would shrink and a label below it that would rise if they
    // slid, and a field whose text does not fit, cut at its box.
    use om_layout::sliding::{RESIZE_PART, UP};
    let header = |slides: u64| {
        with(&|l| {
            find(l, 50).flags |= slides;
            find(l, 59).flags |= slides & UP;
            let mut extra = vec![
                LayoutObject {
                    id: 61,
                    object_type: 5,
                    bounds: Some(rect(12.0, 10.0, 20.0, 10.0)),
                    ..Default::default()
                },
                field(62, 1, rect(330.0, 8.0, 60.0, 18.0)),
                field(63, 11, rect(400.0, 8.0, 60.0, 14.0)),
                label(64, "Below", rect(400.0, 24.0, 60.0, 12.0), 12.0, false),
            ];
            for object in &mut extra {
                object.flags |= 0x3000_0000 | slides;
                l.objects.root.push(object.id);
            }
            l.objects.objects.extend(extra);
        })
    };
    let render = |layout: &Layout| {
        crate::report::render_pdf(layout, 2, paper.clone(), &[], |o, _| {
            Ok(match o.id {
                62 => "A name far too long for its header field".repeat(4),
                63 => String::new(),
                _ => o.text.clone().unwrap_or_default(),
            })
        })
        .unwrap()
        .bytes
    };
    let placed = render(&header(0));
    assert_eq!(render(&header(UP | RESIZE_PART)), placed);
}

fn pdf(path: &str, current: bool) -> ScriptStep {
    let mut step = ScriptStep::new(144);
    step.value = if current { 2 } else { 1 };
    step.flags = flag::NO_INTERACT | flag::FILE_PATH;
    step.set_slot_child(0, 0x82, Some(om_data::text_node(&[0x82], path)));
    step
}
fn client(steps: Vec<ScriptStep>) -> Client {
    let c = Client::new(steps, vec![]);
    // Found-set order deliberately differs from record-id order.
    c.server.lock().unwrap().pdf_rows = vec![7, 2, 9, 4, 8, 1, 6, 3, 5];
    c
}
#[test]
fn desktop_pdf_outputs_found_set_and_current_record_and_preserves_existing_on_refusal_or_cancel() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let all = output.join("found-set.pdf");
    let current = output.join("current-record.pdf");
    let path = |p: &std::path::Path| crate::scripting::files::file_line(p);
    let mut c = client(vec![
        var("$pdfPath", &format!("{:?}", path(&all))),
        pdf("$pdfPath", false),
        var("$saved", "Get ( LastError )"),
        pdf(&path(&current), true),
        exit("$saved & \"|\" & Get ( LastError )"),
    ]);
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    assert_eq!(c.result(), "0|0");
    assert_eq!(c.session.s.file.window.state.index, 2);
    assert_eq!(c.session.s.file.window.state.record, Some(9));
    for (p, pages) in [(&all, 3), (&current, 1)] {
        let bytes = std::fs::read(p).unwrap();
        assert!(bytes.starts_with(b"%PDF-1.7"));
        assert!(String::from_utf8_lossy(&bytes).contains(&format!("/Count {pages}")));
    }
    let existing = std::fs::read(&all).unwrap();
    // A negative count lays out repetitions horizontally. A single
    // cell prints, but leaving the other cells off the page would lose data.
    let single = temporary.path().join("horizontal.pdf");
    for (count, destination, current_only, error) in
        [(-1, &single, false, "0"), (-2, &all, true, "3")]
    {
        let mut report = document();
        let field = &mut report.layout.objects.objects[2];
        field.field_obj.as_mut().unwrap().num_of_reps = count;
        let mut c = client(vec![
            pdf(&path(destination), current_only),
            exit("Get ( LastError )"),
        ]);
        c.server.lock().unwrap().refresh_render = Some(report);
        c.run();
        assert_eq!(c.result(), error, "count {count}");
        assert_eq!(std::fs::read(destination).unwrap(), existing);
    }
    // Without the PDF worker (unit tests have none) an append refuses and
    // keeps the file; with it, tests/script_engine.rs appends.
    let mut append = pdf(&path(&all), false);
    append.flags |= flag::OPTION;
    let mut c = client(vec![append, exit("Get ( LastError )")]);
    c.run();
    assert_eq!(c.result(), "3");
    assert_eq!(std::fs::read(&all).unwrap(), existing);
    let mut security = pdf(&path(&all), false);
    security.flags |= flag::RESTORE;
    security.set_number(2, Some(1));
    let mut c = client(vec![security, exit("Get ( LastError )")]);
    c.run();
    assert_eq!(c.result(), "3");
    assert_eq!(std::fs::read(&all).unwrap(), existing);
    let mut dialog = pdf(&path(&all), false);
    dialog.flags &= !flag::NO_INTERACT;
    let mut c = client(vec![dialog.clone(), exit("Get ( LastError )")]);
    let cancel = answer_pdf_dialog(&mut c, |_| None);
    c.run();
    cancel.join().unwrap();
    assert_eq!(c.result(), "1");
    assert_eq!(std::fs::read(&all).unwrap(), existing);
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|s| s.ends_with(":write")));
    // The dialog's file is the native path chosen: a name that is not
    // UTF-8 gets the report, and the file its lossy text names is kept.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let chosen = temporary
            .path()
            .join(std::ffi::OsStr::from_bytes(b"Bad\xff.pdf"));
        let lossy = temporary.path().join("Bad\u{FFFD}.pdf");
        std::fs::write(&chosen, b"chosen").unwrap();
        std::fs::write(&lossy, b"sibling").unwrap();
        let mut c = client(vec![dialog.clone(), exit("Get ( LastError )")]);
        let path = chosen.clone();
        let save = answer_pdf_dialog(&mut c, move |dialog| Some(PdfDialog { path, ..dialog }));
        c.run();
        save.join().unwrap();
        assert_eq!(c.result(), "0");
        assert!(std::fs::read(&chosen).unwrap().starts_with(b"%PDF-1.7"));
        assert_eq!(std::fs::read(&lossy).unwrap(), b"sibling");
        assert_eq!(std::fs::read(&all).unwrap(), existing);
        // Where `A/link/..` lists the folder holding the link's target, B.
        // Its file is refused with 826, not saved over A's, which `..`
        // folded on the text names and the chooser never showed (review
        // of #2127).
        let (listed, unlisted) = (temporary.path().join("B"), temporary.path().join("A"));
        std::fs::create_dir_all(listed.join("sub")).unwrap();
        std::fs::create_dir_all(&unlisted).unwrap();
        std::os::unix::fs::symlink(listed.join("sub"), unlisted.join("link")).unwrap();
        std::fs::write(listed.join("report.pdf"), b"listed").unwrap();
        std::fs::write(unlisted.join("report.pdf"), b"unlisted").unwrap();
        let chooser = crate::open_file::SaveChooser::new(
            unlisted.join("link").join(".."),
            "report.pdf".into(),
            "pdf",
        );
        let path = chooser.chosen().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"listed");
        let mut c = client(vec![dialog, exit("Get ( LastError )")]);
        let save = answer_pdf_dialog(&mut c, move |dialog| Some(PdfDialog { path, ..dialog }));
        c.run();
        save.join().unwrap();
        assert_eq!(c.result(), "826");
        assert_eq!(std::fs::read(listed.join("report.pdf")).unwrap(), b"listed");
        assert_eq!(
            std::fs::read(unlisted.join("report.pdf")).unwrap(),
            b"unlisted"
        );
    }
}

/// Answers the PDF dialog the script shows: `save` gives what Save sends
/// for the dialog shown, or `None` for Cancel.
fn answer_pdf_dialog(
    c: &mut Client,
    save: impl FnOnce(PdfDialog) -> Option<PdfDialog> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let sender = c._keep_jobs.clone();
    let responses = std::mem::replace(&mut c.events, mpsc::channel().1);
    std::thread::spawn(move || {
        while let Ok(response) = responses.recv_timeout(std::time::Duration::from_secs(10)) {
            if let worker::Reply::Script(ScriptEvent::Prompt {
                id,
                prompt: Prompt::Pdf(dialog),
            }) = response.reply
            {
                sender
                    .send(Job {
                        epoch: 1,
                        window: 1,
                        ctx: Default::default(),
                        request: Request::Answer {
                            prompt: id,
                            answer: Answer::Pdf(save(dialog)),
                        },
                    })
                    .unwrap();
                return;
            }
        }
        panic!("The PDF output dialog was not shown");
    })
}

/// A restored step as a production solution stores it (script-steps.md
/// 11.7): all pages, no passwords, print permission 2 with the page-from
/// calculation beside it in slot 4, edit permission 4, copying and the
/// screen reader on, the pages panel (view 2), and the default page layout
/// and magnification. The PDF holds the found set and opens on its pages
/// panel. The page-from calculation is not evaluated: it would set
/// `$$probe` (the stored one is `1`). A real page range, a page layout
/// other than Default, and a slot-4 member that is not a calculation are
/// still refused, leaving the file as it was.
#[test]
fn a_restored_pdf_opens_on_its_pages_panel_with_an_unused_page_from() {
    use hayro::hayro_interpret::hayro_syntax::object::{Dict, Name};
    use hayro::hayro_interpret::hayro_syntax::Pdf;
    let temporary = tempfile::tempdir().unwrap();
    let output = temporary.path().join("restored.pdf");
    let path = crate::scripting::files::file_line(&output);
    let restored = |change: &dyn Fn(&mut ScriptStep)| {
        let mut step = pdf(&path, false);
        step.flags |= flag::RESTORE;
        step.set_number_bool(1, Some(true));
        step.set_number_bool(2, Some(false));
        step.set_number_bool(3, Some(false));
        step.set_number_u16(4, Some(2));
        step.set_calculation(4, Some(&calc("Let ( $$probe = 1 ; 1 )")));
        step.set_number_u16(5, Some(4));
        step.set_number_bool(6, Some(true));
        step.set_number_bool(7, Some(true));
        step.set_number_u16(8, Some(2));
        step.set_number_u16(9, Some(0));
        step.set_number_u16(10, Some(0));
        change(&mut step);
        step
    };
    let mut c = client(vec![
        restored(&|_| {}),
        exit("Get ( LastError ) & \"|\" & $$probe"),
    ]);
    c.run();
    assert_eq!(c.result(), "0|");
    let written = std::fs::read(&output).unwrap();
    let document = Pdf::new(written.clone()).unwrap();
    let catalog: Dict = document.xref().get(document.xref().root_id()).unwrap();
    let mode: Name = catalog.get(b"PageMode").unwrap();
    assert_eq!(&*mode, b"UseThumbs");
    assert!(!catalog.contains_key(b"PageLayout"));
    assert!(!catalog.contains_key(b"OpenAction"));
    assert_eq!(document.pages().len(), 3);
    for (what, change) in [
        (
            "a page range",
            &(|s: &mut ScriptStep| s.set_number_u16(1, Some(2))) as &dyn Fn(&mut ScriptStep),
        ),
        ("a single-page layout", &|s: &mut ScriptStep| {
            s.set_number_u16(9, Some(1))
        }),
        (
            "a slot-4 member that is no calculation",
            &|s: &mut ScriptStep| {
                let junk = om_data::runtime::OwnedNode::leaf([0x05], b"junk".to_vec());
                s.set_slot_child(4, 0x05, Some(junk))
            },
        ),
    ] {
        let mut c = client(vec![restored(change), exit("Get ( LastError )")]);
        c.run();
        assert_eq!(c.result(), "3", "{what}");
        assert_eq!(std::fs::read(&output).unwrap(), written, "{what}");
    }
}

pub(super) fn conditional_formula(source: &str) -> om_data::formula::Formula {
    let mut schema = CalcSchema::new("Root", Locale::en_us());
    schema.add_table(5, "Rows");
    schema.add_occurrence(5, "Rows", 5);
    schema.add_field(5, FieldDef::data(1, "Text", ValueType::Text));
    schema.add_field(
        5,
        FieldDef::data(14, "Cells", ValueType::Text).with_repetitions(8),
    );
    schema.add_field(
        5,
        FieldDef {
            global: true,
            ..FieldDef::data(2, "Setting", ValueType::Text)
        },
    );
    schema.add_field(5, FieldDef::data(19, "Secret", ValueType::Text));
    let mut cx = om_data::formula::Context::new(schema.names());
    cx.support_self = true;
    let compiled = om_data::formula::compile(source, &cx).unwrap();
    om_data::formula::Formula {
        context: None,
        formatted: Some(compiled.tokens),
        polish: compiled.expr,
    }
}

/// The ordinary fixture whose Text field (object 3) has one conditional
/// format: on the record whose Text is "Row 09 - café" it fills yellow and
/// its text turns red. The Caption field (object 4) fills yellow in Browse
/// only, as the starter solutions' `Get ( WindowMode ) = 0` formats do.
pub(super) fn conditional_document() -> RenderLayout {
    let mut document = document();
    // Omit the first record's name, calculated caption and note, the first
    // page's subtitle and the second page's footer. Record 7 is first.
    for (id, source) in [
        (2, "Get ( RecordID ) = 7"),
        (3, "Self = \"Row 07 - café\""),
        (4, "Get ( RecordNumber ) = 1"),
        (6, "Rows::Text = \"Row 07 - café\""),
        (9, "Get ( PageNumber ) = 2"),
    ] {
        let object = &mut document.layout.objects.objects[id - 1];
        object.flags |= 0x4;
        object.calcs.hide = Some(conditional_formula(source));
    }
    for (id, source, fill) in [
        (3, "Self = \"Row 09 - café\"", CONDITION_FILL),
        (4, "Get ( WindowMode ) = 0", CONDITION_FILL),
        (
            5,
            "LayoutObjectUUID = \"01010101-0101-0101-0101-010101010101\"",
            UUID_FILL,
        ),
    ] {
        // The rule stores 22 pt but only enables the fill and text color.
        let mut format = style(22.0, false, Some(fill));
        format.local_styles.as_mut().unwrap().components[0]
            .properties
            .push(Property {
                id: 70,
                color: Some(CONDITION_TEXT),
                ..Default::default()
            });
        let field = (document.layout.objects.objects.iter_mut())
            .find(|o| o.id == id)
            .unwrap();
        if id == 5 {
            field.uuid = Some([1; 16]);
        }
        field.calcs.conditions.push(om_layout::ConditionalFormat {
            formula: Some(conditional_formula(source)),
            condition: om_layout::CfCondition {
                flags: 0x07,
                style: Some(format),
                ..Default::default()
            },
            kind: None,
        });
    }
    // The signature label and line stay put when the fixed objects
    // above them hide on the first record (layout-model.md 5.8).
    let objects = &mut document.layout.objects;
    objects.objects[7].flags |= om_layout::sliding::UP;
    let mut signature = label(
        11,
        "Signature",
        rect(360.0, 180.0, 140.0, 22.0),
        12.0,
        false,
    );
    signature.flags |= om_layout::sliding::UP;
    objects.root.push(signature.id);
    objects.objects.push(signature);
    document
}
const CONDITION_FILL: Color = Color {
    red: 1.0,
    green: 0.9,
    blue: 0.2,
    alpha: 1.0,
};
/// The Amount field's fill, on its own `LayoutObjectUUID`.
const UUID_FILL: Color = Color {
    red: 0.6,
    green: 0.9,
    blue: 0.6,
    alpha: 1.0,
};
const CONDITION_TEXT: Color = Color {
    red: 0.9,
    green: 0.1,
    blue: 0.1,
    alpha: 1.0,
};

/// Where `conditional_document`'s Text field prints for each body on each
/// page, and whether its record (found order 7 2 9 4 8 1 6 3 5) is the one
/// whose condition holds: points (x, y) inside its frame, right of its text.
pub(super) fn conditional_samples(
    plan: &om_layout::pagination::ReportPlan,
) -> Vec<(usize, f64, f64, bool)> {
    let found = [7, 2, 9, 4, 8, 1, 6, 3, 5];
    let mut samples = Vec::new();
    for (page, placements) in plan.pages.iter().enumerate() {
        for placement in placements.iter().filter(|p| p.part == 1) {
            // The field is at (12, 86) to (342, 112); the body starts at 80.
            let (x, y) = (plan.paper.margins.left + 320.0, placement.top + 6.0 + 13.0);
            samples.push((page, x, y, found[placement.record] == 9));
        }
    }
    samples
}

/// Conditional formatting prints per record, as Browse shows it (#263):
/// the condition is evaluated on each printed record with `Self` the field's
/// value, and only where it holds does its fill and text color apply.
#[test]
fn conditional_formatting_and_hide_conditions_follow_the_printed_record() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join("conditional.pdf");
    let mut print = ScriptStep::new(43);
    print.value = 1;
    print.flags = flag::NO_INTERACT;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$pdfError", "Get ( LastError )"),
        print,
        exit("$pdfError & \"|\" & Get ( LastError )"),
    ]);
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    c.server.lock().unwrap().refresh_render = Some(conditional_document());
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    assert_eq!(
        c.result(),
        "0|0",
        "{:?}",
        crate::scripting::host::last_failure()
    );
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(fake.jobs.lock().unwrap()[0].bytes, saved);
    let pdf = String::from_utf8_lossy(&saved);
    let pages = |name| {
        text_origins(&pdf, 3, name)
            .into_iter()
            .map(|(page, _, _)| page)
            .collect::<Vec<_>>()
    };
    assert!(pages("Row 07 - café").is_empty());
    assert!(pages("Row 07 - café / record 1").is_empty());
    assert_eq!(pages("Row 02 - café"), [0]);
    assert_eq!(pages("Row 02 - café / record 2"), [0]);
    assert_eq!(pages("Label / calculated row context"), [1, 2]);
    assert_eq!(pages("Repeated footer"), [0, 2]);
    assert!(!pdf.contains(" 22 Tf"), "the rule's stored size is off");
    let layout = &conditional_document().layout;
    let signatures = text_origins(&pdf, 3, "Signature");
    assert_eq!(signatures.len(), 9);
    assert_eq!(signatures[0].2 - signatures[1].2, layout.parts[1].height);
    let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap();
    let plan = om_layout::pagination::paginate(layout, 9, paper, &[]).unwrap();
    let samples = conditional_samples(&plan);
    assert_eq!(samples.len(), 9);
    let fill = [255, 230, 51];
    for (page, x, y, holds) in samples {
        let raster = raster(&saved, page);
        if holds {
            raster
                .save(output.join(format!("conditional-page-{}.png", page + 1)))
                .unwrap();
        }
        let pixel = raster.get_pixel(x as u32, y as u32);
        let filled = (0..3).all(|i| pixel[i].abs_diff(fill[i]) <= 3);
        assert_eq!(filled, holds, "page {page} at ({x}, {y}): {pixel:?}");
        // The Caption field below it is formatted in Browse only: printing
        // answers Get ( WindowMode ) 3.
        let caption = raster.get_pixel(x as u32 + 160, (y + 26.0) as u32);
        assert_eq!(caption, &image::Rgba([255; 4]), "page {page}");
        // The Amount field's format reads its own LayoutObjectUUID, so it
        // fills on every record: its frame is (360, 138) to (510, 166), and
        // this point is 2 points above its bottom, clear of its text.
        let amount = raster.get_pixel(
            (plan.paper.margins.left + 500.0) as u32,
            (y - 19.0 + 84.0) as u32,
        );
        let green = [153, 230, 153];
        let filled = (0..3).all(|i| amount[i].abs_diff(green[i]) <= 3);
        assert!(filled, "page {page}: {amount:?}");
        // The field's text is red only where the condition holds.
        let red = (12..200).any(|dx| {
            (0..26).any(|dy| {
                let p = raster.get_pixel(
                    (plan.paper.margins.left + f64::from(dx)) as u32,
                    (y - 13.0 + f64::from(dy)) as u32,
                );
                p[0] > 180 && p[1] < 100 && p[2] < 100
            })
        });
        assert_eq!(red, holds, "page {page} at y {y}");
    }

    // A source that does not evaluate conditions refuses such an object,
    // and other objects still refuse conditional formatting.
    let refuse = |layout: &Layout| {
        crate::report::render_pdf(
            layout,
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |o, _| Ok(o.text.clone().unwrap_or_else(|| "Row 09 - café".into())),
        )
        .unwrap_err()
        .message
    };
    assert_eq!(
        refuse(layout),
        "This report source cannot evaluate hide conditions"
    );
    let mut rectangle = layout.clone();
    for object in &mut rectangle.objects.objects {
        object.calcs.hide = None;
        object.flags &= !0x4;
    }
    assert_eq!(
        refuse(&rectangle),
        "Report object 3's conditional formatting was not evaluated"
    );
    let conditions = std::mem::take(&mut rectangle.objects.objects[2].calcs.conditions);
    rectangle.objects.objects[6].calcs.conditions = conditions;
    assert_eq!(
        refuse(&rectangle),
        "Unsupported report object or calculation: 7 (Rectangle), conditional formatting"
    );

    // Distinguish an undecodable formula from a missing one.
    let mut invalid = conditional_document();
    let field = &mut invalid.layout.objects.objects[2];
    field.calcs.hide = None;
    field.calcs.undecodable.push(om_layout::calcs::HIDE);
    assert!(refuse(&invalid.layout).contains("calculations OpenMaker cannot read"));

    // A rule's read of row 2, deleted after the found set was read or
    // withheld from the account, or of an unavailable global errs or
    // reads empty, which `IsEmpty` turns into an answer. Output refuses,
    // keeping the file and submitting no job: for a static label whose
    // rule is the only read of the row, and for a field's format reading
    // `Self` on the withheld row.
    for (withheld, rule, on_self) in [
        (Withheld::Deleted, "IsEmpty ( Rows::Text )", false),
        (Withheld::NoAccess, "not IsEmpty ( Rows::Text )", false),
        (Withheld::Global, "not IsEmpty ( Rows::Setting )", false),
        (Withheld::NoAccess, "IsEmpty ( Self )", true),
    ] {
        let mut labels = conditional_document();
        let objects = &mut labels.layout.objects;
        let kept = |id: u64| !(3..=5).contains(&id) || (on_self && id == 3);
        objects.objects.retain(|o| kept(o.id));
        objects.root.retain(|id| kept(*id));
        let formula = conditional_formula(&format!(r#"Get ( ScriptName ) = "Run" and {rule}"#));
        for object in &mut objects.objects {
            match object.id {
                3 => {
                    object.flags &= !0x4;
                    object.calcs.hide = None;
                    object.calcs.conditions[0].formula = Some(formula.clone());
                }
                6 if on_self => {
                    object.flags &= !0x4;
                    object.calcs.hide = None;
                }
                6 => object.calcs.hide = Some(formula.clone()),
                _ => {}
            }
        }
        {
            let mut server = c.server.lock().unwrap();
            server.refresh_render = Some(labels);
            server.report_withheld = Some(withheld);
        }
        *c.session.s.file.cache.borrow_mut() = Default::default();
        c.session.s.file.rendered.clear();
        c.run_in(WindowState {
            layout: Some(1),
            record: Some(9),
            index: 2,
            ..Default::default()
        });
        assert_eq!(c.result(), "3|3", "{rule}");
        assert_eq!(std::fs::read(&path).unwrap(), saved, "{rule}");
        assert_eq!(fake.jobs.lock().unwrap().len(), 1, "{rule}");
    }

    // A hide condition reads the Get answers of the script that saves the
    // report, as the step's own calculations do
    // ([#1366](https://github.com/OpenMaker-Dev/openmaker/issues/1366)):
    // "Run" performs "Report" with the parameter "Private". What the
    // report cannot check before printing refuses and keeps the last PDF:
    // a selector neither the script nor the report answers, a parameter
    // or result calculated from a field the account cannot read, or
    // calculated at all, a variable, ExecuteSQL, `Self` on a calculated
    // field (Caption), and a field the account cannot read in the
    // condition itself.
    let rows = |path: &std::path::Path| {
        let pdf = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        (1..=9)
            .map(|n| text_origins(&pdf, 3, &format!("Row {n:02} - café")).len())
            .sum::<usize>()
    };
    let window = || WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    };
    let scripted = output.join("scripted.pdf");
    let failed = r#"Rows::Secret & "arg""#;
    let (private, named) = (r#""Private""#, r#"Get ( ScriptName ) = "Report" and "#);
    // No calculation, and one stored in a form OpenMaker cannot decode:
    // it runs as none, but the report cannot rely on it.
    const ABSENT: &str = "";
    const MALFORMED: &str = "?";
    // Each row's parameter, Sign's result if Report performs Sign, the
    // rule after the script's name, and how many names print (None: 3).
    for (parameter, result, rule, printed) in [
        (
            ABSENT,
            None,
            r#"Get ( ScriptParameter ) = "Private""#,
            Some(9),
        ),
        (
            MALFORMED,
            None,
            r#"Get ( ScriptParameter ) = "Private""#,
            None,
        ),
        (
            private,
            Some(MALFORMED),
            r#"Get ( ScriptResult ) = "Private""#,
            None,
        ),
        (
            private,
            None,
            r#"Get ( ScriptParameter ) = "Private""#,
            Some(0),
        ),
        (
            private,
            None,
            r#"Get ( ScriptParameter ) = "Public""#,
            Some(9),
        ),
        (
            private,
            None,
            r#"GetValue ( ExecuteSQL ( "SELECT \"Stamped\" FROM \"Rows\"" ; "" ; "" ) ; 1 ) = "by:Report""#,
            None,
        ),
        (
            private,
            None,
            r#"Get ( TriggerKeystroke ) = "Private""#,
            None,
        ),
        (failed, None, r#"Get ( ScriptParameter ) = "Private""#, None),
        (
            r#""Pri" & "vate""#,
            None,
            r#"Get ( ScriptParameter ) = "Private""#,
            None,
        ),
        (
            private,
            Some(failed),
            r#"Get ( ScriptResult ) = "Private""#,
            None,
        ),
        (failed, None, r#"$copy = "Private""#, None),
        (private, None, r#"Rows::Secret = "x""#, None),
        (private, None, r#"Self = "Row 07 - café / record 2""#, None),
    ] {
        let mut report = conditional_document();
        let text = &mut report.layout.objects.objects[2];
        text.calcs.hide = Some(conditional_formula(&format!("{named}{rule}")));
        if rule.starts_with("Self") {
            let field = text.field_obj.as_mut().unwrap();
            field.field_spec.as_mut().unwrap().field_key = 4;
            text.calcs.conditions.clear();
        }
        let names = Arc::new(Mutex::new(Server {
            report_variables: true,
            ..Default::default()
        }));
        let slot = |step: &mut ScriptStep, source: &str| match source {
            ABSENT => {}
            MALFORMED => {
                step.set_slot_child(0, 0x05, Some(OwnedNode::leaf([0x05], *b"?")));
                step.flags |= flag::CALCULATION;
            }
            source => step.set_calculation(0, Some(&calc_in(&names, source))),
        };
        let mut perform = ScriptStep::new(1);
        perform.set_script_key(StoredKey::from_id(2));
        slot(&mut perform, parameter);
        let mut c = client(vec![perform, exit("Get ( ScriptResult )")]);
        let mut steps = vec![var("$copy", "Get ( ScriptParameter )")];
        if let Some(result) = result {
            // "Sign" exits with `result`, which Report's step reads.
            let mut sign = ScriptStep::new(1);
            sign.set_script_key(StoredKey::from_id(3));
            steps.push(sign);
            let mut exit = ScriptStep::new(103);
            slot(&mut exit, result);
            let mut signed = script(vec![exit]);
            (signed.id, signed.name) = (3, "Sign".into());
            let mut server = c.server.lock().unwrap();
            server.scripts.get_mut("Root.fmp12").unwrap().push(signed);
        }
        steps.push(self::pdf(
            &crate::scripting::files::file_line(&scripted),
            false,
        ));
        steps.push(exit("Get ( LastError )"));
        let mut called = script(steps);
        (called.id, called.name) = (2, "Report".into());
        let kept = std::fs::read(&scripted).ok();
        {
            let mut server = c.server.lock().unwrap();
            server.scripts.get_mut("Root.fmp12").unwrap().push(called);
            server.refresh_render = Some(report);
            server.report_variables = true;
        }
        c.run_in(window());
        let failure = crate::scripting::host::last_failure();
        let error = if printed.is_some() { "0" } else { "3" };
        assert_eq!(c.result(), error, "{rule}: {failure:?}");
        match printed {
            Some(printed) => assert_eq!(rows(&scripted), printed, "{rule}"),
            None => assert_eq!(std::fs::read(&scripted).ok(), kept, "{rule}"),
        }
    }
    // Saving from the menu runs the step outside a script, where both
    // answers are empty, as in Browse: the field hides.
    let menu = output.join("menu.pdf");
    let mut report = conditional_document();
    report.layout.objects.objects[2].calcs.hide = Some(conditional_formula(
        "IsEmpty ( Get ( ScriptName ) & Get ( ScriptParameter ) )",
    ));
    let mut c = client(Vec::new());
    c.server.lock().unwrap().refresh_render = Some(report);
    c.start_in(
        window(),
        Start::Button {
            step: Box::new(self::pdf(&crate::scripting::files::file_line(&menu), false)),
            formula: None,
            literal: String::new(),
            portal: None,
        },
    );
    let failure = crate::scripting::host::last_failure();
    assert!(menu.exists(), "{failure:?}");
    assert_eq!(rows(&menu), 0);
}

#[test]
fn desktop_pdf_continues_a_fixed_body_only_at_a_clear_break_and_checks_overflow() {
    use om_layout::sliding::{RESIZE_PART, UP};
    let mut layout = document().layout;
    // A single fixed body can continue on the next sheet. Each label
    // must be read only on its own page, with the same record context.
    let mut tall = layout.clone();
    tall.parts = vec![Part {
        part_type: 4,
        flags: om_layout::pagination::DETAILS_BODY_FLAG,
        height: 1439.0,
        ..Default::default()
    }];
    tall.objects = ObjectStore {
        root: vec![1, 2],
        objects: vec![
            label(1, "First", rect(12.0, 20.0, 100.0, 20.0), 11.0, false),
            label(2, "Second", rect(12.0, 740.0, 100.0, 20.0), 11.0, false),
        ],
        ..Default::default()
    };
    let paper = om_layout::pagination::PageSize::default();
    let report = crate::report::render_pdf(&tall, 1, paper.clone(), &[], |object, context| {
        assert_eq!((context.record, context.page), (0, object.id as usize - 1));
        Ok(object.text.clone().unwrap())
    })
    .unwrap();
    let text = String::from_utf8_lossy(&report.bytes);
    let [(0, x, y)] = text_origins(&text, 2, "First")[..] else {
        panic!("first page only")
    };
    assert_eq!(text_origins(&text, 2, "Second"), [(1, x, y)]);
    // The body's image fill, a JPEG no graphic shows (red over blue on the
    // left), is stretched over the whole body, not over each page's piece:
    // page one shows its top half and page two its bottom half. Each page
    // binds the image in its own resources; the document embeds it once.
    {
        use crate::report::tests::{image_filled, jpeg, JPEG_KEY};
        use hayro::hayro_interpret::hayro_syntax::Pdf;
        let mut filled = tall.clone();
        let mut fill = image_filled(JPEG_KEY as u8);
        // Its image alone: a part prints square.
        let local = fill.as_mut().and_then(|s| s.local_styles.as_mut());
        local.unwrap().components[0]
            .properties
            .retain(|p| p.id == 1);
        filled.parts[0].style = fill;
        filled.library_images.insert(
            JPEG_KEY,
            om_layout::LibraryImage {
                format: om_layout::LibraryImageFormat::Jpeg,
                data: jpeg(),
            },
        );
        let report = crate::report::render_pdf(&filled, 1, paper.clone(), &[], |o, _| {
            Ok(o.text.clone().unwrap())
        })
        .unwrap();
        let text = String::from_utf8_lossy(&report.bytes);
        assert_eq!(text.matches("/Subtype /Image").count(), 1);
        let pdf = Pdf::new(Arc::new(report.bytes.clone())).unwrap();
        let bound: Vec<_> = (pdf.pages().iter())
            .map(|page| page.resources().x_objects.get_ref("Im0"))
            .collect();
        assert!(bound.len() == 2 && bound[0].is_some() && bound[0] == bound[1]);
        for (page, ys, expected) in [
            (0, [100.0, 600.0], [220, 30, 30]),
            (1, [840.0, 1340.0], [30, 30, 220]),
        ] {
            let raster = raster(&report.bytes, page);
            let piece = &report.plan.pages[page][0];
            let x = report.plan.paper.margins.left + 100.0;
            for y in ys {
                let at = piece.top + y - piece.body_offset.unwrap();
                let pixel = raster.get_pixel(x as u32, at as u32);
                assert!(
                    (0..3).all(|i| pixel[i].abs_diff(expected[i]) <= 40),
                    "page {}: body point {y} at ({x}, {at}) is {pixel:?}, expected {expected:?}",
                    page + 1
                );
            }
        }
    }
    // A label can end at the break. Crossing it or even starting on
    // it changed the origin on page two in FileMaker Pro.
    for top in [700.0, 710.0, 720.0] {
        tall.objects.objects[0].bounds = Some(rect(12.0, top, 100.0, 20.0));
        let plan = om_layout::pagination::paginate(&tall, 1, paper.clone(), &[]);
        assert_eq!(plan.is_ok(), top == 700.0);
        // With Hide when printing set, the very same label left
        // the second page in place, even across the break.
        tall.objects.objects[0].flags |= om_layout::sliding::NON_PRINTING;
        let hidden = om_layout::pagination::paginate(&tall, 1, paper.clone(), &[]).unwrap();
        assert_eq!(hidden.pages.len(), 2);
        assert_eq!(hidden.pages[1][0].body_offset, Some(720.0));
        tall.objects.objects[0].flags &= !om_layout::sliding::NON_PRINTING;
    }
    // A break 1/128 pt above the body's end still has no border: the plan
    // continues the body on page two.
    let mut edge = tall.clone();
    edge.parts[0].height = 720.0078125;
    edge.objects.root = vec![1];
    edge.objects.objects.truncate(1);
    edge.objects.objects[0].bounds = Some(rect(12.0, 20.0, 100.0, 20.0));
    let mut framed = style(12.0, false, None);
    rounded(&mut framed, 0.0, 6, 2.0, Color::default());
    edge.parts[0].style = Some(framed);
    let plan = om_layout::pagination::paginate(&edge, 1, paper.clone(), &[]).unwrap();
    let edges: Vec<_> = (0..2)
        .map(|page| {
            let mut content =
                |o: &LayoutObject, _: crate::report::ContentContext| Ok(o.text.clone().unwrap());
            let pictures = Default::default();
            let page =
                crate::report::prepare_page(&edge, &plan, page, &pictures, &mut content).unwrap();
            let body = (page.parts.iter())
                .find(|part| part.style.border_width[1] == Some(2.0))
                .unwrap();
            (body.style.border_width[0], body.style.border_width[2])
        })
        .collect();
    assert_eq!(edges, [(Some(2.0), Some(0.0)), (Some(0.0), Some(2.0))]);

    // #1385: one record's 3,348 pt sliding body with a footer, on US
    // Letter landscape at 90%. FileMaker Pro printed one page with part
    // flag 0x80 and six without it. Page one's text was the same in both
    // and each later page's text was probably the footer's
    // (layout-model.md 4.3).
    let mut sliding = tall.clone();
    sliding.parts = vec![
        Part {
            part_type: 4,
            flags: 0x80,
            height: 3348.0,
            ..Default::default()
        },
        Part {
            part_type: 7,
            top: 3348.0,
            height: 18.0,
            ..Default::default()
        },
    ];
    let mut empty = field(1, 1, rect(12.0, 20.0, 300.0, 3000.0));
    empty.flags |= UP | RESIZE_PART;
    let mut last = label(2, "Last", rect(12.0, 3100.0, 100.0, 20.0), 11.0, false);
    last.flags |= UP | RESIZE_PART;
    let footer = label(3, "Footer", rect(12.0, 3348.0, 100.0, 18.0), 11.0, false);
    sliding.objects = ObjectStore {
        root: vec![1, 2, 3],
        objects: vec![empty, last, footer],
        ..Default::default()
    };
    let landscape = om_layout::paper::PaperSettings {
        orientation: om_layout::paper::Orientation::Landscape,
        scale: 0.9,
        ..Default::default()
    }
    .for_layout(&sliding)
    .unwrap();
    let print = |layout: &Layout| {
        let report = crate::report::render_pdf(layout, 1, landscape.clone(), &[], |o, c| {
            // The body's objects are read on page one only.
            assert!(o.id == 3 || c.page == 0);
            Ok(o.text.clone().unwrap_or_default())
        })
        .unwrap();
        let pages = hayro::hayro_interpret::hayro_syntax::Pdf::new(Arc::new(report.bytes.clone()))
            .unwrap()
            .pages()
            .len();
        (pages, String::from_utf8_lossy(&report.bytes).into_owned())
    };
    let (one, shrunk) = print(&sliding);
    sliding.parts[0].flags = 0;
    let (six, kept) = print(&sliding);
    assert_eq!((one, six), (1, 6));
    let last = text_origins(&shrunk, 1, "Last");
    assert_eq!(last.len(), 1);
    assert_eq!(text_origins(&kept, 6, "Last"), last);
    let footer = text_origins(&shrunk, 1, "Footer");
    let [(0, x, y)] = footer[..] else {
        panic!("one footer")
    };
    let every_page: Vec<_> = (0..6).map(|page| (page, x, y)).collect();
    assert_eq!(text_origins(&kept, 6, "Footer"), every_page);

    let long = "A long title that cannot fit inside the deliberately tiny text box";
    layout.objects.objects[0].text = Some(long.into());
    layout.objects.objects[0].bounds = Some(rect(12.0, 6.0, 30.0, 20.0));
    let render = |layout: &Layout| {
        crate::report::render_pdf(
            layout,
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |o, _| Ok(o.text.clone().unwrap_or_else(|| long.into())),
        )
    };
    // The title label is cut at its text box, as Pro clips a label; a field
    // that slides and cannot hold its text still refuses.
    assert!(render(&layout).is_ok());
    // The first body row starts at y=80. Ink from a plain caption
    // starting just above it survives the clip and the opaque body fill.
    let mut crossing = layout.clone();
    crossing.parts[1].style = Some(style(
        12.0,
        false,
        Some(Color {
            red: 1.0,
            green: 1.0,
            blue: 0.0,
            alpha: 1.0,
        }),
    ));
    let mut caption = label(2, "Below", rect(410.0, 76.0, 90.0, 18.0), 12.0, false);
    caption.text_runs = vec![om_layout::TextRun::Literal("Below".into())];
    caption.flags |= om_layout::sliding::UP | om_layout::sliding::RESIZE_PART;
    crossing.objects.objects[1] = caption;
    let report = render(&crossing).unwrap();
    let page = raster(&report.bytes, 0);
    let x = report.plan.paper.margins.left as u32 + 410;
    let y = report.plan.pages[0][1].top as u32;
    assert_eq!(page.get_pixel(x + 60, y + 3).0, [255, 255, 0, 255]);
    assert!((y + 1..y + 12).any(|j| (x..x + 50).any(|i| page.get_pixel(i, j)[0] < 128)));
    crossing.objects.objects[1].text_runs = vec![om_layout::TextRun::MergeField("Page".into())];
    assert!(render(&crossing).is_ok());
    // Pro printed 15 pt captions from y=62 in a 76 pt header, with ink
    // below it from captions moved to y=71, and a fixed label 2 pt past a
    // trailing grand summary (layout-model.md 4.3). Here the header meets
    // a leading grand summary, whose fill moves behind the lower caption.
    let mut summaries = crossing.clone();
    let mut top = 0.0;
    summaries.parts = [(1, 76.0), (2, 24.0), (4, 40.0), (6, 25.0), (7, 33.0)]
        .into_iter()
        .map(|(part_type, height)| {
            top += height;
            Part {
                part_type,
                top: top - height,
                height,
                style: (part_type == 2).then(|| crossing.parts[1].style.clone().unwrap()),
                ..Default::default()
            }
        })
        .collect();
    summaries.objects = ObjectStore {
        root: vec![1, 2, 3],
        objects: vec![
            label(
                1,
                "Header caption",
                rect(12.0, 62.0, 200.0, 15.0),
                12.0,
                false,
            ),
            label(2, "Below", rect(410.0, 71.0, 90.0, 15.0), 12.0, false),
            label(
                3,
                "Summary caption",
                rect(12.0, 148.0, 200.0, 17.0),
                12.0,
                false,
            ),
        ],
        ..Default::default()
    };
    let total = |report: &crate::report::PdfReport| {
        let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
        assert_eq!(text_origins(&pdf, 1, "Header caption").len(), 1);
        let [(0, _, y)] = text_origins(&pdf, 1, "Summary caption")[..] else {
            panic!("one summary caption on the page");
        };
        y
    };
    let at_edge = total(&render(&summaries).unwrap());
    summaries.objects.objects[2].bounds = Some(rect(12.0, 150.0, 200.0, 17.0));
    let report = render(&summaries).unwrap();
    assert_eq!(at_edge - total(&report), 2.0);
    let page = raster(&report.bytes, 0);
    let x = report.plan.paper.margins.left as u32 + 410;
    let y = report.plan.pages[0]
        .iter()
        .find(|p| p.part == 1)
        .unwrap()
        .top as u32;
    assert_eq!(page.get_pixel(x + 60, y + 3).0, [255, 255, 0, 255]);
    assert!((y + 1..y + 12).any(|j| (x..x + 50).any(|i| page.get_pixel(i, j)[0] < 128)));
    // Below the last row the page takes the body's fill, also behind the
    // caption: here from y=80, under a 4 pt row.
    let mut short = summaries.clone();
    short.parts = vec![
        Part {
            part_type: 1,
            height: 76.0,
            ..Default::default()
        },
        Part {
            part_type: 4,
            top: 76.0,
            height: 4.0,
            style: crossing.parts[1].style.clone(),
            ..Default::default()
        },
    ];
    short.objects.root = vec![2];
    short.objects.objects = vec![label(
        2,
        "Below",
        rect(410.0, 75.0, 90.0, 20.0),
        12.0,
        false,
    )];
    let report = render(&short).unwrap();
    let page = raster(&report.bytes, 0);
    let y = report.plan.paper.margins.top as u32 + 80;
    assert_eq!(page.get_pixel(x + 60, y + 3).0, [255, 255, 0, 255]);
    assert!((y..y + 12).any(|j| (x..x + 50).any(|i| page.get_pixel(i, j)[0] < 128)));
    // A frame up to 2 pt below its part prints, cut at the part's edge, at
    // the bottom of the printable area too: a total below a trailing grand
    // summary, and a label below the last of two rows. A third point
    // leaves the total out. A repeating field prints or is left out whole.
    let at_bottom = |layout: &Layout, records, text: &str| {
        let report = crate::report::render_pdf(
            layout,
            records,
            om_layout::pagination::PageSize::default(),
            &[],
            |o, _| match o.field_obj.as_ref().and_then(|f| f.field_spec.as_ref()) {
                Some(spec) => Ok(format!("Value{}", spec.repetition)),
                None => Ok(o.text.clone().unwrap()),
            },
        )
        .unwrap();
        text_origins(&String::from_utf8_lossy(&report.bytes), 1, text).len()
    };
    let mut bottom = short.clone();
    bottom.parts = vec![
        Part {
            part_type: 4,
            height: 696.0,
            ..Default::default()
        },
        Part {
            part_type: 6,
            top: 696.0,
            height: 24.0,
            ..Default::default()
        },
    ];
    bottom.objects.objects = vec![label(
        2,
        "Total",
        rect(12.0, 705.0, 200.0, 17.0),
        12.0,
        false,
    )];
    assert_eq!(at_bottom(&bottom, 1, "Total"), 1);
    bottom.objects.objects[0].bounds = Some(rect(12.0, 706.0, 200.0, 17.0));
    assert_eq!(at_bottom(&bottom, 1, "Total"), 0);
    bottom.parts = vec![Part {
        part_type: 4,
        height: 360.0,
        ..Default::default()
    }];
    bottom.objects.objects = vec![label(
        2,
        "Date",
        rect(12.0, 341.0, 200.0, 20.0),
        12.0,
        false,
    )];
    assert_eq!(at_bottom(&bottom, 2, "Date"), 2);
    bottom.parts[0].height = 720.0;
    for (top, printed) in [(662.0, 1), (680.0, 0)] {
        let mut cells = field(2, 14, rect(12.0, top, 100.0, 60.0));
        cells.field_obj.as_mut().unwrap().num_of_reps = 2;
        bottom.objects.objects = vec![cells];
        assert_eq!(at_bottom(&bottom, 1, "Value1"), printed);
        assert_eq!(at_bottom(&bottom, 1, "Value2"), printed);
    }
    // A header object ending 2 pt below its part prints, but leaves no ink
    // in the bottom margin: under a title header that fills the printable
    // area, and under a header ending 1 pt above its bottom.
    for (part_type, height) in [(0, 720.0), (1, 719.0)] {
        bottom.parts = vec![
            Part {
                part_type,
                height,
                ..Default::default()
            },
            Part {
                part_type: 4,
                top: height,
                height: 1.0,
                ..Default::default()
            },
        ];
        bottom.objects.objects = vec![LayoutObject {
            id: 2,
            object_type: 5,
            bounds: Some(rect(20.0, height - 18.0, 100.0, 20.0)),
            style: Some(style(
                12.0,
                false,
                Some(Color {
                    blue: 1.0,
                    alpha: 1.0,
                    ..Default::default()
                }),
            )),
            ..Default::default()
        }];
        let report = render(&bottom).unwrap();
        let page = raster(&report.bytes, 0);
        let x = report.plan.paper.margins.left as u32 + 54;
        let edge = (report.plan.paper.height - report.plan.paper.margins.bottom) as u32;
        assert_eq!(page.get_pixel(x, edge - 1).0, [0, 0, 255, 255]);
        assert_eq!(page.get_pixel(x, edge).0, [255, 255, 255, 255]);
        assert_eq!(page.get_pixel(x, edge + 1).0, [255, 255, 255, 255]);
    }
    let name = layout
        .objects
        .objects
        .iter_mut()
        .find(|o| o.id == 3)
        .unwrap();
    name.flags |= om_layout::sliding::UP;
    name.bounds = Some(rect(12.0, 86.0, 30.0, 20.0));
    assert!(render(&layout).unwrap_err().message.contains("overflows"));
    layout.parts[1].part_type = 3;
    assert!(crate::report::render_pdf(
        &layout,
        1,
        om_layout::pagination::PageSize::default(),
        &[],
        |_, _| Ok(String::new())
    )
    .is_err());
}

/// An ordinary button and a group print as Browse draws them: the group's
/// members at its origin, in `childkey` order over its own frame, and a
/// button's icon left of its label. Other icon placements, sliding grouped
/// objects, other containers and objects inside anything but a group still
/// refuse the report (#263).
#[test]
fn buttons_and_groups_print_and_other_containers_stay_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let render = |layout: &Layout| {
        crate::report::render_pdf(
            layout,
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |o, _| Ok(o.text.clone().unwrap_or_else(|| "Ada".into())),
        )
    };
    let layout = button_group_document().layout;
    let report = render(&layout).unwrap();
    std::fs::write(output.join("buttons-groups.pdf"), &report.bytes).unwrap();
    let page = raster(&report.bytes, 0);
    page.save(output.join("buttons-groups-page-1.png")).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    let [(_, button_x, button_y)] = text_origins(&pdf, 1, "Print button")[..] else {
        panic!("the button's label prints once");
    };
    let [(_, caption_x, caption_y)] = text_origins(&pdf, 1, "Grouped caption")[..] else {
        panic!("the grouped caption prints once");
    };
    // The caption is at the group's origin (12, 120) plus its own (10, 16);
    // the button at (300, 120). Both texts sit 1 point in from the left; a
    // button's label is 2 points below its top and a text object's 1
    // (layout-model.md 6.5). PDF y grows upwards.
    let margins = &report.plan.paper.margins;
    assert!(
        (caption_x - (margins.left + 22.0 + 1.0)).abs() < 0.01,
        "{caption_x}"
    );
    assert!(
        (button_x - (margins.left + 300.0 + 1.0)).abs() < 0.01,
        "{button_x}"
    );
    // Inter's 12-point ascent, 11.6 points, rounds to a 12-point baseline.
    let baseline = |top: f64| 792.0 - (margins.top + top + 12.0);
    assert!(
        (caption_y - baseline(136.0 + 1.0)).abs() < 0.01,
        "{caption_y}"
    );
    assert!(
        (button_y - baseline(120.0 + 2.0)).abs() < 0.01,
        "{button_y}"
    );
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    let near = |p: image::Rgba<u8>, rgb: [f64; 3]| {
        (0..3).all(|i| (f64::from(p[i]) - rgb[i] * 255.0).abs() <= 3.0)
    };
    // The group's type 6 backdrop has 12 pt corners and a 2 pt border.
    // Across its top-left arc the page gives way to the stroke, then the fill.
    assert!(near(pixel(12.0, 120.0), [1.0, 1.0, 1.0]));
    assert!(near(pixel(16.0, 124.0), [0.2, 0.4, 0.8]));
    assert!(
        near(pixel(19.0, 127.0), [0.85, 0.92, 0.85]),
        "{:?}",
        pixel(19.0, 127.0)
    );
    assert!(
        near(pixel(450.0, 148.0), [0.8, 0.85, 0.95]),
        "{:?}",
        pixel(450.0, 148.0)
    );
    // The button's corners are rounded (8 pt): its bottom-left corner pixel is
    // the page's white, a pixel inside that arc, clear of the label, is its fill, and
    // its top edge is its border, drawn inside the bounds.
    assert!(
        near(pixel(300.0, 151.0), [1.0, 1.0, 1.0]),
        "{:?}",
        pixel(300.0, 151.0)
    );
    assert!(
        near(pixel(303.0, 148.0), [0.8, 0.85, 0.95]),
        "{:?}",
        pixel(303.0, 148.0)
    );
    let border = pixel(380.0, 120.0);
    assert!(border[0] < 120 && border[2] > 120, "{border:?}");
    // The caption (group origin plus 10, 16) is drawn over its backdrop:
    // some pixel in its box is ink, not the backdrop's green.
    let ink = (22..242).any(|x| {
        (136..160).any(|y| {
            let p = pixel(f64::from(x), f64::from(y));
            p[0] < 100 && p[1] < 100 && p[2] < 100
        })
    });
    assert!(ink, "the grouped caption is hidden under its backdrop");
    // Quarter-turn the same text back to horizontal and compare the
    // ink, including its reading direction, in the two frames.
    let mut horizontal = layout.clone();
    let side = horizontal
        .objects
        .objects
        .iter_mut()
        .find(|o| o.id == 31)
        .unwrap();
    side.bounds = Some(rect(462.0, 140.0, 56.0, 16.0));
    side.style = Some(style(10.0, false, None));
    let reference = raster(&render(&horizontal).unwrap().bytes, 0);
    let mut dark = 0;
    let mut matched = 0;
    for y in 0..16 {
        for x in 0..56 {
            let p =
                reference.get_pixel(margins.left as u32 + 462 + x, margins.top as u32 + 140 + y);
            if p[0] < 100 {
                dark += 1;
                if pixel(482.0 + f64::from(y), 175.0 - f64::from(x))[0] < 160 {
                    matched += 1;
                }
            }
        }
    }
    assert!(dark > 20 && matched * 10 >= dark * 9, "{matched}/{dark}");
    // Local property 613, the turn Browse also draws.
    let turn = |o: &mut LayoutObject, value: i32| {
        let style = o.style.as_mut().unwrap().local_styles.as_mut().unwrap();
        style.components[0].properties.push(Property {
            id: 613,
            int: Some(value),
            ..Default::default()
        });
    };
    // A half turn (1800) shows the same text upside down in its frame.
    let mut upside_down = horizontal.clone();
    turn(
        upside_down
            .objects
            .objects
            .iter_mut()
            .find(|o| o.id == 31)
            .unwrap(),
        1800,
    );
    let turned = raster(&render(&upside_down).unwrap().bytes, 0);
    let (left, top) = (margins.left as u32, margins.top as u32);
    let mut matched = 0;
    for y in 0..16 {
        for x in 0..56 {
            if reference.get_pixel(left + 462 + x, top + 140 + y)[0] < 100
                && turned.get_pixel(left + 517 - x, top + 155 - y)[0] < 160
            {
                matched += 1;
            }
        }
    }
    assert!(matched * 10 >= dark * 9, "{matched}/{dark}");

    let refuse = |layout: &Layout| render(layout).unwrap_err().message;
    let edited = |id: u64, change: &dyn Fn(&mut LayoutObject)| {
        let mut layout = button_group_document().layout;
        change(
            layout
                .objects
                .objects
                .iter_mut()
                .find(|o| o.id == id)
                .unwrap(),
        );
        layout
    };
    let sliding = edited(31, &|o| o.flags |= om_layout::sliding::UP);
    assert!(refuse(&sliding).contains("rotation"));
    // An icon with display type 4, Button Setup's "Icon at left, text at
    // right" (Add Assignee's button in the Tasks starter), prints left of the
    // label as Browse paints it: 16 points square, centered 6 + 8 points from
    // the frame's left edge, tinted with the frame's border color, the label
    // 16 + 10 points further right.
    let icon = |key: u64, display: i32| {
        move |o: &mut LayoutObject| {
            let button = o.button.as_mut().unwrap();
            (button.library_key, button.icon_size, button.display_type) = (key, 16, display);
        }
    };
    let mut iconic = edited(30, &icon(7, 4));
    iconic.library_images.insert(
        7,
        om_layout::LibraryImage {
            format: om_layout::LibraryImageFormat::Svg,
            data: br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect class="fm_fill" width="16" height="16"/></svg>"#.to_vec(),
        },
    );
    let report = render(&iconic).unwrap();
    std::fs::write(output.join("button-icon.pdf"), &report.bytes).unwrap();
    let page = raster(&report.bytes, 0);
    page.save(output.join("button-icon-page-1.png")).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    let [(_, label_x, label_y)] = text_origins(&pdf, 1, "Print button")[..] else {
        panic!("the button's label prints once");
    };
    assert!((label_x - button_x - 26.0).abs() < 0.01 && (label_y - button_y).abs() < 0.01);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    // The square is (306, 128) to (322, 144); left of it, the button's fill.
    for (x, y) in [(308.0, 130.0), (314.0, 136.0), (320.0, 142.0)] {
        assert!(near(pixel(x, y), [0.2, 0.3, 0.6]), "{:?}", pixel(x, y));
    }
    assert!(
        near(pixel(303.0, 136.0), [0.8, 0.85, 0.95]),
        "{:?}",
        pixel(303.0, 136.0)
    );
    assert!(
        near(pixel(324.0, 136.0), [0.8, 0.85, 0.95]),
        "{:?}",
        pixel(324.0, 136.0)
    );
    // Display type 1, Button Setup's "Image only" (Task Details' Add Assignee
    // in the Tasks starter), prints its icon alone, centered in the frame,
    // without the label the object stores, as FileMaker Pro 26 prints it
    // (#536).
    let mut alone = edited(30, &icon(7, 1));
    alone.library_images = iconic.library_images.clone();
    let report = render(&alone).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    assert!(text_origins(&pdf, 1, "Print button").is_empty());
    let page = raster(&report.bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    // The frame is (300, 120) to (460, 152): the square is (372, 128) to
    // (388, 144), and the fill shows where the left icon was.
    assert!(
        near(pixel(380.0, 136.0), [0.2, 0.3, 0.6]),
        "{:?}",
        pixel(380.0, 136.0)
    );
    assert!(
        near(pixel(314.0, 136.0), [0.8, 0.85, 0.95]),
        "{:?}",
        pixel(314.0, 136.0)
    );
    // Icons and labels go where Browse puts them (`paint_label_icon`,
    // #2410). A labeled button first reserves its inner border's padding:
    // here 25 points at the left (component 2, property 104), as in
    // Browse's comparison (#1922). The stored inset replaces the usual 6
    // points at the icon's edge and the label's 1-point inset at that side.
    // With the icon at the left (4) the square is (325, 128) to
    // (341, 144) and the label starts 4 points past it; with the icon at
    // the right (5) the square is 6 points in from the right edge, (438,
    // 128) to (454, 144), and the label starts at the padding.
    let padded = |display: i32| {
        move |o: &mut LayoutObject| {
            icon(7, display)(o);
            let style = o.style.as_mut().unwrap().local_styles.as_mut().unwrap();
            style.components.push(om_layout::style::ComponentStyle {
                component: 2,
                state: 1,
                properties: vec![Property {
                    id: 104,
                    length: Some(om_layout::Length {
                        value: 25.0,
                        unit: 6,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
    };
    for (display, label, square, beside) in [
        (4, 345.0, 333.0, [322.0, 343.0]),
        (5, 325.0, 446.0, [436.0, 456.0]),
    ] {
        let mut layout = edited(30, &padded(display));
        layout.library_images = iconic.library_images.clone();
        let report = render(&layout).unwrap();
        let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
        let [(_, x, y)] = text_origins(&pdf, 1, "Print button")[..] else {
            panic!("the button's label prints once");
        };
        assert!(
            (x - margins.left - label).abs() < 0.01 && (y - button_y).abs() < 0.01,
            "{display}: {x}, {y}"
        );
        let page = raster(&report.bytes, 0);
        let pixel =
            |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
        for (x, y) in [
            (square - 6.0, 130.0),
            (square, 136.0),
            (square + 6.0, 142.0),
        ] {
            assert!(
                near(pixel(x, y), [0.2, 0.3, 0.6]),
                "{display}: {:?}",
                pixel(x, y)
            );
        }
        for x in beside {
            let p = pixel(x, 136.0);
            assert!(near(p, [0.8, 0.85, 0.95]), "{display} at {x}: {p:?}");
        }
    }
    // Above (2) or below (3) its label, the icon is centered across the
    // frame and the pair down it, 8 points apart, the label's box as high
    // as its line: in a 64-point frame the baselines are 24 points apart
    // (the icon's side and the gap). Each box starts 2 points above the
    // first baseline, 12 points down, and ends the font's descent `d` below
    // it, so the pair is 38 + `d` high and the icon's center is 30 points
    // above the first baseline, or 16 + `d` below the second.
    let stacked = |display: i32| {
        let mut layout = edited(30, &|o| {
            icon(7, display)(o);
            o.bounds = Some(rect(300.0, 120.0, 160.0, 64.0));
        });
        layout.library_images = iconic.library_images.clone();
        let report = render(&layout).unwrap();
        let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
        let [(_, x, y)] = text_origins(&pdf, 1, "Print button")[..] else {
            panic!("the button's label prints once");
        };
        assert!((x - button_x).abs() < 0.01, "{display}: {x}");
        (792.0 - margins.top - y, raster(&report.bytes, 0))
    };
    let ((above, above_page), (below, below_page)) = (stacked(2), stacked(3));
    let descent = 2.0 * (171.0 - above);
    assert!(
        (above - below - 24.0).abs() < 0.01 && (2.0..4.0).contains(&descent),
        "{above}, {below}"
    );
    for (page, center) in [
        (&above_page, above - 30.0),
        (&below_page, below + 16.0 + descent),
    ] {
        let pixel =
            |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
        for (x, y, rgb) in [
            (380.0, center, [0.2, 0.3, 0.6]),
            (374.0, center - 6.0, [0.2, 0.3, 0.6]),
            (386.0, center + 6.0, [0.2, 0.3, 0.6]),
            (380.0, center - 10.0, [0.8, 0.85, 0.95]),
            (380.0, center + 10.0, [0.8, 0.85, 0.95]),
            (370.0, center, [0.8, 0.85, 0.95]),
        ] {
            assert!(near(pixel(x, y), rgb), "{center} at {y}: {:?}", pixel(x, y));
        }
    }
    // Turned, the pair turns with the frame: a 64 by 130 frame at (360, 84)
    // is laid out 130 by 64 about its center (392, 149), and at 900 the
    // icon above the label goes to the left, centered 11 + `d` / 2 points
    // left of the center.
    let mut layout = edited(30, &|o| {
        icon(7, 2)(o);
        o.bounds = Some(rect(360.0, 84.0, 64.0, 130.0));
        turn(o, 900);
    });
    layout.library_images = iconic.library_images.clone();
    let page = raster(&render(&layout).unwrap().bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    let center = 392.0 - 11.0 - descent / 2.0;
    for (x, y, rgb) in [
        (center, 149.0, [0.2, 0.3, 0.6]),
        (center - 6.0, 143.0, [0.2, 0.3, 0.6]),
        (center - 10.0, 149.0, [0.8, 0.85, 0.95]),
        (center, 160.0, [0.8, 0.85, 0.95]),
    ] {
        assert!(near(pixel(x, y), rgb), "900 at {x}, {y}: {:?}", pixel(x, y));
    }
    // A frame too narrow for a label beside its icon prints the icon
    // alone, where Browse shows no label: its 6-point inset shrinks to the
    // 4 points the icon leaves, and the label would start past the frame.
    let mut narrow = edited(30, &|o| {
        icon(7, 4)(o);
        o.bounds = Some(rect(300.0, 120.0, 20.0, 32.0));
    });
    narrow.library_images = iconic.library_images.clone();
    let report = render(&narrow).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    assert!(text_origins(&pdf, 1, "Print button").is_empty());
    // The page's shown strings, hex or literal.
    let shown = |pdf: &str| {
        pdf.split("endstream")
            .next()
            .unwrap()
            .matches(" Tj")
            .count()
    };
    let unlabeled = shown(&pdf);
    let page = raster(&report.bytes, 0);
    let p = *page.get_pixel((margins.left + 312.0) as u32, (margins.top + 136.0) as u32);
    assert!(near(p, [0.2, 0.3, 0.6]), "{p:?}");
    // So does a 32-point type 4 button whose label's text has no room. Its
    // inner right padding (component 2, property 102) leaves the label a
    // box 1 point wide at 5 points, which the label's 1-point print inset
    // uses up, and 2 points wide at 4, which 2 points of text left padding
    // (component 3, property 104) use up, as in Browse. With 4 points of
    // padding alone the label prints, a letter a line, cut to its box.
    let pad = |o: &mut LayoutObject, component: i32, id: i32, value: f64| {
        let style = o.style.as_mut().unwrap().local_styles.as_mut().unwrap();
        style.components.push(om_layout::style::ComponentStyle {
            component,
            state: 1,
            properties: vec![Property {
                id,
                length: Some(om_layout::Length {
                    value,
                    unit: 6,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        });
    };
    for (right, text_left, shows) in [(4.0, 0.0, true), (5.0, 0.0, false), (4.0, 2.0, false)] {
        let mut layout = edited(30, &|o| {
            icon(7, 4)(o);
            o.bounds = Some(rect(300.0, 120.0, 32.0, 32.0));
            pad(o, 2, 102, right);
            pad(o, 3, 104, text_left);
        });
        layout.library_images = iconic.library_images.clone();
        let report = render(&layout).unwrap();
        let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
        assert_eq!(shown(&pdf) > unlabeled, shows, "{right}, {text_left}");
        let page = raster(&report.bytes, 0);
        let p = *page.get_pixel((margins.left + 314.0) as u32, (margins.top + 136.0) as u32);
        assert!(near(p, [0.2, 0.3, 0.6]), "{right}, {text_left}: {p:?}");
    }
    // A turned button prints as Browse draws it (#2365): laid out upright
    // with its frame's width and height exchanged for a quarter turn, then
    // its label and icon turned about the frame's center, 900
    // counterclockwise and 2700 clockwise. Its icon fills its left half.
    let turned = |value: i32, bounds: &om_layout::Rect| {
        let mut layout = edited(30, &|o| {
            icon(7, 4)(o);
            o.bounds = Some(bounds.clone());
            turn(o, value);
        });
        layout.library_images.insert(
            7,
            om_layout::LibraryImage {
                format: om_layout::LibraryImageFormat::Svg,
                data: br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect class="fm_fill" width="8" height="16"/></svg>"#.to_vec(),
            },
        );
        layout
    };
    let (left, top) = (margins.left, 792.0 - margins.top);
    // A 32 by 130 frame at (360, 84) is laid out 130 by 32 about its center
    // (376, 149): the label's text starts at 338 with its baseline at 147,
    // and the icon's square is centered at (325, 149), which the turn takes
    // to the bottom (900) or the top (2700) of the frame. Its filled half
    // goes below or above.
    for (value, at, filled, plain) in [(900, 200.0, 205.0, 195.0), (2700, 98.0, 93.0, 103.0)] {
        let report = render(&turned(value, &rect(360.0, 84.0, 32.0, 130.0))).unwrap();
        let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
        let [(_, x, y)] = text_origins(&pdf, 1, "Print button")[..] else {
            panic!("the turned label prints once");
        };
        assert!((x - left - 338.0).abs() < 0.01 && (y - top + 147.0).abs() < 0.01);
        let (cx, cy, s) = (
            left + 376.0,
            top - 149.0,
            if value == 900 { 1.0 } else { -1.0 },
        );
        let expected = [0.0, s, -s, 0.0, cx + s * cy, cy - s * cx];
        let matrix = text_turn(&pdf, "Print button");
        assert!(
            (0..6).all(|i| (matrix[i] - expected[i]).abs() < 0.01),
            "{matrix:?}"
        );
        let page = raster(&report.bytes, 0);
        let pixel =
            |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
        for (x, y, rgb) in [
            (376.0, filled, [0.2, 0.3, 0.6]),
            (376.0, plain, [0.8, 0.85, 0.95]),
            (376.0, at + 10.0, [0.8, 0.85, 0.95]),
            (376.0, at - 10.0, [0.8, 0.85, 0.95]),
        ] {
            assert!(near(pixel(x, y), rgb), "{value} at {y}: {:?}", pixel(x, y));
        }
    }
    // A half turn keeps the frame: the label prints upside down about the
    // center (380, 136), and the icon's filled half is on its right.
    let report = render(&turned(1800, &rect(300.0, 120.0, 160.0, 32.0))).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    let [(_, x, y)] = text_origins(&pdf, 1, "Print button")[..] else {
        panic!("the turned label prints once");
    };
    assert!((x - label_x).abs() < 0.01 && (y - label_y).abs() < 0.01);
    let (cx, cy) = (left + 380.0, top - 136.0);
    let expected = [-1.0, 0.0, 0.0, -1.0, 2.0 * cx, 2.0 * cy];
    let matrix = text_turn(&pdf, "Print button");
    assert!(
        (0..6).all(|i| (matrix[i] - expected[i]).abs() < 0.01),
        "{matrix:?}"
    );
    let page = raster(&report.bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    assert!(near(pixel(450.0, 136.0), [0.2, 0.3, 0.6]));
    assert!(near(pixel(442.0, 136.0), [0.8, 0.85, 0.95]));
    // Other angles, a turned group and a turned button that slides refuse.
    assert!(refuse(&edited(30, &|o| turn(o, 450))).contains("rotation"));
    assert!(refuse(&edited(20, &|o| {
        o.style = Some(style(12.0, false, None));
        turn(o, 900);
    }))
    .contains("rotation"));
    assert!(refuse(&edited(30, &|o| {
        turn(o, 900);
        o.flags |= om_layout::sliding::UP;
    }))
    .contains("rotation"));
    // An icon by another display type, and a missing icon, refuse.
    let mut placed = edited(30, &icon(7, 6));
    placed.library_images = iconic.library_images.clone();
    assert_eq!(
        refuse(&placed),
        "Report button 30 places its icon by display type 6; only display types 1 to 5 print"
    );
    assert_eq!(
        refuse(&edited(30, &icon(8, 1))),
        "The icon of report button 30 (library image 8) is missing"
    );
    // Also when the inner padding leaves it no room to print.
    assert_eq!(
        refuse(&edited(30, &|o| {
            icon(8, 4)(o);
            pad(o, 2, 102, 160.0);
        })),
        "The icon of report button 30 (library image 8) is missing"
    );
    // Rounded corners print only when all four share an absolute radius.
    let corners = |o: &mut LayoutObject, change: &dyn Fn(&mut om_layout::Length, i32)| {
        let style = o.style.as_mut().unwrap().local_styles.as_mut().unwrap();
        for p in &mut style.components[0].properties {
            if (32..=35).contains(&p.id) {
                change(p.length.as_mut().unwrap(), p.id);
            }
        }
    };
    assert_eq!(
        refuse(&edited(21, &|o| corners(o, &|length, id| if id == 33 {
            length.value = 0.0;
        }))),
        "Report object 21 has corners of different radii; only equal corners print"
    );
    assert_eq!(
        refuse(&edited(30, &|o| corners(o, &|length, _| length.unit = 1))),
        "Report object 30 has an elliptical corner or a corner radius in a relative unit or an \
         automatic value; only circular absolute radii print"
    );
    // A stroke whose inset collapses or reverses cannot stay inside the frame.
    assert_eq!(
        refuse(&edited(30, &|o| {
            rounded(o.style.as_mut().unwrap(), 8.0, 6, 40.0, BLUE);
        })),
        "A rounded report frame's border is too wide for its bounds"
    );
    assert_eq!(
        refuse(&edited(22, &|o| o.flags |= om_layout::sliding::UP)),
        "Report object 22 slides up in a group; sliding groups is unsupported"
    );
    assert_eq!(
        refuse(&edited(20, &|o| {
            o.object_type = 14;
            o.group = None;
            o.popover_button = Some(Default::default());
        })),
        "Unsupported report object or calculation: 20 (PopoverButton)"
    );
    // The same members under a rectangle are not a group's: refused, not
    // dropped from the page.
    assert_eq!(
        refuse(&edited(20, &|o| {
            o.object_type = 5;
            o.group = None;
        })),
        "Nested report objects are unsupported"
    );
}

/// A tab control prints its front panel, the default one, as Browse first
/// shows it (#263): the panel and what it holds, then every tab over it,
/// the front one in its active state. Another panel's objects neither print
/// nor refuse the report.
#[test]
fn tab_controls_print_their_front_panel_and_tabs() {
    let gray = Color {
        red: 0.8,
        green: 0.8,
        blue: 0.8,
        alpha: 1.0,
    };
    let blue = Color {
        red: 0.8,
        green: 0.9,
        blue: 1.0,
        alpha: 1.0,
    };
    let panel_style = || ObjectStyle {
        local_styles: Some(StyleSet {
            components: [(1, gray), (7, blue)]
                .into_iter()
                .map(|(state, color)| om_layout::style::ComponentStyle {
                    component: 1,
                    state,
                    properties: vec![Property {
                        id: 7,
                        color: Some(color),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let panel = |id: u64, name: &str, left: i32, children: Vec<u64>| LayoutObject {
        id,
        object_type: 12,
        parent: Some(50),
        bounds: Some(rect(0.0, 0.0, 400.0, 150.0)),
        text: Some(name.into()),
        tab_panel: Some(om_layout::TabPanelObject {
            tab_left_edge: left,
            tab_width: 100,
            ..Default::default()
        }),
        style: Some(panel_style()),
        children,
        ..Default::default()
    };
    let control = LayoutObject {
        id: 50,
        object_type: 11,
        bounds: Some(rect(20.0, 20.0, 400.0, 150.0)),
        tab: Some(om_layout::TabObject {
            tab_height: 30,
            default_panel_key: 52,
            ..Default::default()
        }),
        children: vec![51, 52],
        ..Default::default()
    };
    let mut alpha = label(
        53,
        "Alpha content",
        rect(10.0, 40.0, 200.0, 20.0),
        12.0,
        false,
    );
    alpha.parent = Some(51);
    let mut beta = label(
        54,
        "Beta content",
        rect(10.0, 40.0, 200.0, 20.0),
        12.0,
        false,
    );
    beta.parent = Some(52);
    // Hidden on the other panel: a portal reports refuse.
    let hidden = LayoutObject {
        id: 55,
        object_type: 9,
        parent: Some(51),
        bounds: Some(rect(10.0, 70.0, 200.0, 60.0)),
        portal: Some(om_layout::PortalObject {
            table_alias_key: 6,
            num_rows: 2.0,
            flags: 0x8,
            ..Default::default()
        }),
        calcs: om_layout::ObjectCalcs {
            portal_sort: Some(vec![0]),
            ..Default::default()
        },
        ..Default::default()
    };
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            table_alias_key: 5,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 200.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![50],
            objects: vec![
                control,
                panel(51, "Alpha", 0, vec![53, 55]),
                panel(52, "Beta", 100, vec![54]),
                alpha,
                beta,
                hidden,
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let paper = om_layout::pagination::PageSize::default();
    let render = |layout: &Layout| {
        crate::report::render_pdf(layout, 1, paper.clone(), &[], |o, _| {
            assert_ne!(o.id, 53, "another panel's object is never read");
            Ok(o.text.clone().unwrap_or_default())
        })
    };
    let report = render(&layout).unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::write(output.join("tab-control.pdf"), &report.bytes).unwrap();
    let page = raster(&report.bytes, 0);
    page.save(output.join("tab-control-page-1.png")).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    assert_eq!(text_origins(&pdf, 1, "Beta content").len(), 1);
    assert!(text_origins(&pdf, 1, "Alpha content").is_empty());
    // Both tabs' labels print, centered in their tabs.
    let [(_, alpha_x, _)] = text_origins(&pdf, 1, "Alpha")[..] else {
        panic!("the Alpha tab prints once");
    };
    let [(_, beta_x, _)] = text_origins(&pdf, 1, "Beta")[..] else {
        panic!("the Beta tab prints once");
    };
    let margins = &report.plan.paper.margins;
    assert!(alpha_x > margins.left + 20.0 && alpha_x < margins.left + 120.0);
    assert!(beta_x > margins.left + 120.0 && beta_x < margins.left + 220.0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    // The Alpha tab in its normal state, the front Beta tab and its panel
    // in their active state.
    assert_eq!(pixel(25.0, 25.0), image::Rgba([204, 204, 204, 255]));
    assert_eq!(pixel(125.0, 25.0), image::Rgba([204, 230, 255, 255]));
    assert_eq!(pixel(300.0, 120.0), image::Rgba([204, 230, 255, 255]));
    // The front panel's own unsupported objects still refuse.
    let mut front = layout.clone();
    front.objects.objects[5].parent = Some(52);
    front.objects.objects[1].children = vec![53];
    front.objects.objects[2].children = vec![54, 55];
    assert_eq!(
        render(&front).unwrap_err().message,
        "Report portal 55 has an unsupported sort order or filter"
    );

    // Tabs keep their panel's equal corner radii, as Browse draws them:
    // the Alpha tab's top-left corner is the page's white.
    let mut rounded = layout.clone();
    for panel in &mut rounded.objects.objects[1..=2] {
        for component in &mut panel
            .style
            .as_mut()
            .unwrap()
            .local_styles
            .as_mut()
            .unwrap()
            .components
        {
            component.properties.extend((32..=35).map(|id| Property {
                id,
                length: Some(om_layout::Length {
                    value: 10.0,
                    unit: 6,
                    ..Default::default()
                }),
                ..Default::default()
            }));
        }
    }
    let report = render(&rounded).unwrap();
    let page = raster(&report.bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    assert_eq!(pixel(20.5, 20.5), image::Rgba([255; 4]));
    assert_eq!(pixel(70.0, 30.0), image::Rgba([204, 204, 204, 255]));

    // Save Records as PDF prints the panel the window shows: Alpha, picked
    // in Browse, rather than the default Beta.
    let path = output.join("tab-control-window.pdf");
    let mut shown = layout.clone();
    shown.id = 1;
    shown.objects.objects.truncate(5);
    shown.objects.objects[1].children = vec![53];
    let mut c = client(vec![
        self::pdf(&crate::scripting::files::file_line(&path), false),
        exit("Get ( LastError )"),
    ]);
    c.server.lock().unwrap().refresh_render = Some(RenderLayout {
        layout: shown,
        field_bindings: Default::default(),
    });
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        panels: [((1, 50), 51)].into(),
        ..Default::default()
    });
    assert_eq!(
        c.result(),
        "0",
        "{:?}",
        crate::scripting::host::last_failure()
    );
    let saved = std::fs::read(&path).unwrap();
    let pdf = String::from_utf8_lossy(&saved).into_owned();
    // Nine records, one body a page: the first page's body shows Alpha's.
    assert!(!text_origins(&pdf, 1, "Alpha content").is_empty());
    assert!(text_origins(&pdf, 1, "Beta content").is_empty());
}

/// An ordinary field and each related row share the same custom list,
/// while their checked items come from their own field values.
#[test]
fn checkbox_sets_print_the_list_and_mark_each_records_choices() {
    use crate::report::{self, ContentContext, ReportContent, ReportError};
    use om_data::host::{CalcSchema, FieldDef};
    struct Rows(CalcSchema);
    impl ReportContent for Rows {
        fn text(
            &mut self,
            object: &LayoutObject,
            context: ContentContext,
        ) -> Result<String, ReportError> {
            report::object_text(object, 5, &self.0, |_| Ok(String::new()))?;
            Ok(match context.portal {
                None => "Blue\rRed",
                Some(row) if row.record == 101 => "Red",
                Some(row) if row.record == 102 => "Blue",
                _ => "",
            }
            .into())
        }
        fn checkbox_values(&self, object: &LayoutObject) -> Result<Vec<&str>, ReportError> {
            report::checkbox::values(&self.0, object)
        }
        fn portal_records(
            &mut self,
            _: &LayoutObject,
            _: ContentContext,
        ) -> Result<Option<Vec<u64>>, ReportError> {
            Ok(Some(vec![101, 102, 103]))
        }
    }
    let mut schema = CalcSchema::new("Sample", om_data::calc::Locale::en_us());
    schema.add_table(5, "Rows");
    schema.add_occurrence(5, "Rows", 5);
    schema.add_occurrence(6, "Related", 5);
    schema.add_field(
        5,
        FieldDef::data(1, "Choices", om_data::calc::ValueType::Text),
    );
    schema.add_value_list(om_data::meta::ValueList {
        id: 2,
        name: "Colors".into(),
        source: om_data::meta::ValueSource::Custom(vec!["Red\nBlue".into()]),
        options: 0,
        sort_locale: 0,
        separator: " ".into(),
    });
    let mut control = field(1, 1, rect(20., 0., 150., 40.));
    let spec = control.field_obj.as_mut().unwrap();
    spec.display_type = 3;
    spec.value_list_key = 2;
    spec.num_of_reps = 0; // Omitted in the layout.
    let mut related = control.clone();
    related.id = 3;
    related.parent = Some(2);
    let field = related.field_obj.as_mut().unwrap();
    field.num_of_reps = -1; // One horizontal repetition.
    field.field_spec.as_mut().unwrap().table_key = 6;
    let portal = LayoutObject {
        id: 2,
        object_type: 9,
        children: vec![3],
        bounds: Some(rect(0., 40., 240., 120.)),
        portal: Some(om_layout::PortalObject {
            table_alias_key: 6,
            num_rows: 3.,
            initial_row: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.,
            table_alias_key: 5,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 180.,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1, 2],
            objects: vec![control, portal, related],
            ..Default::default()
        },
        ..Default::default()
    };
    let mut rows = Rows(schema);
    let render = |layout: &Layout, rows: &mut Rows| {
        report::render_pdf_with(layout, 1, Default::default(), &[], rows)
    };
    let printed = render(&layout, &mut rows).unwrap();
    let page = raster(&printed.bytes, 0);
    let pdf = String::from_utf8_lossy(&printed.bytes);
    let margins = &printed.plan.paper.margins;
    for (label, offset, expected) in [
        ("Red", 7, [true, true, false, false]),
        ("Blue", 21, [true, false, true, false]),
    ] {
        assert_eq!(text_origins(&pdf, 1, label).len(), 4);
        for (i, checked) in expected.into_iter().enumerate() {
            let x = margins.left as u32 + 25;
            let y = margins.top as u32 + 40 * i as u32 + offset;
            assert_eq!(page.get_pixel(x, y)[0] < 180, checked, "{label} row {i}");
        }
    }
    // Preview exposes each item it draws as a read-only checkbox, top to
    // bottom, with the state its marker shows and what of it the field, its
    // portal row and the printable width leave. The labels the report
    // prepared name no node of their own: a field too narrow for its labels
    // still names its markers by their values.
    let exposed = |layout: &Layout, rows: &mut Rows| {
        use egui::accesskit::{Role, Toggled};
        use egui_kittest::kittest::{NodeT, Queryable};
        let plan = render(layout, rows).unwrap().plan;
        let scene = report::prepare_page(layout, &plan, 0, &Default::default(), rows).unwrap();
        let labels: Vec<_> = (scene.parts.iter().flat_map(|part| &part.objects))
            .filter(|object| !object.checks.is_empty())
            .map(|object| object.text.len())
            .collect();
        let preview = egui_kittest::Harness::builder()
            .with_context_setup(crate::theme::install)
            .build_ui(move |ui| crate::preview::paint(ui, &scene, &plan.paper));
        for value in ["Red", "Blue"] {
            for node in preview.query_all_by_label(value) {
                assert_eq!(node.accesskit_node().role(), Role::CheckBox, "{value}");
            }
        }
        let mut items: Vec<_> = (preview.query_all_by_role(Role::CheckBox))
            .map(|node| {
                let item = node.accesskit_node();
                assert!(item.is_disabled());
                let checked = item.toggled() == Some(Toggled::True);
                (item.label().unwrap(), checked, node.rect())
            })
            .collect();
        items.sort_by(|a, b| a.2.top().total_cmp(&b.2.top()));
        (labels, items)
    };
    let states = |items: &[(String, bool, egui::Rect)]| -> Vec<(String, bool)> {
        (items.iter()).map(|(l, c, _)| (l.clone(), *c)).collect()
    };
    let item = |label: &str, checked| (label.to_string(), checked);
    // The field holds both items, records 101 and 102 one each, 103 none.
    let expected = [
        item("Red", true),
        item("Blue", true),
        item("Red", true),
        item("Blue", false),
        item("Red", false),
        item("Blue", true),
        item("Red", false),
        item("Blue", false),
    ];
    let (labels, items) = exposed(&layout, &mut rows);
    assert_eq!((labels, states(&items)), (vec![2; 4], expected.to_vec()));
    let mut narrow = layout.clone();
    narrow.objects.objects[0].bounds = Some(rect(20., 0., 12., 40.));
    let (labels, items) = exposed(&narrow, &mut rows);
    assert_eq!(
        (labels, states(&items)),
        (vec![0, 2, 2, 2], expected.to_vec())
    );
    // Preview draws a page at 100% 16 points inside its gutter.
    let (left, top) = (16. + margins.left as f32, 16. + margins.top as f32);
    // Low in its row, the related field shows only Red there; Blue falls
    // in the next row, where record 102's checked Blue must not be read.
    let mut low = layout.clone();
    low.objects.objects[2].bounds = Some(rect(20., 28., 150., 40.));
    let (_, items) = exposed(&low, &mut rows);
    assert_eq!(
        states(&items),
        [
            item("Red", true),
            item("Blue", true),
            item("Red", true),
            item("Red", false),
            item("Red", false),
        ]
    );
    for (row, (.., bounds)) in items[2..].iter().enumerate() {
        let bottom = top + 80. + 40. * row as f32;
        let cut = (bounds.bottom() - bottom).abs() < 0.01;
        assert!(bounds.top() > bottom - 40. && cut, "{bounds:?}");
    }
    // Past the printable width, Red is cut at its edge and Blue not drawn.
    let mut wide = layout.clone();
    wide.def.as_mut().unwrap().base_width = 700.;
    wide.objects.objects[0].bounds = Some(rect(530., 0., 150., 20.));
    let (_, items) = exposed(&wide, &mut rows);
    assert_eq!(states(&items[..1]), [item("Red", true)]);
    assert_eq!(states(&items[1..]), expected[2..]);
    let edge = left + printed.plan.paper.printable_width() as f32;
    let cut = (items[0].2.right() - edge).abs() < 0.01;
    assert!(items[0].2.left() < edge && cut, "{:?}", items[0].2);
    // Denying the field, limiting the records or denying the list must
    // also guard a source that reads labels without reading field values.
    let mut access = super::print_tests::no_print_no_export();
    let om_data::host::security::SetAccess::Custom(rules) = &mut access else {
        unreachable!()
    };
    use om_data::host::privilege_set::{AccessLevel, Allow};
    rules.prints = true;
    rules.default.fields = AccessLevel::No;
    let field = &layout.objects.objects[2];
    let mut restricted = rows.0.clone();
    restricted.authenticated_account.set_access =
        Some(om_data::host::security::SetAccess::Custom(rules.clone()));
    assert_eq!(
        report::checkbox::values(&restricted, field)
            .unwrap_err()
            .code,
        3
    );
    rules.default.fields = AccessLevel::ViewOnly;
    rules.default.actions.view = Allow::Limited(Vec::new());
    restricted.authenticated_account.set_access =
        Some(om_data::host::security::SetAccess::Custom(rules.clone()));
    assert_eq!(
        report::checkbox::values(&restricted, field)
            .unwrap_err()
            .code,
        3
    );
    rules.default.actions.view = Allow::Yes;
    rules.value_lists = Default::default();
    rows.0.authenticated_account.set_access = Some(access);
    assert_eq!(render(&layout, &mut rows).unwrap_err().code, 9);
    rows.0.authenticated_account.set_access = None;
    layout.objects.objects[2]
        .field_obj
        .as_mut()
        .unwrap()
        .value_list_key = 0;
    assert_eq!(render(&layout, &mut rows).unwrap_err().code, 3);
}

/// The relationship returns both offices, but the host withholds the first.
/// The one printable row belongs to the second office, numbered 1.
#[test]
fn a_withheld_office_takes_no_space_in_a_printed_portal() {
    use om_data::host::{privilege_set::Allow, security::SetAccess};

    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("offices.pdf");
    let mut print = ScriptStep::new(43);
    print.flags = flag::NO_INTERACT;
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        var("$pdf", "Get ( LastError )"),
        print,
        exit("$pdf & \"|\" & Get ( LastError )"),
    ]);
    let fake = Arc::new(crate::printing::tests::Fake::default());
    c.session.set_print_dispatcher(fake.clone());
    let portal = LayoutObject {
        id: 40,
        object_type: 9,
        bounds: Some(rect(12.0, 90.0, 300.0, 40.0)),
        portal: Some(om_layout::PortalObject {
            table_alias_key: 7,
            num_rows: 1.0,
            initial_row: 1,
            ..Default::default()
        }),
        children: vec![41, 42],
        ..Default::default()
    };
    let mut district = field(41, 10, rect(4.0, 4.0, 140.0, 24.0));
    district.parent = Some(40);
    district
        .field_obj
        .as_mut()
        .unwrap()
        .field_spec
        .as_mut()
        .unwrap()
        .table_key = 7;
    let mut number = label(
        42,
        "Office {{RecordNumber}}",
        rect(150.0, 4.0, 140.0, 24.0),
        12.0,
        false,
    );
    number.parent = Some(40);
    let mut layout = document();
    layout.layout.objects = ObjectStore {
        root: vec![40],
        objects: vec![portal, district, number],
        ..Default::default()
    };
    {
        let mut server = c.server.lock().unwrap();
        let SetAccess::Custom(mut rules) = print_tests::no_print_no_export() else {
            unreachable!()
        };
        rules.prints = true;
        rules.exports = true;
        let mut offices = rules.default.clone();
        offices.actions.view = Allow::Limited(vec![1]);
        rules.tables.insert(vec![7], offices);
        server.set_access = Some(SetAccess::Custom(rules));
        server.pdf_rows = vec![7];
        server.report_groups = true;
        server.refresh_render = Some(layout);
    }
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(7),
        ..Default::default()
    });
    assert_eq!(
        c.result(),
        "0|0",
        "{:?}",
        crate::scripting::host::last_failure()
    );
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(fake.jobs.lock().unwrap()[0].bytes, bytes);
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(text_origins(&text, 1, "Office 1").len(), 1);
    assert_eq!(text_origins(&text, 1, "East").len(), 1);
}

/// A portal prints the rows it shows without scrolling (#263), as Browse
/// lays them out: its first-row objects in each row with a related record,
/// reading that record; each row's background in the row style, alternate
/// rows in theirs; rows without a record print their background only.
#[test]
fn portals_print_their_visible_rows_with_each_rows_record() {
    let gray = Color {
        red: 0.8,
        green: 0.8,
        blue: 0.8,
        alpha: 1.0,
    };
    let white = Color {
        red: 1.0,
        green: 1.0,
        blue: 1.0,
        alpha: 1.0,
    };
    let component = |component: i32, properties: Vec<Property>| om_layout::style::ComponentStyle {
        component,
        state: 1,
        properties,
        ..Default::default()
    };
    let fill = |color: Color| Property {
        id: 7,
        color: Some(color),
        ..Default::default()
    };
    // A frame with 1 pt top and bottom borders, white rows, gray
    // alternate rows (property 610 on).
    let mut frame = vec![Property {
        id: 610,
        int: Some(1),
        ..Default::default()
    }];
    for side in [0, 2] {
        frame.extend([
            Property {
                id: 28 + side,
                length: Some(om_layout::Length {
                    value: 1.0,
                    ..Default::default()
                }),
                ..Default::default()
            },
            Property {
                id: 24 + side,
                int: Some(5),
                ..Default::default()
            },
            Property {
                id: 20 + side,
                color: Some(Color {
                    alpha: 1.0,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ]);
    }
    let portal = LayoutObject {
        id: 40,
        object_type: 9,
        bounds: Some(rect(20.0, 20.0, 300.0, 122.0)),
        portal: Some(om_layout::PortalObject {
            table_alias_key: 6,
            num_rows: 3.0,
            initial_row: 1,
            flags: 0x101,
            ..Default::default()
        }),
        style: Some(ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![
                    component(1, frame),
                    component(12, vec![fill(white)]),
                    component(13, vec![fill(gray)]),
                ],
                ..Default::default()
            }),
            ..Default::default()
        }),
        children: vec![41],
        ..Default::default()
    };
    // In the first row (rows are 40 points), 2 points below its top.
    let mut name = field(41, 7, rect(10.0, 2.0, 200.0, 20.0));
    name.parent = Some(40);
    name.field_obj
        .as_mut()
        .unwrap()
        .field_spec
        .as_mut()
        .unwrap()
        .table_key = 6;
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            table_alias_key: 5,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 300.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![40],
            objects: vec![portal, name],
            ..Default::default()
        },
        ..Default::default()
    };
    struct Rows(Vec<u64>);
    impl crate::report::ReportContent for Rows {
        fn hidden(
            &mut self,
            _: &LayoutObject,
            context: crate::report::ContentContext,
        ) -> Result<bool, crate::report::ReportError> {
            Ok(context.portal.expect("hide evaluated in the row").number == 1)
        }

        fn text(
            &mut self,
            _: &LayoutObject,
            context: crate::report::ContentContext,
        ) -> Result<String, crate::report::ReportError> {
            let row = context.portal.expect("a portal row's object reads its row");
            assert_eq!(
                (row.occurrence, context.record),
                (6, 0),
                "the row's record, the report's record"
            );
            Ok(format!("Row {} #{}", row.record, row.number))
        }
        fn portal_records(
            &mut self,
            portal: &LayoutObject,
            _: crate::report::ContentContext,
        ) -> Result<Option<Vec<u64>>, crate::report::ReportError> {
            assert_eq!(portal.id, 40);
            Ok(Some(self.0.clone()))
        }
    }
    let paper = om_layout::pagination::PageSize::default();
    let render = |layout: &Layout, rows: Vec<u64>| {
        crate::report::render_pdf_with(layout, 1, paper.clone(), &[], &mut Rows(rows))
    };
    let report = render(&layout, vec![101, 102]).unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::write(output.join("portal.pdf"), &report.bytes).unwrap();
    let page = raster(&report.bytes, 0);
    page.save(output.join("portal-page-1.png")).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    let [(_, x1, y1)] = text_origins(&pdf, 1, "Row 101 #1")[..] else {
        panic!("the first row prints once");
    };
    let [(_, x2, y2)] = text_origins(&pdf, 1, "Row 102 #2")[..] else {
        panic!("the second row prints once");
    };
    // Rows are (122 - 2) / 3 = 40 points; PDF y grows upwards.
    assert!((x1 - x2).abs() < 0.01 && (y1 - y2 - 40.0).abs() < 0.01);
    let margins = &report.plan.paper.margins;
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    // Inside the frame (top border at y 20): row 1 white, row 2 gray, the
    // empty row 3 white, each right of the field.
    assert_eq!(pixel(300.0, 40.0), image::Rgba([255; 4]));
    assert_eq!(pixel(300.0, 80.0), image::Rgba([204, 204, 204, 255]));
    assert_eq!(pixel(300.0, 120.0), image::Rgba([255; 4]));
    let border = pixel(300.0, 20.5);
    assert!(border[0] < 100, "{border:?}");

    let original = report.bytes;

    // The saved field starts one border width above the first row and
    // crosses its right edge. Keep the same text origin and pitch, even
    // in the half row where it also crosses the bottom of the portal.
    let mut clipped = layout.clone();
    let frame = &mut clipped.objects.objects[0];
    frame.bounds = Some(rect(20.0, 0.0, 300.0, 102.0));
    frame.portal.as_mut().unwrap().num_rows = 2.5;
    let child = &mut clipped.objects.objects[1];
    child.bounds = Some(rect(10.0, -1.0, 300.0, 32.0));
    child.style = Some(style(12.0, false, Some(gray)));
    let report = render(&clipped, vec![101, 102, 103, 104]).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes);
    let [(_, x3, y3)] = text_origins(&pdf, 1, "Row 103 #3")[..] else {
        panic!("the last visible row prints once");
    };
    assert!((x3 - x1).abs() < 0.01 && (y1 - y3 - 57.0).abs() < 0.01);
    assert!(text_origins(&pdf, 1, "Row 104 #4").is_empty());
    let page = raster(&report.bytes, 0);
    page.save(output.join("portal-clipped.png")).unwrap();
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    assert!(pixel(300.0, 0.0)[0] < 100);
    // Row 2's field starts at y = 40. Its fill must stop at the row
    // boundary (41), leaving the last point of the first row white.
    assert_eq!(pixel(300.0, 40.0), image::Rgba([255; 4]));
    assert_eq!(pixel(318.0, 99.0), image::Rgba([204, 204, 204, 255]));
    assert_eq!(pixel(322.0, 99.0), image::Rgba([255; 4]));
    assert_eq!(pixel(318.0, 103.0), image::Rgba([255; 4]));

    // In a header, such a child is not a header caption placed against
    // the first body row: the header ends at 40, its portal fills 20-40,
    // the child runs from 30 to 70 and the body row ends at 60. Its row
    // (21-39) still cuts it.
    let mut headed = layout.clone();
    headed.parts = vec![
        Part {
            part_type: 1,
            top: 0.0,
            height: 40.0,
            ..Default::default()
        },
        Part {
            part_type: 4,
            top: 40.0,
            height: 20.0,
            ..Default::default()
        },
    ];
    let frame = &mut headed.objects.objects[0];
    frame.bounds = Some(rect(20.0, 20.0, 300.0, 20.0));
    frame.portal.as_mut().unwrap().num_rows = 1.0;
    let child = &mut headed.objects.objects[1];
    child.bounds = Some(rect(10.0, 10.0, 200.0, 40.0));
    child.style = Some(style(12.0, false, Some(gray)));
    let page = raster(&render(&headed, vec![101]).unwrap().bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    assert_eq!(pixel(200.0, 35.0), image::Rgba([204, 204, 204, 255]));
    assert_eq!(pixel(200.0, 50.0), image::Rgba([255; 4]));

    // Hiding the first field removes its text without closing the row.
    let mut hidden = layout.clone();
    let field = &mut hidden.objects.objects[1];
    field.flags |= 0x4;
    field.calcs.hide = Some(conditional_formula("Get ( RecordNumber ) = 1"));
    let report = render(&hidden, vec![101, 102]).unwrap();
    let text = String::from_utf8_lossy(&report.bytes);
    assert!(text_origins(&text, 1, "Row 101 #1").is_empty());
    assert_eq!(text_origins(&text, 1, "Row 102 #2"), [(0, x2, y2)]);

    // An unreadable sort order, an object beside the row, and a source
    // that reads no related records refuse.
    let refuse = |layout: &Layout| render(layout, vec![101]).unwrap_err().message;
    let mut sorted = layout.clone();
    sorted.objects.objects[0].portal.as_mut().unwrap().flags |= 0x8;
    sorted.objects.objects[0].calcs.portal_sort = Some(vec![0]);
    assert_eq!(
        refuse(&sorted),
        "Report portal 40 has an unsupported sort order or filter"
    );
    let mut low = layout.clone();
    low.objects.objects[1].bounds = Some(rect(10.0, 2.0, 200.0, 0.0));
    render(&low, vec![101]).unwrap();
    low.objects.objects[1].bounds = Some(rect(10.0, 30.0, 200.0, 20.0));
    render(&low, vec![101]).unwrap();
    // Keep the visible field. A second field starting at the next row
    // and a label farther down must leave the original PDF unchanged.
    let mut extra = layout.clone();
    let mut second = extra.objects.objects[1].clone();
    second.id = 43;
    second.bounds = Some(rect(10.0, 40.0, 200.0, 20.0));
    let mut below = label(42, "Below", rect(120.0, 85.0, 220.0, 15.0), 12.0, false);
    below.parent = Some(40);
    extra.objects.objects[0].children.extend([43, 42]);
    extra.objects.objects.extend([second, below]);
    let omitted = render(&extra, vec![101, 102]).unwrap();
    assert_eq!(omitted.bytes, original);
    // The label extends to the right of the portal. We do not know
    // whether it still holds back a slider below that edge.
    let mut slider = label(44, "Next", rect(330.0, 155.0, 80.0, 20.0), 12.0, false);
    slider.flags |= om_layout::sliding::UP | om_layout::sliding::DIRECTLY_ABOVE;
    extra.objects.root.push(44);
    extra.objects.objects.push(slider);
    assert!(refuse(&extra).contains("omitted portal objects"));
    low.objects.objects[1].bounds = Some(rect(300.0, 2.0, 100.0, 20.0));
    assert_eq!(
        refuse(&low),
        "Report object 41 is outside its portal's first row"
    );
    let unread =
        crate::report::render_pdf(&layout, 1, paper.clone(), &[], |_, _| Ok(String::new()));
    assert_eq!(
        unread.unwrap_err().message,
        "Report portal 40's related records were not read"
    );

    // Seven rows of (232 - 2) / 7 points show seven records, not an eighth
    // below the frame, however the division rounds.
    let mut seven = layout.clone();
    seven.objects.objects[0].bounds = Some(rect(20.0, 20.0, 300.0, 232.0));
    seven.objects.objects[0].portal.as_mut().unwrap().num_rows = 7.0;
    let report = render(&seven, (101..=108).collect()).unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    assert_eq!(text_origins(&pdf, 1, "Row 107 #7").len(), 1);
    assert!(text_origins(&pdf, 1, "Row 108 #8").is_empty());
    // A row style's border prints after the rows, as Browse draws it: a
    // 2 point black bottom rule inside each row.
    let mut ruled = layout.clone();
    let rows = &mut ruled.objects.objects[0]
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[1]
        .properties;
    rows.extend([
        Property {
            id: 30,
            length: Some(om_layout::Length {
                value: 2.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        Property {
            id: 26,
            int: Some(5),
            ..Default::default()
        },
        Property {
            id: 22,
            color: Some(Color {
                alpha: 1.0,
                ..Default::default()
            }),
            ..Default::default()
        },
    ]);
    let report = render(&ruled, vec![101, 102]).unwrap();
    let page = raster(&report.bytes, 0);
    // Row 1 runs from 21 (below the frame's border) to 61.
    let rule = *page.get_pixel((margins.left + 300.0) as u32, (margins.top + 60.0) as u32);
    assert!(rule[0] < 80, "{rule:?}");
}

/// A web viewer prints its frame and, instead of a page, a caption saying
/// OpenMaker does not print web pages, on a plate as Browse labels a viewer
/// without a page: the layout prints and the gap shows. Charts, the other
/// external objects, still refuse.
#[test]
fn web_viewers_print_their_frame_and_a_caption() {
    let viewer = |type_code: u32| {
        let mut style = style(12.0, false, None);
        style.local_styles.as_mut().unwrap().components[0]
            .properties
            .extend([
                Property {
                    id: 30,
                    length: Some(om_layout::Length {
                        value: 2.0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Property {
                    id: 26,
                    int: Some(5),
                    ..Default::default()
                },
                Property {
                    id: 22,
                    color: Some(Color {
                        alpha: 1.0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]);
        LayoutObject {
            id: 1,
            object_type: 13,
            bounds: Some(rect(20.0, 20.0, 400.0, 200.0)),
            style: Some(style),
            external: Some(om_layout::ExternalObject {
                type_code,
                ..Default::default()
            }),
            ..Default::default()
        }
    };
    let render = |object: LayoutObject| {
        let layout = Layout {
            def: Some(LayoutDef {
                base_width: 540.0,
                ..Default::default()
            }),
            parts: vec![Part {
                part_type: 4,
                height: 300.0,
                ..Default::default()
            }],
            objects: ObjectStore {
                root: vec![1],
                objects: vec![object],
                ..Default::default()
            },
            ..Default::default()
        };
        crate::report::render_pdf(
            &layout,
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |_, _| Ok(String::new()),
        )
    };
    let report = render(viewer(om_layout::ExternalObject::WEB_VIEWER)).unwrap();
    let margins = report.plan.paper.margins.clone();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    let caption = crate::report::WEB_VIEWER_CAPTION;
    let [(_, x, baseline)] = text_origins(&pdf, 1, caption)[..] else {
        panic!("the caption prints once");
    };
    // Centered on the viewer, its plate 4 points above the viewer's bottom.
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let width: f64 = caption
        .chars()
        .map(|ch| {
            f64::from(
                font.glyph_hor_advance(font.glyph_index(ch).unwrap())
                    .unwrap(),
            )
        })
        .sum::<f64>()
        * 12.0
        / f64::from(font.units_per_em());
    let center = margins.left + 20.0 + 200.0;
    assert!((x + width / 2.0 - center).abs() < 0.01, "{x} {width}");
    let bottom = margins.top + 220.0 - 4.0;
    let unit = 12.0 / f64::from(font.units_per_em());
    let (ascent, descent) = (
        f64::from(font.ascender()) * unit,
        -f64::from(font.descender()) * unit,
    );
    // The plate fits the line exactly; its baseline is the rounded ascent
    // below the plate's text top.
    let baseline_at = bottom - 3.0 - descent - ascent + ascent.round();
    assert!((792.0 - baseline - baseline_at).abs() < 0.01);
    let page = raster(&report.bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    // The frame's bottom border, the empty viewer, and the plate's padding.
    assert!(pixel(50.0, 219.0)[0] < 80, "{:?}", pixel(50.0, 219.0));
    assert_eq!(pixel(220.0, 120.0), image::Rgba([255; 4]));
    assert_eq!(pixel(220.0, 214.5), image::Rgba([0xF5, 0xF5, 0xF5, 255]));
    let chart = viewer(u32::from_be_bytes(*b"CHRT"));
    assert_eq!(
        render(chart).unwrap_err().message,
        "Unsupported report object or calculation: 1 (External)"
    );
}

/// The starter solutions' Details layouts set body flag `0x400` (#266). It
/// no longer refuses the report, and the body prints in its own style on
/// every record: FileMaker Pro 26 shows Task Details' two pages with the
/// same fill, and that body's "Use alternate row state" is off.
#[test]
fn details_body_flag_prints_the_body_style_on_every_record() {
    let fill = |color: Color| {
        Some(ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![om_layout::style::ComponentStyle {
                    component: 1,
                    state: 1,
                    properties: vec![Property {
                        id: 7,
                        color: Some(color),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    let gray = Color {
        red: 0.8,
        green: 0.8,
        blue: 0.8,
        alpha: 1.0,
    };
    let blue = Color {
        red: 0.8,
        green: 0.9,
        blue: 1.0,
        alpha: 1.0,
    };
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 400.0,
            flags: om_layout::pagination::DETAILS_BODY_FLAG,
            style: fill(gray),
            alt_style: fill(blue),
            ..Default::default()
        }],
        ..Default::default()
    };
    let report = crate::report::render_pdf(
        &layout,
        2,
        om_layout::pagination::PageSize::default(),
        &[],
        |_, _| Ok(String::new()),
    )
    .unwrap();
    // One 400 point body a page.
    assert_eq!(report.plan.pages.len(), 2);
    let margins = report.plan.paper.margins.clone();
    let body = |page: usize| {
        *raster(&report.bytes, page)
            .get_pixel((margins.left + 100.0) as u32, (margins.top + 100.0) as u32)
    };
    // The second record's body is gray too, not the alternate blue.
    for page in 0..2 {
        assert_eq!(body(page), image::Rgba([204, 204, 204, 255]), "page {page}");
    }
}

/// With property 616 on the body, FileMaker Pro 26.1.1 prints every second
/// record in the alternate fill, counting across groups and pages
/// ([#1358](https://github.com/OpenMaker-Dev/openmaker/issues/1358),
/// layout-model.md 4.3). Its trial: six records grouped one, one, one and
/// three, a 75 point header, 38 point headings, 22 point rows and a 559
/// point footer, leaving 100 points between them, print on five pages with
/// rows 2, 4 and 6 orange; a 29 point footer fits them on one page. Below
/// the last row the page keeps the normal fill.
#[test]
fn alternate_body_fill_counts_records_across_groups_and_pages() {
    let fill = |color: Color, alternates: bool| {
        let mut properties = vec![Property {
            id: 7,
            color: Some(color),
            ..Default::default()
        }];
        if alternates {
            properties.push(Property {
                id: 616,
                int: Some(1),
                ..Default::default()
            });
        }
        Some(ObjectStyle {
            local_styles: Some(StyleSet {
                components: vec![om_layout::style::ComponentStyle {
                    component: 1,
                    state: 1,
                    properties,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    let gray = Color {
        red: 0.8,
        green: 0.8,
        blue: 0.8,
        alpha: 1.0,
    };
    let orange = Color {
        red: 1.0,
        green: 0.6,
        blue: 0.0,
        alpha: 1.0,
    };
    let region = vec![0x06, 0x05, 0x00, 0x01, 0x05, 0x01, 10];
    let mut paper = om_layout::pagination::PageSize::default();
    paper.margins.top = 18.0;
    paper.margins.bottom = 40.0;
    let groups = [om_layout::pagination::BreakGroups {
        field: om_layout::BreakField {
            occurrence: 5,
            field: 10,
        },
        depth: 0,
        groups: vec![0, 1, 2, 3, 3, 3],
    }];
    // Rows as (page, top, alternate), and where the fill below the last
    // part starts on each page. The parts start 93 points down.
    let five_pages = (
        559.0,
        vec![
            (0, 131.0, false),
            (1, 131.0, true),
            (2, 131.0, false),
            (3, 131.0, true),
            (3, 153.0, false),
            (4, 93.0, true),
        ],
        vec![153.0, 153.0, 153.0, 175.0, 115.0],
    );
    let one_page = (
        29.0,
        vec![
            (0, 131.0, false),
            (0, 191.0, true),
            (0, 251.0, false),
            (0, 311.0, true),
            (0, 333.0, false),
            (0, 355.0, true),
        ],
        vec![377.0],
    );
    for (footer, rows, below) in [five_pages, one_page] {
        let mut top = 0.0;
        let parts = [(1, 75.0), (3, 38.0), (4, 22.0), (7, footer)]
            .into_iter()
            .map(|(part_type, height)| {
                let body = part_type == 4;
                let part = Part {
                    part_type,
                    top,
                    height,
                    break_field_key: if part_type == 3 {
                        region.clone()
                    } else {
                        Vec::new()
                    },
                    style: if body { fill(gray, true) } else { None },
                    alt_style: if body { fill(orange, false) } else { None },
                    ..Default::default()
                };
                top += height;
                part
            })
            .collect();
        let layout = Layout {
            def: Some(LayoutDef {
                base_width: 540.0,
                ..Default::default()
            }),
            parts,
            ..Default::default()
        };
        let report =
            crate::report::render_pdf(&layout, 6, paper.clone(), &groups, |_, _| Ok(String::new()))
                .unwrap();
        assert_eq!(report.plan.pages.len(), below.len(), "footer {footer}");
        let pages: Vec<_> = (0..below.len())
            .map(|page| raster(&report.bytes, page))
            .collect();
        let pixel = |page: usize, y: f64| *pages[page].get_pixel(136, y as u32);
        let (gray, orange) = (
            image::Rgba([204, 204, 204, 255]),
            image::Rgba([255, 153, 0, 255]),
        );
        for (record, &(page, top, alternate)) in rows.iter().enumerate() {
            let expected = if alternate { orange } else { gray };
            assert_eq!(
                pixel(page, top + 11.0),
                expected,
                "footer {footer}, record {}",
                record + 1
            );
        }
        for (page, &end) in below.iter().enumerate() {
            assert_eq!(
                pixel(page, end + 10.0),
                gray,
                "footer {footer}, page {page}"
            );
        }
    }
    // A rounded alternate refuses (error 3) rather than print square: one
    // corner alone (property 32), or four in a relative unit.
    let rounded_alternate = |corners: &[i32], unit: i32| {
        let mut alt_style = fill(orange, false);
        let local = alt_style.as_mut().unwrap().local_styles.as_mut().unwrap();
        local.components[0]
            .properties
            .extend(corners.iter().map(|&id| Property {
                id,
                length: Some(om_layout::Length {
                    value: 4.0,
                    unit,
                    ..Default::default()
                }),
                ..Default::default()
            }));
        let layout = Layout {
            def: Some(LayoutDef {
                base_width: 540.0,
                ..Default::default()
            }),
            parts: vec![Part {
                part_type: 4,
                height: 22.0,
                style: fill(gray, true),
                alt_style,
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::report::render_pdf(&layout, 2, paper.clone(), &[], |_, _| Ok(String::new()))
            .unwrap_err()
    };
    let error = rounded_alternate(&[32], 6);
    assert_eq!(error.code, 3);
    assert_eq!(
        error.message,
        "A report body's alternate style has corners of different radii; only equal corners print"
    );
    let error = rounded_alternate(&[32, 33, 34, 35], 1);
    assert_eq!(error.code, 3);
    assert!(error.message.contains("relative unit"), "{}", error.message);
}

/// A page is painted as FileMaker Pro 26's PDFs paint it (#536): the layout
/// background under everything, the parts, and below the last part, down to
/// the footer, the body's fill. A part without a fill shows the layout
/// background.
#[test]
fn pages_show_the_layout_background_and_the_body_fill_below_the_last_part() {
    let color = |red: f32, green: f32, blue: f32| Color {
        red,
        green,
        blue,
        alpha: 1.0,
    };
    let part = |part_type: i32, top: f64, height: f64, fill: Option<Color>| Part {
        part_type,
        top,
        height,
        style: fill.map(|fill| style(12.0, false, Some(fill))),
        ..Default::default()
    };
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            background_style: Some(style(12.0, false, Some(color(1.0, 0.0, 0.0)))),
            ..Default::default()
        }),
        parts: vec![
            part(1, 0.0, 30.0, None),
            part(4, 30.0, 100.0, Some(color(0.0, 0.0, 1.0))),
            part(7, 130.0, 40.0, Some(color(0.0, 1.0, 0.0))),
        ],
        ..Default::default()
    };
    let report = crate::report::render_pdf(
        &layout,
        1,
        om_layout::pagination::PageSize::default(),
        &[],
        |_, _| Ok(String::new()),
    )
    .unwrap();
    let page = raster(&report.bytes, 0);
    let margins = report.plan.paper.margins.clone();
    let pixel = |y: f64| {
        let p = *page.get_pixel((margins.left + 100.0) as u32, y as u32);
        [p[0], p[1], p[2]]
    };
    let top = margins.top;
    // The unfilled header shows the layout background; then the body.
    assert_eq!(pixel(top + 15.0), [255, 0, 0]);
    assert_eq!(pixel(top + 80.0), [0, 0, 255]);
    // Below the body, down to the footer at the page bottom, the body's fill.
    assert_eq!(pixel(top + 300.0), [0, 0, 255]);
    let bottom = 792.0 - margins.bottom;
    assert_eq!(pixel(bottom - 45.0), [0, 0, 255]);
    assert_eq!(pixel(bottom - 20.0), [0, 255, 0]);
    // Outside the printable area the page stays white.
    assert_eq!(pixel(bottom + 10.0), [255, 255, 255]);
}

/// A field's borders and fill print unless the layout delineates fields on
/// the current record only (layout option bit 0): Claris documents that they
/// then show on the current record only, never in print, and FileMaker Pro
/// prints neither the starter lists' field underlines (#263) nor the Details
/// layouts' pop-up and photo fills (#536). A Text edge needs a line style.
#[test]
fn field_and_text_borders_follow_the_layout_and_line_styles() {
    let mut name = field(1, 1, rect(10.0, 10.0, 200.0, 30.0));
    // Model a field selected when the layout was saved. Its
    // printed border and fill still depend on the layout setting alone.
    name.flags |= 0x0040_0000;
    name.style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .extend([
            Property {
                id: 30,
                length: Some(om_layout::Length {
                    value: 2.0,
                    ..Default::default()
                }),
                ..Default::default()
            },
            Property {
                id: 26,
                int: Some(5),
                ..Default::default()
            },
            Property {
                id: 22,
                color: Some(Color {
                    alpha: 1.0,
                    ..Default::default()
                }),
                ..Default::default()
            },
            // A light blue fill.
            Property {
                id: 7,
                color: Some(Color {
                    red: 0.6,
                    green: 0.8,
                    blue: 1.0,
                    alpha: 1.0,
                }),
                ..Default::default()
            },
        ]);
    let layout = |flags: u64| Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            flags,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 100.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1],
            objects: vec![name.clone()],
            ..Default::default()
        },
        ..Default::default()
    };
    let pixel = |flags: u64, y: f64| {
        let report = crate::report::render_pdf(
            &layout(flags),
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |_, _| Ok("Ada".into()),
        )
        .unwrap();
        let page = raster(&report.bytes, 0);
        let margins = &report.plan.paper.margins;
        // Right of the text: inside the bottom border, or above it.
        *page.get_pixel((margins.left + 150.0) as u32, (margins.top + y) as u32)
    };
    assert!(pixel(0, 39.0)[0] < 80, "{:?}", pixel(0, 39.0));
    assert_eq!(pixel(0x1, 39.0), image::Rgba([255; 4]));
    assert_eq!(pixel(0, 14.0), image::Rgba([153, 204, 255, 255]));
    assert_eq!(pixel(0x1, 14.0), image::Rgba([255; 4]));

    // A Text object retains all four widths and colors after the user
    // turns off three edges (layout-model.md 6.5). Only the top draws.
    let mut text = label(1, "Customer", rect(10.0, 10.0, 200.0, 30.0), 12.0, false);
    let style = text.style.as_mut().unwrap();
    rounded(
        style,
        0.0,
        6,
        2.0,
        Color {
            red: 1.0,
            alpha: 1.0,
            ..Default::default()
        },
    );
    style.local_styles.as_mut().unwrap().components[0]
        .properties
        .retain(|p| !matches!(p.id, 25..=27));
    let mut page = layout(0);
    page.objects.objects[0] = text;
    let report = crate::report::render_pdf(
        &page,
        1,
        om_layout::pagination::PageSize::default(),
        &[],
        |_, _| Ok("Customer".into()),
    )
    .unwrap();
    let image = raster(&report.bytes, 0);
    let margins = &report.plan.paper.margins;
    let x = (margins.left + 150.0) as u32;
    assert_eq!(
        *image.get_pixel(x, (margins.top + 11.0) as u32),
        image::Rgba([255, 0, 0, 255])
    );
    assert_eq!(
        *image.get_pixel(x, (margins.top + 39.0) as u32),
        image::Rgba([255; 4])
    );
}

/// Text whose font is Arial or Helvetica prints in the bundled Liberation
/// Sans, which is metric-compatible with Arial, so it wraps where FileMaker
/// Pro's does (#265). Optima uses the same substitute when it covers the
/// text, and condensed Optima uses the regular substitute at 90%. Other
/// families stay on Inter. A face is embedded only when the document uses
/// it. Italic Arial, Helvetica or Optima, from
/// the style's font-style or a character run's italic face, prints in
/// Liberation Sans Italic or Bold Italic; italic in another family refuses
/// with 3 (no italic Inter is bundled).
#[test]
fn report_fonts_follow_family_weight_and_stretch() {
    let text = |family: Option<&str>, bold: bool, value: &str| {
        let mut text = label(1, value, rect(10.0, 10.0, 300.0, 40.0), 12.0, bold);
        if let Some(family) = family {
            text.style
                .as_mut()
                .unwrap()
                .local_styles
                .as_mut()
                .unwrap()
                .components[0]
                .properties
                .push(Property {
                    id: 64,
                    string: Some(family.to_owned()),
                    ..Default::default()
                });
        }
        text
    };
    let render = |text: LayoutObject| {
        let layout = Layout {
            def: Some(LayoutDef {
                base_width: 540.0,
                ..Default::default()
            }),
            parts: vec![Part {
                part_type: 4,
                height: 60.0,
                ..Default::default()
            }],
            objects: ObjectStore {
                root: vec![1],
                objects: vec![text],
                ..Default::default()
            },
            ..Default::default()
        };
        crate::report::render_pdf(
            &layout,
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |o, _| Ok(o.text.clone().unwrap_or_default()),
        )
        .map(|report| String::from_utf8_lossy(&report.bytes).into_owned())
    };
    let labelled =
        |family: Option<&str>, bold: bool| render(text(family, bold, "Ada Lovelace")).unwrap();
    let labelled_value =
        |family: Option<&str>, value: &str| render(text(family, false, value)).unwrap();
    for family in ["arial,sans-serif", "Arial", "Helvetica"] {
        let pdf = labelled(Some(family), false);
        assert!(pdf.contains("/BaseFont /LiberationSans"), "{family}");
        assert!(pdf.contains("/F3 "), "{family}");
    }
    // Pro prints this short Optima caption on one line. Inter wraps it,
    // placing the last word below the clip (layout-model.md 6.5).
    let lines = |value| {
        let mut caption = text(Some("Optima"), false, value);
        caption.bounds = Some(rect(10.0, 10.0, 52.0, 13.0));
        caption.rich_text.as_mut().unwrap().character_runs[0]
            .style
            .font_size = Some(9.0);
        let pdf = render(caption).unwrap();
        let content = pdf.split("endstream").next().unwrap();
        assert!(content.contains("/F3 9 Tf"));
        content.matches(" Tj").count()
    };
    assert_eq!(lines("Accepted by"), 1);
    assert_eq!(lines("Accepted by Ada"), 2);
    // Only Inter covers the check mark.
    let checked = labelled_value(Some("Optima"), "Accepted ✓");
    assert!(checked.contains("/F1 ") && !checked.contains("LiberationSans"));
    let bold = labelled(Some("arial,sans-serif"), true);
    assert!(bold.contains("/BaseFont /LiberationSans-Bold"));
    let condensed = |mut caption: LayoutObject| {
        let local = caption
            .style
            .as_mut()
            .unwrap()
            .local_styles
            .as_mut()
            .unwrap();
        local.components[0].properties.push(Property {
            id: 66,
            int: Some(6),
            ..Default::default()
        });
        render(caption).unwrap()
    };
    // With 98 pt between the insets, the 105.4 pt phrase fits only at 90%.
    for bold in [false, true] {
        let mut caption = text(Some("Optima"), bold, "Expedited shipment");
        caption.bounds = Some(rect(10.0, 10.0, 100.0, 40.0));
        let original = render(caption.clone()).unwrap();
        let page = original.split("endstream").next().unwrap();
        assert_eq!(page.matches(" Tj").count(), 2);
        assert!(!page.contains("90 Tz"));
        let pdf = condensed(caption);
        let page = pdf.split("endstream").next().unwrap();
        assert_eq!(page.matches(" Tj").count(), 1);
        assert!(page.contains("/F3 12 Tf") && page.contains("90 Tz"));
        assert_eq!(page.contains("2 Tr"), bold);
        assert_eq!(page.contains("0.5 w"), bold);
    }
    // Only Inter covers the check mark.
    let fallback = condensed(text(Some("Optima"), false, "Done ✓"));
    assert!(fallback.contains("/F1 12 Tf") && fallback.contains("90 Tz"));
    // A blank line sets no font, so a page whose Arial text is only blank
    // lines references no face it does not embed.
    let blank = labelled_value(Some("arial,sans-serif"), "\n");
    assert!(!blank.contains("/F3"));
    for family in [None, Some("Verdana")] {
        let pdf = labelled(family, false);
        assert!(!pdf.contains("LiberationSans"), "{family:?}");
        assert_eq!(text_origins(&pdf, 1, "Ada Lovelace").len(), 1, "{family:?}");
    }
    // Italic from the style (font-style 2, italic) and from a character
    // run's italic face (512 under mask 512), which a run can also turn off.
    let italic_style = |mut text: LayoutObject| {
        let local = text.style.as_mut().unwrap().local_styles.as_mut().unwrap();
        local.components[0].properties.push(Property {
            id: 67,
            int: Some(2),
            ..Default::default()
        });
        text
    };
    let italic_run = |mut text: LayoutObject, italic: bool| {
        let rich = text.rich_text.as_mut().unwrap();
        let run = &mut rich.character_runs[0].style;
        run.faces = Some(run.faces.unwrap_or(0) | if italic { 512 } else { 0 });
        run.face_mask = Some(256 | 512);
        text
    };
    let pdf = render(italic_style(text(Some("Arial"), false, "Ada Lovelace"))).unwrap();
    assert!(pdf.contains("/BaseFont /LiberationSans-Italic"), "{pdf}");
    assert!(pdf.contains("/F5 ") && !pdf.contains("/F3 "));
    assert!(pdf.contains("/ItalicAngle -12"));
    for family in ["Helvetica", "Optima"] {
        let pdf = render(italic_run(text(Some(family), true, "Ada Lovelace"), true)).unwrap();
        assert!(pdf.contains("/BaseFont /LiberationSans-BoldItalic"));
    }
    let upright = italic_run(italic_style(text(Some("Arial"), false, "Ada")), false);
    let pdf = render(upright).unwrap();
    assert!(pdf.contains("/F3 ") && !pdf.contains("LiberationSans-Italic"));
    // The run's own font chooses the face, as Browse draws it: an Arial
    // italic run on a Verdana label prints, a Verdana one on an Arial
    // label refuses.
    let run_family = |mut text: LayoutObject, family: &str| {
        let rich = text.rich_text.as_mut().unwrap();
        rich.character_runs[0].style.font_family = Some(family.to_owned());
        text
    };
    let pdf = render(run_family(
        italic_run(text(Some("Verdana"), false, "Ada"), true),
        "Arial",
    ))
    .unwrap();
    assert!(pdf.contains("/BaseFont /LiberationSans-Italic"));
    for italic in [
        // Only Inter has ✓, and no italic Inter is bundled.
        italic_style(text(Some("Optima"), false, "Accepted ✓")),
        italic_style(text(Some("Verdana"), false, "Ada")),
        italic_run(text(None, false, "Ada"), true),
        run_family(
            italic_run(text(Some("Arial"), false, "Ada"), true),
            "Verdana",
        ),
    ] {
        let error = render(italic).unwrap_err();
        assert_eq!(error.code, 3, "{}", error.message);
    }
    // An italic glyph whose outline reaches past its text box, though its
    // advance fits (a right-aligned 36-point `f` in a 13-point label, or an
    // 11-point one in a 7-point label, into the 1-point inset), is cut at
    // the box's sides and the frame's top and bottom; one well inside it is
    // not.
    let spilling = |align: i32, width: f64, size: f64| {
        let mut text = italic_style(label(1, "f", rect(10.0, 10.0, width, 44.0), size, false));
        let props = &mut text
            .style
            .as_mut()
            .unwrap()
            .local_styles
            .as_mut()
            .unwrap()
            .components[0]
            .properties;
        props.push(Property {
            id: 64,
            string: Some("Arial".into()),
            ..Default::default()
        });
        props.push(Property {
            id: 74,
            int: Some(align),
            ..Default::default()
        });
        render(text).unwrap()
    };
    // The label's clip: its text box's width (the frame less the 1-point
    // inset at each side) and its frame's height, so nothing above or below
    // the box is cut for a glyph's side.
    let label_clip = |pdf: &str, width: f64, height: f64| {
        pdf.matches(&format!(" {width} {height} re\nW\nn")).count()
    };
    assert_eq!(label_clip(&spilling(3, 13.0, 36.0), 11.0, 44.0), 1);
    assert_eq!(label_clip(&spilling(3, 7.0, 11.0), 5.0, 44.0), 1);
    assert_eq!(label_clip(&spilling(1, 200.0, 36.0), 198.0, 44.0), 0);
}

/// A field's text sits inside its text component's margins (properties
/// 105-108, here in em as the starter lists store them), and text too long
/// for the field prints cut at its text box instead of refusing the report
/// (#263, #536). Text objects and sliding fields still refuse.
#[test]
fn field_text_keeps_its_margins_and_is_cut_at_its_text_box() {
    let mut name = field(1, 1, rect(10.0, 10.0, 300.0, 44.0));
    name.style = Some(style(16.0, false, None));
    let margins = name.style.as_mut().unwrap().local_styles.as_mut().unwrap();
    margins.components.push(om_layout::style::ComponentStyle {
        component: 3,
        state: 1,
        properties: [(105, 0.875), (106, 0.25), (107, 0.625), (108, 0.25)]
            .into_iter()
            .map(|(id, value)| Property {
                id,
                length: Some(om_layout::Length {
                    value,
                    unit: 7,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    let layout = |object: LayoutObject| Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 100.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1],
            objects: vec![object],
            ..Default::default()
        },
        ..Default::default()
    };
    let render = |object: LayoutObject, value: &'static str| {
        crate::report::render_pdf(
            &layout(object),
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            move |_, _| Ok(value.to_owned()),
        )
    };
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let unit = 16.0 / f64::from(font.units_per_em());
    let (ascent, descent) = (
        f64::from(font.ascender()) * unit,
        -f64::from(font.descender()) * unit,
    );
    let pitch = (ascent + descent).max(16.0 * 1.2);
    // The first baseline sits a whole number of points below the text box's
    // top: the ascent, rounded, as FileMaker Pro 26 sets it.
    let first = ascent.round();
    // 14 points below the field's top and 4 in from its left edge.
    let report = render(name.clone(), "Ada").unwrap();
    let paper = report.plan.paper.margins.clone();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    let [(_, x, baseline)] = text_origins(&pdf, 1, "Ada")[..] else {
        panic!("the value prints once");
    };
    assert!((x - (paper.left + 10.0 + 4.0)).abs() < 0.01, "{x}");
    let top = paper.top + 10.0 + 14.0;
    assert!(
        (792.0 - baseline - (top + first)).abs() < 0.01,
        "{baseline}"
    );
    // The style positions the text, even if the flag disagrees. A flag
    // alone leaves it at the top (layout-model.md 5.2.1).
    for (flag, align, fraction) in [(0x0100_0000, 1, 0.5), (0x0200_0000, 2, 1.0)] {
        let mut tall = name.clone();
        tall.bounds.as_mut().unwrap().bottom = 90.0;
        tall.flags |= flag;
        let unstyled = render(tall.clone(), "Ada").unwrap();
        let pdf = String::from_utf8_lossy(&unstyled.bytes);
        assert_eq!(text_origins(&pdf, 1, "Ada")[0].2, baseline);
        let style = tall.style.as_mut().unwrap().local_styles.as_mut().unwrap();
        style
            .components
            .last_mut()
            .unwrap()
            .properties
            .push(Property {
                id: 611,
                int: Some(align),
                ..Default::default()
            });
        let report = render(tall.clone(), "Ada").unwrap();
        let pdf = String::from_utf8_lossy(&report.bytes);
        let [(_, _, y)] = text_origins(&pdf, 1, "Ada")[..] else {
            panic!("the aligned field prints once");
        };
        let free = 80.0 - 14.0 - 10.0 - ascent - descent;
        assert!((baseline - y - fraction * free).abs() < 0.01, "{y}");
        tall.flags ^= 0x0300_0000;
        assert_eq!(render(tall.clone(), "Ada").unwrap().bytes, report.bytes);
        tall.flags |= 0x0300_0000;
        assert_eq!(render(tall, "Ada").unwrap_err().code, 3);
    }
    // With the starters' 1-point border widths on every side (a style on
    // the bottom only), the text is inset by the border too: 15 points down
    // and 5 in, as FileMaker Pro 26 clips a Task Details edit box (#536).
    let mut bordered = name.clone();
    let properties = &mut bordered
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties;
    for side in 0..4 {
        properties.push(Property {
            id: 28 + side,
            length: Some(om_layout::Length {
                value: 1.0,
                unit: 6,
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    properties.push(Property {
        id: 26,
        int: Some(5),
        ..Default::default()
    });
    let pdf = String::from_utf8_lossy(&render(bordered.clone(), "Ada").unwrap().bytes).into_owned();
    let [(_, x, baseline)] = text_origins(&pdf, 1, "Ada")[..] else {
        panic!("the value prints once");
    };
    assert!((x - (paper.left + 10.0 + 5.0)).abs() < 0.01, "{x}");
    assert!(
        (792.0 - baseline - (top + 1.0 + first)).abs() < 0.01,
        "{baseline}"
    );
    // In Arial, as the starters set it, Pro's Task List puts a 16-point row
    // value's baseline 29 points below the field's top (15 of inset, then
    // 14 rather than the exact 14.48 ascent) and 5 in (#263's 60 records).
    let mut arial = bordered.clone();
    arial
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .push(Property {
            id: 64,
            string: Some("arial,sans-serif".into()),
            ..Default::default()
        });
    let pdf = String::from_utf8_lossy(&render(arial, "Ada").unwrap().bytes).into_owned();
    assert_eq!(
        pdf.matches("/F3 16 Tf").count(),
        1,
        "one Liberation Sans line"
    );
    let matrix = pdf
        .split("/F3 16 Tf")
        .nth(1)
        .unwrap()
        .lines()
        .find(|l| l.ends_with(" Tm"));
    let numbers: Vec<f64> = matrix
        .unwrap()
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    let (x, baseline) = (numbers[4], numbers[5]);
    assert!((x - (paper.left + 10.0 + 5.0)).abs() < 0.01, "{x}");
    assert!(
        (792.0 - baseline - (paper.top + 10.0 + 29.0)).abs() < 0.01,
        "{baseline}"
    );
    // Its overflowing text is cut 1 point higher too: the clip runs from
    // 15 points below the frame's top to 11 above its bottom (46 + 15 to
    // 90 - 11 on the page; PDF y 713, 18 points tall).
    let cut = String::from_utf8_lossy(
        &render(bordered.clone(), "First\nSecond\nThird")
            .unwrap()
            .bytes,
    )
    .into_owned();
    assert!(
        cut.contains("46 713 300 18 re"),
        "the bordered text box clip"
    );
    let plain =
        String::from_utf8_lossy(&render(name.clone(), "First\nSecond\nThird").unwrap().bytes)
            .into_owned();
    assert!(
        plain.contains("46 712 300 20 re"),
        "the borderless text box clip"
    );
    // And it is inset on the right: right-aligned text ends 1 point further in.
    let right = |mut field: LayoutObject| {
        field
            .style
            .as_mut()
            .unwrap()
            .local_styles
            .as_mut()
            .unwrap()
            .components[0]
            .properties
            .push(Property {
                id: 74,
                int: Some(3),
                ..Default::default()
            });
        let pdf = String::from_utf8_lossy(&render(field, "Ada").unwrap().bytes).into_owned();
        text_origins(&pdf, 1, "Ada")[0].1
    };
    // A pop-up menu with its arrow, styled as the starters' are (a solid
    // bottom border, none on the other sides, a 30-point icon component).
    // Pro 26 insets its text by the bottom border only and keeps the icon's
    // width clear at the right: Task List's Status text box is the frame
    // less 14 / 34 / 11 / 4 points (#263).
    let mut pop_up = bordered.clone();
    pop_up.field_obj.as_mut().unwrap().display_type = 2;
    let styles = pop_up
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap();
    styles.components[0]
        .properties
        .extend([24, 25, 27].map(|id| Property {
            id,
            int: Some(1),
            ..Default::default()
        }));
    styles.components.push(om_layout::style::ComponentStyle {
        component: 4,
        state: 1,
        properties: vec![Property {
            id: 109,
            length: Some(om_layout::Length {
                value: 30.0,
                unit: 6,
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    });
    let pdf = String::from_utf8_lossy(&render(pop_up.clone(), "Ada").unwrap().bytes).into_owned();
    let [(_, x, baseline)] = text_origins(&pdf, 1, "Ada")[..] else {
        panic!("the pop-up's value prints once");
    };
    assert!((x - (paper.left + 10.0 + 4.0)).abs() < 0.01, "{x}");
    assert!(
        (792.0 - baseline - (top + first)).abs() < 0.01,
        "{baseline}"
    );
    assert!((right(name.clone()) - right(pop_up) - 30.0).abs() < 0.01);
    assert!((right(name.clone()) - right(bordered) - 1.0).abs() < 0.01);
    // Three lines in a box with room for one. The first prints whole. The
    // second stays in the PDF's text but is cut at the text box (10 points
    // above the field's bottom), as FileMaker Pro 26 cuts it (#536), so none
    // of its ink shows. The third starts below the field and does not print.
    let report = render(name.clone(), "First\nSecond\nThird").unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    assert_eq!(text_origins(&pdf, 1, "First").len(), 1);
    assert_eq!(text_origins(&pdf, 1, "Second").len(), 1);
    assert!(text_origins(&pdf, 1, "Third").is_empty());
    assert!(top + pitch < paper.top + 54.0 && top + 2.0 * pitch >= paper.top + 54.0);
    let page = raster(&report.bytes, 0);
    let ink = |y: f64| {
        (paper.left as u32 + 14..paper.left as u32 + 120)
            .any(|x| page.get_pixel(x, y as u32)[0] < 160)
    };
    assert!(ink(top + pitch - 6.0), "the first line shows");
    for y in 0..30 {
        let y = paper.top + 44.0 + f64::from(y);
        assert!(!ink(y), "ink below the text box at {y}");
    }
    // The same text in a text object is cut at its text box too, as Pro
    // clips every label's text (layout-model.md 6.5): the first line
    // prints, and the third, which starts below the object, does not.
    let mut label = name.clone();
    label.object_type = 2;
    label.field_obj = None;
    label.text = Some("First\nSecond\nThird".into());
    let pdf =
        String::from_utf8_lossy(&render(label, "First\nSecond\nThird").unwrap().bytes).into_owned();
    assert_eq!(text_origins(&pdf, 1, "First").len(), 1);
    assert!(text_origins(&pdf, 1, "Third").is_empty());
    // A label that fit its frame's width before its 1-point inset now wraps
    // inside it, as Pro's narrower text box would, and is cut rather than
    // refused: 13-point Arial "WW" (24.54 points) in a 25 by 16 label. So
    // is a glyph wider than its label.
    for (value, width, clip_left, clip_width) in [("WW", 25.0, 10.0, 25.0), ("W", 8.0, 11.0, 6.0)] {
        let mut tight = self::label(2, value, rect(10.0, 10.0, width, 16.0), 13.0, false);
        tight
            .style
            .as_mut()
            .unwrap()
            .local_styles
            .as_mut()
            .unwrap()
            .components[0]
            .properties
            .push(Property {
                id: 64,
                string: Some("Arial".into()),
                ..Default::default()
            });
        let pdf = String::from_utf8_lossy(&render(tight, value).unwrap().bytes).into_owned();
        // Every line is cut at the text box's top and bottom, and at the
        // frame's sides, or the box's (the frame less its 1-point inset)
        // where its glyph's ink reaches past them, as the wide "W" does;
        // "WW"'s second "W" starts inside the frame, so it stays in the
        // PDF's text, as Pro keeps a field's.
        let lines = pdf.matches("/F3 13 Tf").count();
        assert_eq!(lines, value.len(), "{value}");
        let clip = format!("{} 731 {clip_width} 14 re", paper.left + clip_left);
        assert_eq!(pdf.matches(&clip).count(), lines, "{value}: {clip}");
    }
    // A rounded baseline can carry a descender below a field whose exact
    // metrics just fit it: 13-point Arial "g" in a 14.55-point field with no
    // padding (ascent plus descent 14.52, baseline 12 rather than 11.77).
    // Its text is cut at the field then, so the page has a second clip.
    let mut snug = field(3, 1, rect(10.0, 10.0, 200.0, 14.55));
    snug.style = Some(style(13.0, false, None));
    snug.style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .push(Property {
            id: 64,
            string: Some("Arial".into()),
            ..Default::default()
        });
    let pdf = String::from_utf8_lossy(&render(snug, "g").unwrap().bytes).into_owned();
    assert_eq!(
        pdf.matches(" re\nW\nn").count(),
        2,
        "the part's and the text's"
    );
    // A margin given as an automatic keyword is no concrete inset.
    let mut automatic = name.clone();
    let text = &mut automatic
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[1];
    text.properties[0].length.as_mut().unwrap().auto_value = 2;
    assert_eq!(
        render(automatic, "Ada").unwrap_err().message,
        "Report object 1 has a text margin in a relative unit or an automatic value"
    );
    let mut sliding = name;
    sliding.flags |= om_layout::sliding::UP;
    assert!(render(sliding, "First\nSecond\nThird")
        .unwrap_err()
        .message
        .starts_with("Report text overflows its object"));
}

/// A translucent color prints blended over what is beneath it, as Browse
/// draws it: through an opacity graphics state in the PDF (#622; the
/// Meetings starter's Meeting Details fills a button at 50% while its
/// Duration is empty). A color outside 0-1 still refuses.
#[test]
fn translucent_colors_print_blended_over_what_is_beneath() {
    let rectangle = |id: u64, bounds: Rect, fill: Color| LayoutObject {
        id,
        object_type: 5,
        bounds: Some(bounds),
        style: Some(style(12.0, false, Some(fill))),
        ..Default::default()
    };
    let blue = Color {
        blue: 1.0,
        alpha: 1.0,
        ..Default::default()
    };
    let green = Color {
        green: 1.0,
        alpha: 1.0,
        ..Default::default()
    };
    let layout = |red: Color| Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 200.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1, 2, 3],
            objects: vec![
                rectangle(1, rect(20.0, 20.0, 200.0, 100.0), blue),
                rectangle(2, rect(120.0, 20.0, 200.0, 100.0), red),
                // Opaque, drawn after the translucent rectangle and over it.
                rectangle(3, rect(250.0, 60.0, 100.0, 100.0), green),
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let render = |red: Color| {
        crate::report::render_pdf(
            &layout(red),
            1,
            om_layout::pagination::PageSize::default(),
            &[],
            |_, _| Ok(String::new()),
        )
    };
    let report = render(Color {
        red: 1.0,
        alpha: 0.5,
        ..Default::default()
    })
    .unwrap();
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    // 0.5 is kept in 255ths, as Browse's colors are: 128 / 255.
    assert!(pdf.contains("/ca 0.5019608") && pdf.contains("/CA 0.5019608"));
    let margins = report.plan.paper.margins.clone();
    let page = raster(&report.bytes, 0);
    let pixel =
        |x: f64, y: f64| *page.get_pixel((margins.left + x) as u32, (margins.top + y) as u32);
    let near = |p: image::Rgba<u8>, rgb: [u8; 3]| (0..3).all(|i| p[i].abs_diff(rgb[i]) <= 3);
    // Blue alone, red over blue, red over the white page.
    assert!(
        near(pixel(70.0, 70.0), [0, 0, 255]),
        "{:?}",
        pixel(70.0, 70.0)
    );
    assert!(
        near(pixel(170.0, 70.0), [128, 0, 127]),
        "{:?}",
        pixel(170.0, 70.0)
    );
    assert!(
        near(pixel(300.0, 40.0), [255, 127, 127]),
        "{:?}",
        pixel(300.0, 40.0)
    );
    // Later drawing is opaque again: the green rectangle drawn over the
    // translucent one shows no red or blue.
    assert!(
        near(pixel(280.0, 100.0), [0, 255, 0]),
        "{:?}",
        pixel(280.0, 100.0)
    );
    assert!(
        near(pixel(330.0, 140.0), [0, 255, 0]),
        "{:?}",
        pixel(330.0, 140.0)
    );
    assert_eq!(
        render(Color {
            red: 1.0,
            alpha: 1.5,
            ..Default::default()
        })
        .unwrap_err()
        .message,
        "Invalid report colors are unsupported"
    );
}

/// The starter solutions' layouts are 1024 pt wide, store orientation 1 and
/// a column count of 2 with no column width (#263). They print portrait, in
/// one column, as much as fits: an object wholly beyond the printable width
/// is left out with its contents, unchecked, and one crossing it is cut.
#[test]
fn wide_layouts_print_what_fits_the_page() {
    let blue = Color {
        red: 0.2,
        green: 0.3,
        blue: 0.9,
        alpha: 1.0,
    };
    let mut caption = label(4, "Off page", rect(10.0, 10.0, 100.0, 20.0), 12.0, false);
    caption.parent = Some(3);
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 1024.0,
            orientation: 1,
            print_column_count: 2,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 100.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1, 2, 5, 3],
            objects: vec![
                LayoutObject {
                    id: 1,
                    object_type: 5,
                    bounds: Some(rect(400.0, 10.0, 400.0, 40.0)),
                    style: Some(style(12.0, false, Some(blue))),
                    ..Default::default()
                },
                label(2, "Printed", rect(10.0, 60.0, 200.0, 20.0), 12.0, false),
                // An 8 pt vertical line on the printable edge (612 points
                // less the printer's 18-point side margins): half its
                // stroke is inside.
                LayoutObject {
                    id: 5,
                    object_type: 4,
                    bounds: Some(rect(576.0, 60.0, 0.0, 30.0)),
                    style: Some({
                        let mut line = style(12.0, false, None);
                        line.local_styles.as_mut().unwrap().components[0]
                            .properties
                            .push(Property {
                                id: 28,
                                length: Some(om_layout::Length {
                                    value: 8.0,
                                    ..Default::default()
                                }),
                                ..Default::default()
                            });
                        line
                    }),
                    ..Default::default()
                },
                // A portal, which reports refuse, wholly beyond the page.
                LayoutObject {
                    id: 3,
                    object_type: 9,
                    bounds: Some(rect(700.0, 10.0, 200.0, 60.0)),
                    children: vec![4],
                    ..Default::default()
                },
                caption,
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let render = |layout: &Layout| {
        let paper = om_layout::pagination::PageSize::for_layout(layout)?;
        crate::report::render_pdf(layout, 1, paper, &[], |o, _| {
            assert_ne!(o.id, 4, "an object beyond the page is never read");
            Ok(o.text.clone().unwrap_or_default())
        })
        .map_err(|e| e.message)
    };
    let report = render(&layout).unwrap();
    assert_eq!(
        (report.plan.paper.width, report.plan.paper.height),
        (612.0, 792.0)
    );
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    assert_eq!(text_origins(&pdf, 1, "Printed").len(), 1);
    assert!(text_origins(&pdf, 1, "Off page").is_empty());
    // The rectangle fills up to the printable edge (18 + 576) and no further.
    let page = raster(&report.bytes, 0);
    let fill = *page.get_pixel(18 + 571, 18 + 30);
    assert!(fill[2] > 200 && fill[0] < 80, "{fill:?}");
    assert_eq!(*page.get_pixel(18 + 581, 18 + 30), image::Rgba([255; 4]));
    // The edge line's inner half prints; its outer half is cut.
    let stroke = *page.get_pixel(18 + 574, 18 + 75);
    assert!(stroke[0] < 80 && stroke[2] < 80, "{stroke:?}");
    assert_eq!(*page.get_pixel(18 + 578, 18 + 75), image::Rgba([255; 4]));

    let printed = |layout: &Layout| {
        let report = render(layout).unwrap();
        let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
        let [(_, x, y)] = text_origins(&pdf, 1, "Printed")[..] else {
            panic!("one Printed");
        };
        (x, y)
    };
    // A label keeps its baseline below the fractional body edge, and
    // the body clips it. A frame below the printable area leaves it out
    // (layout-model.md 4.3).
    let mut edge = layout.clone();
    let caption = &mut edge.objects.objects[1];
    caption.bounds = Some(rect(10.0, 80.0, 200.0, 20.0));
    caption
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .push(Property {
            id: 611,
            int: Some(2),
            ..Default::default()
        });
    let at_bottom = printed(&edge);
    edge.parts[0].height = 99.9296875;
    assert_eq!(printed(&edge), at_bottom);
    edge.objects.objects[1].bounds = Some(rect(10.0, 82.0, 200.0, 20.0));
    assert_eq!(printed(&edge).1, at_bottom.1 - 2.0);
    edge.objects.objects[1].bounds = Some(rect(10.0, 83.0, 200.0, 20.0));
    assert_eq!(printed(&edge).1, at_bottom.1 - 3.0);
    let last = om_layout::pagination::PageSize::for_layout(&edge)
        .unwrap()
        .printable_height();
    edge.objects.objects[1].bounds = Some(rect(10.0, 83.0, 200.0, last - 83.0));
    printed(&edge);
    edge.objects.objects[1].bounds = Some(rect(10.0, 83.0, 200.0, last - 82.0));
    let pdf = String::from_utf8_lossy(&render(&edge).unwrap().bytes).into_owned();
    assert!(text_origins(&pdf, 1, "Printed").is_empty());

    // "Use fixed page margins" (flag 0x40, #609): within stored 36 pt
    // margins the text prints 18 pt further right and lower than within the
    // printer's 18 pt, as FileMaker Pro 26 moved Task List's. Stored
    // margins without the flag change nothing.
    let (x, y) = printed(&layout);
    let mut stored = layout.clone();
    stored.def.as_mut().unwrap().custom_margins = Some(om_layout::Rect {
        top: 36.0,
        left: 36.0,
        bottom: 36.0,
        right: 36.0,
        ..Default::default()
    });
    assert_eq!(printed(&stored), (x, y));
    let mut fixed = stored.clone();
    fixed.def.as_mut().unwrap().flags |= om_layout::paper::FIXED_PAGE_MARGINS;
    let (fx, fy) = printed(&fixed);
    assert!(
        (fx - x - 18.0).abs() < 0.01 && (y - fy - 18.0).abs() < 0.01,
        "{x},{y} -> {fx},{fy}"
    );

    // Hide when printing (0x200) leaves an object out with its
    // contents, unchecked, as beyond the page: the label does not print,
    // nor does the portal (which reports refuse) moved onto the page.
    let mut hidden = layout.clone();
    hidden.objects.objects[1].flags |= om_layout::sliding::NON_PRINTING;
    hidden.objects.objects[3].bounds = Some(rect(300.0, 10.0, 200.0, 60.0));
    hidden.objects.objects[3].flags |= om_layout::sliding::NON_PRINTING;
    let pdf = String::from_utf8_lossy(&render(&hidden).unwrap().bytes).into_owned();
    assert!(text_origins(&pdf, 1, "Printed").is_empty());
    assert!(text_origins(&pdf, 1, "Off page").is_empty());

    let refused = |change: &dyn Fn(&mut Layout)| {
        let mut layout = layout.clone();
        change(&mut layout);
        render(&layout).unwrap_err()
    };
    // "Print in 2 columns" is flag 0x400 (#925): the column count and width
    // FileMaker Pro saves with it unchecked print in one column.
    let mut saved = layout.clone();
    saved.def.as_mut().unwrap().print_column_width = 270.0;
    assert!(render(&saved).is_ok());
    assert_eq!(
        refused(&|l| l.def.as_mut().unwrap().flags |= om_layout::pagination::PRINT_IN_COLUMNS),
        "Multi-column and responsive reports are unsupported"
    );
    assert_eq!(
        refused(&|l| l.objects.objects[1].flags |= om_layout::sliding::UP),
        "Report object 2 slides up in a part with objects beyond the printable width; how \
         those slide is unmeasured"
    );

    // A fixed field in a group ends above the first sliding row.
    // Leaving it off the page must not change the lift of the label
    // below an empty field, or cause a read of the off-page value.
    let mut rows = layout.clone();
    let mut empty = field(1, 1, rect(24.0, 58.0, 694.0, 20.0));
    empty.flags |= om_layout::sliding::UP;
    let mut below = label(2, "Below", rect(24.0, 80.0, 200.0, 20.0), 12.0, false);
    below.flags |= om_layout::sliding::UP;
    let group = LayoutObject {
        id: 3,
        object_type: 8,
        bounds: Some(rect(24.0, 43.0, 694.0, 13.0)),
        group: Some(om_layout::GroupObject::default()),
        children: vec![4],
        ..Default::default()
    };
    let mut outside = field(4, 2, rect(593.0, 0.0, 101.0, 13.0));
    outside.parent = Some(3);
    rows.objects = ObjectStore {
        root: vec![1, 2, 3],
        objects: vec![empty, below, group, outside],
        ..Default::default()
    };
    let with_field = render(&rows).unwrap();
    // The group's top is 43. A member ending at 43 + 2 + 13 = 58
    // touches the first slider and is outside the measured case.
    rows.objects.objects[3].bounds = Some(rect(593.0, 2.0, 101.0, 13.0));
    assert!(render(&rows)
        .unwrap_err()
        .contains("beyond the printable width"));
    rows.objects.objects[3].bounds = Some(rect(593.0, 0.0, 101.0, 13.0));
    rows.objects.objects[3].flags |= om_layout::sliding::UP;
    assert!(render(&rows)
        .unwrap_err()
        .contains("beyond the printable width"));
    rows.objects.objects.pop();
    rows.objects.objects[2].children.clear();
    assert_eq!(with_field.bytes, render(&rows).unwrap().bytes);
}

#[test]
fn desktop_pdf_preserves_root_stacking_with_storage_fallbacks() {
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PDF_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let title = label(
        1,
        "VISIBLE LABEL",
        rect(24.0, 24.0, 220.0, 40.0),
        18.0,
        false,
    );
    let background = LayoutObject {
        id: 2,
        object_type: 5,
        bounds: Some(rect(12.0, 12.0, 260.0, 70.0)),
        style: Some(style(
            12.0,
            false,
            Some(Color {
                red: 0.7,
                green: 0.8,
                blue: 0.9,
                alpha: 1.0,
            }),
        )),
        ..Default::default()
    };
    let mut layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 100.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![2, 1],
            objects: vec![title, background],
            ..Default::default()
        },
        ..Default::default()
    };
    let first = crate::report::render_pdf(
        &layout,
        1,
        om_layout::pagination::PageSize::default(),
        &[],
        |o, _| Ok(o.text.clone().unwrap_or_default()),
    )
    .unwrap();
    std::fs::write(
        output.join("root-order-stored-text-first.pdf"),
        &first.bytes,
    )
    .unwrap();
    layout.objects.objects.swap(0, 1);
    let second = crate::report::render_pdf(
        &layout,
        1,
        om_layout::pagination::PageSize::default(),
        &[],
        |o, _| Ok(o.text.clone().unwrap_or_default()),
    )
    .unwrap();
    std::fs::write(
        output.join("root-order-stored-rectangle-first.pdf"),
        &second.bytes,
    )
    .unwrap();
    assert_eq!(
        first.bytes, second.bytes,
        "Storage order must not change the layout's stacking order"
    );
    // Repeated/missing root references do not duplicate objects, and an
    // unattached top-level label still follows the listed background.
    layout.objects.root = vec![2, 404, 2];
    let fallback = crate::report::render_pdf(
        &layout,
        1,
        om_layout::pagination::PageSize::default(),
        &[],
        |o, _| Ok(o.text.clone().unwrap_or_default()),
    )
    .unwrap();
    assert_eq!(fallback.bytes, first.bytes);
}

#[test]
fn preview_script_moves_physical_pages_and_keeps_browse_record_and_loop_exit() {
    let movement = |value| {
        let mut step = ScriptStep::new(16);
        step.value = value;
        step
    };
    let mut by_calc = movement(5);
    by_calc.set_calculation(0, Some(&calc("2")));
    let mut next_exit = movement(4);
    next_exit.flags |= flag::EXIT;
    let mut c = client(vec![
        movement(2), var("$last", "Get ( PageNumber )"),
        movement(4), var("$end", "Get ( LastError )"),
        movement(3), var("$previous", "Get ( PageNumber )"),
        movement(1), var("$first", "Get ( PageNumber )"),
        by_calc, var("$calculated", "Get ( PageNumber )"),
        ScriptStep::new(71), // Loop
        next_exit,
        ScriptStep::new(73), // End Loop
        exit("$last & \"|\" & $end & \"|\" & $previous & \"|\" & $first & \"|\" & $calculated & \"|\" & Get ( PageNumber ) & \"|\" & Get ( RecordNumber ) & \"|\" & Get ( RecordID )"),
    ]);
    c.server
        .lock()
        .unwrap()
        .scripts
        .get_mut("Root.fmp12")
        .unwrap()[0]
        .update_partner_indexes()
        .unwrap();
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        mode: om_data::runtime::Mode::Preview,
        placement: Some(crate::desktop::placement(
            &egui::Context::default(),
            None,
            true,
            0.0,
            false,
            0.0,
        )),
        ..Default::default()
    });
    assert_eq!(c.result(), "3|101|2|1|2|3|3|9");
    assert_eq!(c.session.s.file.window.state.index, 2);
    assert_eq!(c.session.s.file.window.state.record, Some(9));
    assert_eq!(c.session.s.file.window.state.preview_page, 2);
    assert!(!c
        .server
        .lock()
        .unwrap()
        .events
        .iter()
        .any(|e| e.ends_with(":write")));
}

#[test]
fn summary_page_context_matches_preview_and_pdf() {
    for merge_field in ["TotalPage", "SqlTotalPage"] {
        assert_summary_page_context(merge_field);
    }
}

fn assert_summary_page_context(merge_field: &str) {
    use om_data::host::{CalcNeed, FieldClass, SummaryDef, SummaryKind, WindowMode};
    let temporary = tempfile::tempdir().unwrap();
    let output = std::env::var_os("OM_PREVIEW_ARTIFACT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| temporary.path().to_owned());
    std::fs::create_dir_all(&output).unwrap();
    let path = output.join(format!("summary-page-context-{merge_field}.pdf"));
    let mut c = client(vec![
        pdf(&crate::scripting::files::file_line(&path), false),
        exit("Get ( LastError ) & \"|\" & Get ( PageNumber ) & \"|\" & Get ( WindowMode )"),
    ]);
    let mut schema = c.provider.calc_schema().unwrap().unwrap().as_ref().clone();
    schema.add_field(
        5,
        FieldDef {
            class: FieldClass::Summary,
            summary: Some(SummaryDef::new(SummaryKind::Total, 6)),
            ..FieldDef::data(7, "TotalPage", ValueType::Number)
        },
    );
    let cx = om_data::formula::Context::new(schema.names());
    let compiled = om_data::formula::compile(
        r#"GetValue ( ExecuteSQL ( "SELECT \"TotalPage\" FROM \"Rows\"" ; "" ; "" ) ; 1 )"#,
        &cx,
    )
    .unwrap();
    schema.add_field(
        5,
        FieldDef::calculation(
            8,
            "SqlTotalPage",
            ValueType::Number,
            om_data::formula::Formula {
                context: None,
                formatted: Some(compiled.tokens),
                polish: compiled.expr,
            },
            false,
        ),
    );
    let schema = Arc::new(schema);
    let mut document = document();
    document
        .layout
        .objects
        .objects
        .iter_mut()
        .find(|o| o.id == 10)
        .unwrap()
        .text_runs = vec![
        om_layout::TextRun::Literal("TotalPage ".into()),
        om_layout::TextRun::MergeField(merge_field.into()),
    ];
    c.session.s.file.schema = Some(Some(schema.clone()));
    c.session
        .s
        .file
        .rendered
        .insert(1, Some(Arc::new(document.clone())));
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        mode: om_data::runtime::Mode::Preview,
        preview_page: 2,
        placement: Some(crate::desktop::placement(
            &egui::Context::default(),
            None,
            true,
            0.0,
            false,
            0.0,
        )),
        ..Default::default()
    });
    assert_eq!(
        c.result(),
        "0|3|2",
        "report context must not leak into the script"
    );

    let mut session = crate::session::Session::new(
        crate::session::Target {
            host: "synthetic.invalid".into(),
            file: "Root.fmp12".into(),
            local: None,
        },
        25,
    );
    let key = session.select_layout(1);
    session
        .accept_render_layout(1, Ok(Some(document.clone())))
        .unwrap();
    session
        .accept_page(key, Ok(c.provider.records(1, 0, 25).unwrap()))
        .unwrap();
    session.go_to_preview(2);
    let mut calcs = crate::calc::Calculations::default();
    calcs.set_schema(Some(schema));
    let mut needs = vec![
        CalcNeed::Records { table: 5 },
        CalcNeed::FoundSet {
            occurrence: 5,
            table: 5,
        },
    ];
    needs.extend((1..=9).map(|record| CalcNeed::Record { table: 5, record }));
    *calcs.cache.get_mut() = c.provider.calc_data(&needs).unwrap();
    let mut info = crate::calc::session_info(
        &session,
        calcs.schema().map(AsRef::as_ref),
        "synthetic",
        WindowMode::Preview,
    );
    info.window = Some(Default::default());
    let state = crate::document::DocumentState::default();
    let globals = Default::default();
    let eval = crate::calc::Evaluator::new(&calcs, &session, &state, info, &globals).unwrap();
    let object = document.layout.objects.get(10).unwrap();
    let preview = eval.report_text(object, 5, 2, None).unwrap();
    assert_eq!(preview, "TotalPage 27");
    assert_eq!(eval.report_text(object, 5, 0, None).unwrap(), "TotalPage 9");
    assert_eq!(
        eval.report_text(object, 5, 1, None).unwrap(),
        "TotalPage 18"
    );
    // The portable PDF embeds this font and emits hex glyph strings. Check
    // the actual saved content without an external PDF tool dependency.
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let saved = std::fs::read(&path).unwrap();
    let saved = String::from_utf8_lossy(&saved);
    for expected in ["TotalPage 9", "TotalPage 18", &preview] {
        let glyphs: String = expected
            .chars()
            .map(|ch| format!("{:04X}", font.glyph_index(ch).unwrap().0))
            .collect();
        assert!(
            saved.contains(&format!("<{glyphs}> Tj")),
            "the saved PDF must contain its physical page value: {expected}"
        );
    }

    // Exporting from Browse without a desktop placement has the same report
    // page context while ordinary script selectors retain their existing
    // answers (PageNumber is unavailable without desktop geometry).
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    assert_eq!(c.result(), "0||0");
    let saved = std::fs::read(&path).unwrap();
    let saved = String::from_utf8_lossy(&saved);
    let glyphs: String = preview
        .chars()
        .map(|ch| format!("{:04X}", font.glyph_index(ch).unwrap().0))
        .collect();
    assert!(saved.contains(&format!("<{glyphs}> Tj")));
}

/// Container fields print as Browse shows them (#264): a picture placed by
/// its object's graphic format inside the field's content box, a file as
/// its icon above its name, and data that does not decode as an empty
/// field. Preview prepares the same page.
#[test]
fn container_fields_print_pictures_by_graphic_format_and_files_by_name() {
    use crate::report::{ContentContext, Pictures, ReportContent, ReportError};
    use om_data::calc::eval::StoredContainer;
    use om_data::calc::{Container, StreamType, Text};
    struct Containers;
    impl ReportContent for Containers {
        fn text(
            &mut self,
            object: &LayoutObject,
            _: ContentContext,
        ) -> Result<String, ReportError> {
            Ok(object.text.clone().unwrap_or_default())
        }
        fn container(
            &mut self,
            object: &LayoutObject,
            context: ContentContext,
        ) -> Result<Option<Arc<StoredContainer>>, ReportError> {
            let (name, kind, data) = match object.id {
                // The turned picture is on the first page only.
                44 if context.page > 0 => return Ok(None),
                // 40 x 20: red and blue halves, top left marked green.
                40 | 44 => {
                    let mut png = std::io::Cursor::new(Vec::new());
                    image::RgbaImage::from_fn(40, 20, |x, y| {
                        image::Rgba(if x < 20 && y < 6 {
                            [0, 255, 0, 255]
                        } else if x < 20 {
                            [255, 0, 0, 255]
                        } else {
                            [0, 0, 255, 255]
                        })
                    })
                    .write_to(&mut png, image::ImageFormat::Png)
                    .unwrap();
                    ("two.png", *b"PNGf", png.into_inner())
                }
                41 | 43 => ("notes.txt", *b"FILE", b"notes".to_vec()),
                42 => ("broken.png", *b"PNGf", b"\x89PNG\r\n\x1a\n broken".to_vec()),
                _ => return Ok(None),
            };
            Ok(Some(Arc::new(StoredContainer {
                data: Container {
                    text: Text::plain(name),
                    streams: vec![(StreamType(kind), data)],
                    ..Container::default()
                },
                intact: true,
                external: false,
            })))
        }
    }
    let mut document = document();
    let layout = &mut document.layout;
    layout.objects.objects.retain(|o| !(3..=8).contains(&o.id));
    let mut photo = field(40, 40, rect(12.0, 90.0, 100.0, 80.0));
    // Reduce or enlarge, keeping proportions, centered.
    photo.graphic_format = Some(om_layout::GraphicFormat(7));
    // A fractional border and inner padding were both visible in the
    // PDF clip even when the text had different padding.
    let style = photo.style.as_mut().unwrap();
    rounded(style, 0.0, 6, 0.25, Color::default());
    for (component, value) in [(2, 3.0), (3, 6.0)] {
        style
            .local_styles
            .as_mut()
            .unwrap()
            .components
            .push(om_layout::style::ComponentStyle {
                component,
                state: 1,
                properties: (101..=104)
                    .map(|id| Property {
                        id,
                        length: Some(om_layout::Length {
                            value,
                            unit: 6,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            });
    }
    // Same data, format and frame size: only the turn distinguishes
    // the two pictures in the cache.
    let mut turned = photo.clone();
    turned.id = 44;
    turned.bounds = Some(rect(430.0, 120.0, 100.0, 80.0));
    turned
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .push(Property {
            id: 613,
            int: Some(2700),
            ..Default::default()
        });
    // A file's name prints in its field's faces, underlined included.
    let mut notes = field(41, 41, rect(130.0, 90.0, 120.0, 80.0));
    notes.rich_text = Some(om_layout::StyledText {
        character_runs: vec![om_layout::StyledRun {
            range: 0..0,
            style: om_layout::CharacterStyle {
                faces: Some(1024),
                face_mask: Some(1024),
                ..Default::default()
            },
        }],
        ..Default::default()
    });
    // The 14-point Inter line fits 17 points before baseline rounding,
    // but the underline would reach below the content box.
    let mut tight_notes = notes.clone();
    tight_notes.id = 43;
    tight_notes.bounds = Some(rect(350.0, 90.0, 120.0, 17.0));
    tight_notes.rich_text.as_mut().unwrap().character_runs[0]
        .style
        .font_size = Some(14.0);
    layout.objects.objects.extend([
        photo,
        notes,
        field(42, 42, rect(270.0, 90.0, 60.0, 60.0)),
        tight_notes,
        turned,
    ]);
    layout.objects.root = layout.objects.objects.iter().map(|o| o.id).collect();
    let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap();
    let report =
        crate::report::render_pdf_with(layout, 1, paper.clone(), &[], &mut Containers).unwrap();
    let page = crate::report::prepare_page(
        layout,
        &report.plan,
        0,
        &Pictures::default(),
        &mut Containers,
    )
    .unwrap();
    let objects: Vec<_> = page.parts.iter().flat_map(|part| &part.objects).collect();
    let [clip, image] = objects.iter().find_map(|o| o.placed.clone()).unwrap();
    assert_eq!((clip.width(), clip.height()), (92.0, 72.0));
    // As wide as the content box, half as high, centered in it.
    assert!(
        (image.width() - clip.width()).abs() < 0.01,
        "{clip:?} {image:?}"
    );
    assert!((image.height() - clip.width() / 2.0).abs() < 0.01);
    assert!(((image.top - clip.top) - (clip.bottom - image.bottom)).abs() < 0.01);
    let file = objects.iter().find(|o| o.file_icon.is_some()).unwrap();
    let name: String = file
        .text
        .iter()
        .flat_map(|l| l.glyphs.iter().map(|g| g.2))
        .collect();
    assert_eq!(name, "notes.txt");
    assert!(
        file.text.iter().all(|line| line.underline),
        "{:?}",
        file.text
    );
    let tight = objects.iter().find(|o| o.bounds.height() == 17.0).unwrap();
    assert!(tight.file_icon.is_none());
    let [line] = tight.text.as_slice() else {
        panic!("expected one filename line, got {:?}", tight.text);
    };
    assert!(line.clip.is_none());
    let strokes = line.decorations();
    let [(stroke, _)] = strokes.as_slice() else {
        panic!("expected one underline, got {strokes:?}");
    };
    assert!(
        (stroke.bottom - tight.bounds.bottom).abs() < 0.01,
        "{stroke:?}"
    );
    assert_eq!(objects.iter().filter(|o| o.picture.is_some()).count(), 2);
    let raster = raster(&report.bytes, 0);
    let at = |x: f64, y: f64| raster.get_pixel(x as u32, y as u32).0;
    let middle = (image.top + image.bottom) / 2.0;
    assert_eq!(
        at(image.left + image.width() / 4.0, middle),
        [255, 0, 0, 255]
    );
    assert_eq!(
        at(image.right - image.width() / 4.0, middle),
        [0, 0, 255, 255]
    );
    let [frame, turned] = objects
        .iter()
        .filter_map(|o| o.placed.clone())
        .nth(1)
        .unwrap();
    assert!((turned.height() - frame.height()).abs() < 0.01);
    assert!((turned.width() - frame.height() / 2.0).abs() < 0.01);
    let center = (frame.left + frame.right) / 2.0;
    assert!((turned.left + turned.width() / 2.0 - center).abs() < 0.01);
    assert_eq!(at(turned.right - 5.0, frame.top + 10.0), [0, 255, 0, 255]);
    assert_eq!(at(center, frame.top + 10.0), [255, 0, 0, 255]);
    assert_eq!(at(center, frame.bottom - 10.0), [0, 0, 255, 255]);
    // The rest of the frame stays the field's own.
    assert_eq!(at(image.left + 5.0, clip.top + 2.0), [255, 255, 255, 255]);
    let images = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .matches("/Subtype /Image")
            .count()
    };
    assert_eq!(images(&report.bytes), 2);

    // Three pages, the second and third showing the upright picture only.
    // Within the container budget (both 40 x 20 pictures) the document is
    // the unbounded one, byte for byte. Past it (one picture, then none) the
    // cache lets a picture go and the document embeds it once its page is
    // written, freeing its samples; the upright picture decoded again for
    // the later pages uses the image already written. The cache keeps no
    // more than the budget, and every page prints as before
    // ([#930](https://github.com/OpenMaker-Dev/openmaker/issues/930)).
    let mut paper = paper;
    // The header, one 140-point body and the footer: a record a page.
    paper.height = paper.margins.top + paper.margins.bottom + 300.0;
    let report = crate::report::render_pdf_with(layout, 3, paper, &[], &mut Containers).unwrap();
    assert_eq!(report.plan.pages.len(), 3);
    assert_eq!(images(&report.bytes), 2);
    let picture = 40 * 20 * 4;
    for budget in [2 * picture, picture, 0] {
        let pictures = Pictures::with_container_budget(budget);
        let bounded = crate::report::render_planned(
            layout,
            report.plan.clone(),
            &mut Containers,
            Default::default(),
            Default::default(),
            &pictures,
        )
        .unwrap();
        assert_eq!(pictures.container_bytes(), budget, "{budget}");
        // After each page the writer holds no samples the cache let go.
        assert_eq!(pictures.writer_only(), [0; 3], "{budget}");
        assert_eq!(images(&bounded.bytes), 2, "{budget}");
        if budget == 2 * picture {
            assert!(bounded.bytes == report.bytes);
        }
        for page in 0..3 {
            let expected = self::raster(&report.bytes, page);
            assert!(self::raster(&bounded.bytes, page) == expected, "{budget}");
        }
    }
}

/// [`document`] with Signed (7, `$$signer & " / " & $who`) and Queried
/// (8, Signed read through ExecuteSQL) in the body, for a server with
/// `report_variables`.
pub(super) fn signed_document() -> RenderLayout {
    let mut document = document();
    let objects = &mut document.layout.objects;
    objects.objects.extend([
        field(11, 7, rect(360.0, 86.0, 170.0, 24.0)),
        field(12, 8, rect(360.0, 172.0, 170.0, 24.0)),
    ]);
    objects.root.extend([11, 12]);
    document
}

/// A report's calculations read the running script's variables (#596): a
/// `$$` variable of its file and a `$` variable of the script, as the
/// script set them before Save Records as PDF, on every record, directly
/// and through ExecuteSQL. A summary totals an unstored input that reads
/// the same variables, in the report and in the script's own calculation,
/// as a summary field and through GetSummary (#615). A step that unwinds
/// leaves them as they were.
#[test]
fn report_calculations_read_the_running_scripts_variables() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("signed.pdf");
    let rated = Arc::new(Mutex::new(Server {
        report_variables: true,
        ..Default::default()
    }));
    let mut totals = ScriptStep::new(103);
    totals.set_calculation(
        0,
        Some(&calc_in(
            &rated,
            "Get ( LastError ) & \"|\" & $$signer & \"|\" & $who & \"|\" & Rated & \"|\" \
             & RatedTotal & \"|\" & GetSummary ( RatedTotal ; RatedTotal )",
        )),
    );
    let mut c = client(vec![
        var("$$signer", "\"Ada\""),
        var("$who", "\"Lovelace\""),
        pdf(&crate::scripting::files::file_line(&path), false),
        totals,
    ]);
    {
        let mut server = c.server.lock().unwrap();
        server.report_variables = true;
        let mut document = signed_document();
        let total = document
            .layout
            .objects
            .objects
            .iter_mut()
            .find(|object| object.id == 10)
            .unwrap();
        total.text_runs = vec![
            om_layout::TextRun::Literal("Rated total ".into()),
            om_layout::TextRun::MergeField("RatedTotal".into()),
        ];
        server.refresh_render = Some(document);
    }
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    // Nine records, each Rated 10 with the script's variables.
    assert_eq!(
        c.result(),
        "0|Ada|Lovelace|10|90|90",
        "{:?}",
        crate::scripting::host::last_failure()
    );
    let pdf = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    // Twice each record, over the three pages: Signed and Queried.
    assert_eq!(text_origins(&pdf, 3, "Ada / Lovelace").len(), 18);
    assert_eq!(text_origins(&pdf, 3, "Rated total 90").len(), 3);

    // The worker lends copies: one it unwinds with is dropped, and the
    // script keeps its own.
    let mut store = Store;
    let mut io = Io {
        provider: &mut c.provider,
        files: &mut c.files,
        store: &mut store,
        jobs: &c.jobs,
        responses: &c.responses,
    };
    let mut host = WorkerHost::new(&mut io, &mut c.session.s);
    let (mut locals, mut globals) = (Variables::new(), Variables::new());
    globals.set("$$keep", 1, Value::text("kept"));
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let variables = om_data::runtime::StepVariables {
            locals: &mut locals,
            globals: &mut globals,
            script: Default::default(),
        };
        host.lend(variables, |host| {
            host.report_record = Some((9, 0, 0));
            use om_data::calc::eval::{CalcHost, VarScope};
            let lent = CalcHost::variables(host, VarScope::Global);
            lent.set("$$keep", 1, Value::text("changed"));
            panic!("a report read unwinds");
        })
    }));
    assert!(unwound.is_err());
    assert_eq!(
        format!("{:?}", globals.get("$$keep", 1)),
        format!("{:?}", Some(&Value::text("kept")))
    );
}

/// A field that assigns a variable is evaluated as often with checked
/// conditional formats as without
/// ([#1366](https://github.com/OpenMaker-Dev/openmaker/issues/1366)):
/// once for its formats and once to print it. A counter in it reaches 2,
/// 4 and so on to 18 over nine records. FileMaker's order is unmeasured.
#[test]
fn formatted_report_fields_keep_their_evaluation_order() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("counted.pdf");
    let mut c = client(vec![
        var("$$counter", "0"),
        pdf(&crate::scripting::files::file_line(&path), false),
        exit("Get ( LastError ) & \"|\" & $$counter"),
    ]);
    {
        let mut server = c.server.lock().unwrap();
        server.report_variables = true;
        let mut document = conditional_document();
        let text = &mut document.layout.objects.objects[2];
        let field = text.field_obj.as_mut().unwrap();
        field.field_spec.as_mut().unwrap().field_key = 17;
        text.calcs.hide = Some(conditional_formula("0"));
        text.calcs.conditions[0].formula = Some(conditional_formula("1"));
        server.refresh_render = Some(document);
    }
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    assert_eq!(
        c.result(),
        "0|18",
        "{:?}",
        crate::scripting::host::last_failure()
    );
    let pdf = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    let printed: Vec<u32> = (1..=18)
        .filter(|n| !text_origins(&pdf, 3, &format!("Count {n}")).is_empty())
        .collect();
    assert_eq!(printed, [2, 4, 6, 8, 10, 12, 14, 16, 18]);
}

/// Character runs that differ only in color print each in its own, as
/// Browse colors them: a line keeps its baseline and wrapping and changes
/// color where its runs do, each part from where the previous one ends
/// (#106). Stored styles compare every byte but the color's, so an explicit
/// size 0 differs from an unset size. A single merge field prints in the
/// opening run's style. A caption and a following unstyled merge field
/// share the caption's baseline, and Preview reads them as one label. A
/// size override on the first of two literal runs uses the greater ascent
/// for both. Incomplete partitions, other mixed sizes and multicolor merged
/// values still refuse output.
#[test]
fn character_runs_print_in_their_own_colors() {
    use om_layout::{CharacterStyle, StyledRun};
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let advance = |text: &str| {
        text.chars()
            .map(|ch| {
                f64::from(
                    font.glyph_hor_advance(font.glyph_index(ch).unwrap())
                        .unwrap(),
                )
            })
            .sum::<f64>()
            * 12.0
            / f64::from(font.units_per_em())
    };
    // A stored color-only style (mask 0x0004, layout-model.md 8.1), and the
    // same with an explicit size of 0 (mask 0x0006).
    let stored = |mask: u16, rgb: [u8; 3]| {
        let mut raw = mask.to_be_bytes().to_vec();
        raw.extend([0; 6]);
        raw.extend([rgb[0], rgb[1], rgb[2], 255]);
        CharacterStyle {
            color: Some(Color {
                red: f32::from(rgb[0]) / 255.0,
                green: f32::from(rgb[1]) / 255.0,
                blue: f32::from(rgb[2]) / 255.0,
                alpha: 1.0,
            }),
            raw,
            ..Default::default()
        }
    };
    // "Grüße", a CRLF, then a line that wraps after "overdue ": black up to
    // "overdue", red from there on, across the wrap.
    let text = "Grüße\r\nTotal overdue item";
    let red_from = text.find("overdue").unwrap();
    let width = advance("Total overdue ") + 3.0;
    let mut colored = label(1, text, rect(12.0, 10.0, width, 60.0), 12.0, false);
    colored.rich_text.as_mut().unwrap().character_runs = vec![
        StyledRun {
            range: 0..red_from,
            style: stored(4, [0, 0, 0]),
        },
        StyledRun {
            range: red_from..text.len(),
            style: stored(4, [255, 0, 0]),
        },
    ];
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 100.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1],
            objects: vec![colored],
            ..Default::default()
        },
        ..Default::default()
    };
    let render = |layout: &Layout, value: &'static str| {
        let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap();
        crate::report::render_pdf(layout, 1, paper, &[], move |_, _| Ok(value.to_owned()))
            .map(|report| String::from_utf8_lossy(&report.bytes).into_owned())
            .map_err(|e| (e.code, e.message))
    };
    let pdf = render(&layout, text).unwrap();
    let origin = |word: &str| {
        let found = text_origins(&pdf, 1, word);
        assert_eq!(found.len(), 1, "{word}: {found:?}");
        found[0]
    };
    let (first, total, overdue, item) = (
        origin("Grüße"),
        origin("Total "),
        origin("overdue "),
        origin("item"),
    );
    // "overdue " continues "Total "'s line, at its advance, on its baseline;
    // "item" wraps to the next line, at the line's start.
    assert!(
        (overdue.1 - total.1 - advance("Total ")).abs() < 0.01,
        "{total:?} {overdue:?}"
    );
    assert_eq!(overdue.2, total.2);
    assert_eq!(item.1, total.1);
    assert!(
        first.2 > total.2 && total.2 > item.2,
        "{first:?} {total:?} {item:?}"
    );
    // Each part is filled in its color, set just before it.
    let fill_before = |word: &str| {
        let glyphs: String = word
            .chars()
            .map(|ch| format!("{:04X}", font.glyph_index(ch).unwrap().0))
            .collect();
        let at = pdf.find(&format!("<{glyphs}> Tj")).unwrap();
        let fill = pdf[..at]
            .lines()
            .rev()
            .find(|l| l.ends_with(" rg"))
            .unwrap();
        fill.to_owned()
    };
    for (word, fill) in [
        ("Grüße", "0 0 0 rg"),
        ("Total ", "0 0 0 rg"),
        ("overdue ", "1 0 0 rg"),
        ("item", "1 0 0 rg"),
    ] {
        assert_eq!(fill_before(word), fill, "{word}");
    }

    fn runs(layout: &mut Layout) -> &mut Vec<om_layout::StyledRun<CharacterStyle>> {
        &mut layout.objects.objects[0]
            .rich_text
            .as_mut()
            .unwrap()
            .character_runs
    }
    // Merged or calculated text is not the text the runs are stored for.
    let several = "Report object 1's text is in several colors and is merged, calculated or \
                   transformed; only its text as written can print in them";
    assert_eq!(
        render(&layout, "Grüße\r\nTotal 3 overdue").unwrap_err(),
        (3, several.to_owned())
    );
    // One whole reference: its closing delimiter's different size and
    // color do not format any part of the displayed replacement (8.2).
    let mut merged = layout.clone();
    let reference = "<<Name>>";
    let mut object = label(1, reference, rect(12.0, 10.0, width, 60.0), 12.0, false);
    object.text_runs = vec![om_layout::TextRun::MergeField("Name".into())];
    object.merge_source = Some(reference.into());
    merged.objects.objects[0] = object;
    let uniform = render(&merged, "Ada").unwrap();
    let pieces = runs(&mut merged);
    pieces[0].range.end = 6;
    let mut closing = stored(6, [255, 0, 0]);
    closing.raw[7] = 10;
    closing.font_size = Some(10.0);
    pieces.push(StyledRun {
        range: 6..reference.len(),
        style: closing,
    });
    assert_eq!(render(&merged, "Ada").unwrap(), uniform);
    // Two measured runs on a shared baseline. Use a synthetic caption
    // with the same advance and a field name shorter than its stored token.
    let source = "Daily Balance:<<\u{1}\u{2}\u{10}0003D00002028123>>";
    let mut total = label(1, source, rect(12.0, 10.0, 510.0, 17.0), 12.0, false);
    total.resolve_merge_fields(&["Due".to_owned()]);
    let local = total.style.as_mut().unwrap().local_styles.as_mut().unwrap();
    local.components[0].properties.push(Property {
        id: 74,
        int: Some(3),
        ..Default::default()
    });
    let rich = total.rich_text.as_mut().unwrap();
    rich.paragraph_runs.clear();
    rich.character_runs = vec![
        StyledRun {
            range: 0..14,
            style: CharacterStyle {
                font_id: Some(1),
                font_family: Some("arial,sans-serif".to_owned()),
                font_size: Some(11.0),
                raw: vec![0, 3, 0, 1, 0, 0, 0, 11, 0, 0, 0, 255, 0],
                ..Default::default()
            },
        },
        StyledRun {
            range: 14..source.len(),
            style: CharacterStyle {
                raw: vec![0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 255, 0],
                ..Default::default()
            },
        },
    ];
    let mut summary = layout.clone();
    summary.objects.objects[0] = total;
    let pdf = render(&summary, "Daily Balance:$0.00").unwrap();
    let page = pdf.split("endstream").next().unwrap();
    assert!(page.contains("/F3 11 Tf") && page.contains("/F3 12 Tf"));
    let starts: Vec<_> = page
        .lines()
        .filter(|s| s.ends_with(" Tm"))
        .map(|s| {
            let mut numbers = s.split_whitespace().skip(4);
            let x: f64 = numbers.next().unwrap().parse().unwrap();
            let y: f64 = numbers.next().unwrap().parse().unwrap();
            (x, y)
        })
        .collect();
    assert_eq!(starts.len(), 2);
    assert!((starts[1].0 - starts[0].0 - 70.312988).abs() < 0.001);
    let paper = om_layout::pagination::PageSize::for_layout(&summary).unwrap();
    let right = paper.margins.left + 12.0 + 510.0 - 1.0;
    assert!((right - starts[1].0 - 30.029297).abs() < 0.001);
    assert_eq!(starts[1].1, starts[0].1);
    assert!((paper.height - starts[0].1 - paper.margins.top - 21.0).abs() < 0.001);
    let empty = render(&summary, "Daily Balance:").unwrap();
    assert_eq!(
        empty
            .split("endstream")
            .next()
            .unwrap()
            .matches(" Tj")
            .count(),
        1
    );
    // Preview paints each run in its own size, but reads the caption and
    // its value as one label, as written, and the caption alone when the
    // value is empty. Another text object on the same baseline keeps its
    // own label.
    let mut row = summary.clone();
    let mut note = row.objects.objects[0].clone();
    note.id = 2;
    note.bounds = Some(rect(12.0, 10.0, 60.0, 17.0));
    note.text_runs = vec![om_layout::TextRun::Literal("Note".into())];
    note.merge_source = None;
    let rich = note.rich_text.as_mut().unwrap();
    rich.text = "Note".into();
    rich.character_runs.truncate(1);
    rich.character_runs[0].range = 0..4;
    row.objects.root.push(2);
    row.objects.objects.push(note);
    let exposed = |value: &'static str| {
        use egui_kittest::kittest::{NodeT, Queryable};
        let paper = om_layout::pagination::PageSize::for_layout(&row).unwrap();
        let mut content = |object: &LayoutObject, _| {
            Ok::<_, crate::report::ReportError>(if object.id == 1 { value } else { "Note" }.into())
        };
        let plan = (crate::report::render_pdf(&row, 1, paper, &[], &mut content).unwrap()).plan;
        let scene =
            crate::report::prepare_page(&row, &plan, 0, &Default::default(), &mut content).unwrap();
        let sizes: Vec<Vec<(f64, f64)>> = (scene.parts.iter().flat_map(|part| &part.objects))
            .map(|object| object.text.iter().map(|l| (l.size, l.baseline)).collect())
            .collect();
        let preview = egui_kittest::Harness::builder()
            .with_context_setup(crate::theme::install)
            .build_ui(move |ui| crate::preview::paint(ui, &scene, &plan.paper));
        let mut labels: Vec<String> = (preview.query_all_by_role(egui::accesskit::Role::Label))
            .map(|node| node.accesskit_node().value().unwrap())
            .collect();
        labels.sort();
        (sizes, labels)
    };
    let (sizes, labels) = exposed("Daily Balance:$0.00");
    let baseline = sizes[0][0].1;
    assert_eq!(
        sizes,
        [
            vec![(11.0, baseline), (12.0, baseline)],
            vec![(11.0, baseline)]
        ]
    );
    assert_eq!(labels, ["Daily Balance:$0.00", "Note"]);
    let (sizes, labels) = exposed("Daily Balance:");
    assert_eq!(sizes, [vec![(11.0, baseline)], vec![(11.0, baseline)]]);
    assert_eq!(labels, ["Daily Balance:", "Note"]);
    assert_eq!(render(&summary, "Daily Balance:1\n2").unwrap_err().0, 3);
    // A style on the field itself puts the pair outside the measured case.
    let mut styled = summary.clone();
    runs(&mut styled)[1].style = stored(4, [255, 0, 0]);
    assert_eq!(render(&styled, "Daily Balance:$0.00").unwrap_err().0, 3);
    // A much smaller caption would push the value's ink above the box.
    let mut small = summary.clone();
    let rich = small.objects.objects[0].rich_text.as_mut().unwrap();
    rich.character_runs[0].style.font_size = Some(6.0);
    rich.character_runs[0].style.raw[7] = 6;
    assert_eq!(render(&small, "Daily Balance:$0.00").unwrap_err().0, 3);
    // Each run fits separately but their combined advance exceeds the box.
    summary.objects.objects[0].bounds = Some(rect(12.0, 10.0, 100.0, 17.0));
    assert_eq!(render(&summary, "Daily Balance:$0.00").unwrap_err().0, 3);

    // A literal prefix changes size, the colon keeps the object's size.
    // The larger run sets the baseline in either order.
    let mut pair = layout.clone();
    let mut caption = label(1, "Due:", rect(12.0, 10.0, 76.0, 17.0), 10.0, false);
    caption.text_runs = vec![om_layout::TextRun::Literal("Due:".into())];
    let local = caption
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap();
    local.components[0].properties.push(Property {
        id: 74,
        int: Some(3),
        ..Default::default()
    });
    pair.objects.objects[0] = caption;
    for size in [7u8, 11] {
        pair.objects.objects[0]
            .rich_text
            .as_mut()
            .unwrap()
            .character_runs = vec![
            StyledRun {
                range: 0..3,
                style: CharacterStyle {
                    font_size: Some(f64::from(size)),
                    raw: vec![0, 2, 0, 1, 0, 0, 0, size, 0, 0, 0, 255, 0],
                    ..Default::default()
                },
            },
            StyledRun {
                range: 3..4,
                style: CharacterStyle {
                    raw: vec![0, 0, 0, 1, 0, 0, 0, 10, 0, 0, 0, 255, 0],
                    ..Default::default()
                },
            },
        ];
        let pdf = render(&pair, "Due:").unwrap();
        let (_, x, y) = text_origins(&pdf, 1, "Due")[0];
        let (_, colon, baseline) = text_origins(&pdf, 1, ":")[0];
        assert_eq!(baseline, y);
        let ascent =
            f64::from(font.ascender()) * f64::from(size.max(10)) / f64::from(font.units_per_em());
        assert_eq!(paper.height - y, paper.margins.top + 11.0 + ascent.round());
        assert!((colon - x - advance("Due") * f64::from(size) / 12.0).abs() < 0.001);
        assert!((paper.margins.left + 87.0 - colon - advance(":") * 10.0 / 12.0).abs() < 0.001);
    }
    assert_eq!(render(&pair, "Due!").unwrap_err().0, 3);
    // In Preview, a 650-point layout on Letter with "Due" at 7 points puts
    // "Due" below the part's bottom and the colon past the printable width.
    // Neither shows, so the one "Due:" label marks no area, not the box
    // joining the two edges the runs are cut at
    // ([#2152](https://github.com/OpenMaker-Dev/openmaker/issues/2152)).
    {
        use egui_kittest::kittest::{NodeT, Queryable};
        let mut cut = pair.clone();
        cut.def.as_mut().unwrap().base_width = 650.0;
        let paper = om_layout::pagination::PageSize::for_layout(&cut).unwrap();
        let caption = &mut cut.objects.objects[0];
        caption.bounds = Some(rect(paper.printable_width() - 70.0, 97.0, 76.0, 17.0));
        let due = &mut caption.rich_text.as_mut().unwrap().character_runs[0].style;
        due.font_size = Some(7.0);
        due.raw[7] = 7;
        let mut content = |_: &LayoutObject, _| Ok::<_, crate::report::ReportError>("Due:".into());
        let plan = (crate::report::render_pdf(&cut, 1, paper, &[], &mut content).unwrap()).plan;
        let scene =
            crate::report::prepare_page(&cut, &plan, 0, &Default::default(), &mut content).unwrap();
        let preview = egui_kittest::Harness::builder()
            .with_context_setup(crate::theme::install)
            .build_ui(move |ui| crate::preview::paint(ui, &scene, &plan.paper));
        let nodes: Vec<(String, egui::Rect)> = (preview
            .query_all_by_role(egui::accesskit::Role::Label))
        .map(|node| (node.accesskit_node().value().unwrap(), node.rect()))
        .collect();
        assert_eq!(nodes.len(), 1, "{nodes:?}");
        assert_eq!(nodes[0].0, "Due:");
        assert_eq!(nodes[0].1.area(), 0.0, "{nodes:?}");
    }

    // An explicit size of 0 is not an unset size, nor are two sizes one.
    let mixed = (3, "Mixed character styles are unsupported".to_owned());
    let mut sized = layout.clone();
    runs(&mut sized)[1].style = stored(6, [255, 0, 0]);
    assert_eq!(render(&sized, text).unwrap_err(), mixed);
    let mut sized = layout.clone();
    runs(&mut sized)[1].style.raw[7] = 18;
    runs(&mut sized)[1].style.font_size = Some(18.0);
    assert_eq!(render(&sized, text).unwrap_err(), mixed);
    // A size given only decoded, with the stored bytes unchanged, too.
    let mut sized = layout.clone();
    runs(&mut sized)[1].style.font_size = Some(18.0);
    assert_eq!(render(&sized, text).unwrap_err(), mixed);
    // One style stored in a length the decoder does not read still prints,
    // as before, in one color, and two copies of it as one.
    let mut odd = layout.clone();
    let style = CharacterStyle {
        raw: vec![0; 14],
        ..Default::default()
    };
    for run in runs(&mut odd) {
        run.style = style.clone();
    }
    assert!(render(&odd, text).is_ok());
    // A field's layout runs in two colors refuse, its filename included.
    let mut field = layout.clone();
    field.objects.objects[0].object_type = 1;
    assert_eq!(render(&field, "notes.txt").unwrap_err(), mixed);
    // Runs that leave a gap, or overlap, are not the text's partition.
    let mut gap = layout.clone();
    runs(&mut gap)[1].range.start += 1;
    assert_eq!(
        render(&gap, text).unwrap_err(),
        (
            3,
            "Report object 1's character runs do not cover its text in order".to_owned()
        )
    );
}

/// Preview exposes each line of a wrapped label where it draws it: one
/// label per line, from the line's start across its advances and from its
/// ascent to its descent, inside the object's frame. An upright label's
/// lines stack downwards; a label turned counterclockwise reads upwards,
/// its lines side by side from the left
/// ([#2152](https://github.com/OpenMaker-Dev/openmaker/issues/2152)).
#[test]
fn preview_exposes_each_line_of_a_label_where_it_is_drawn() {
    use egui_kittest::kittest::{NodeT, Queryable};
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let advance = |text: &str, size: f64| {
        text.chars()
            .map(|ch| {
                f64::from(
                    font.glyph_hor_advance(font.glyph_index(ch).unwrap())
                        .unwrap(),
                )
            })
            .sum::<f64>()
            * size
            / f64::from(font.units_per_em())
    };
    // Each word wraps to a line of its own.
    let text = "one two three";
    let upright = label(
        1,
        text,
        rect(12.0, 10.0, advance("three", 12.0) + 4.0, 60.0),
        12.0,
        false,
    );
    // Laid out across the turned frame's height.
    let mut turned = label(
        2,
        text,
        rect(100.0, 10.0, 40.0, advance("three", 10.0) + 4.0),
        10.0,
        false,
    );
    turned
        .style
        .as_mut()
        .unwrap()
        .local_styles
        .as_mut()
        .unwrap()
        .components[0]
        .properties
        .push(Property {
            id: 613,
            int: Some(900),
            ..Default::default()
        });
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![Part {
            part_type: 4,
            height: 100.0,
            ..Default::default()
        }],
        objects: ObjectStore {
            root: vec![1, 2],
            objects: vec![upright, turned],
            ..Default::default()
        },
        ..Default::default()
    };
    let paper = om_layout::pagination::PageSize::for_layout(&layout).unwrap();
    let mut content = |object: &LayoutObject, _| {
        Ok::<_, crate::report::ReportError>(object.text.clone().unwrap_or_default())
    };
    let plan = (crate::report::render_pdf(&layout, 1, paper, &[], &mut content).unwrap()).plan;
    let scene =
        crate::report::prepare_page(&layout, &plan, 0, &Default::default(), &mut content).unwrap();
    // Preview draws a page at 100% 16 points inside its gutter.
    let frames: Vec<egui::Rect> = (scene.parts.iter().flat_map(|part| &part.objects))
        .map(|object| {
            let b = &object.bounds;
            egui::Rect::from_min_max(
                egui::pos2(b.left as f32, b.top as f32),
                egui::pos2(b.right as f32, b.bottom as f32),
            )
            .translate(egui::vec2(16.0, 16.0))
        })
        .collect();
    let preview = egui_kittest::Harness::builder()
        .with_context_setup(crate::theme::install)
        .build_ui(move |ui| crate::preview::paint(ui, &scene, &plan.paper));
    let nodes: Vec<(String, egui::Rect)> = preview
        .query_all_by_role(egui::accesskit::Role::Label)
        .map(|node| (node.accesskit_node().value().unwrap(), node.rect()))
        .collect();
    assert_eq!(nodes.len(), 6, "{nodes:?}");
    for (frame, turned) in frames.into_iter().zip([false, true]) {
        let mut lines: Vec<_> = (nodes.iter())
            .filter(|(_, line)| frame.intersects(*line))
            .collect();
        if turned {
            lines.sort_by(|a, b| a.1.min.x.total_cmp(&b.1.min.x));
        } else {
            lines.sort_by(|a, b| a.1.min.y.total_cmp(&b.1.min.y));
        }
        let labels: Vec<_> = lines.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["one ", "two ", "three"], "{lines:?}");
        for pair in lines.windows(2) {
            let (a, b) = (pair[0].1, pair[1].1);
            if turned {
                assert!(a.right() <= b.left() + 0.1, "{a:?} {b:?}");
            } else {
                assert!(a.bottom() <= b.top() + 0.1, "{a:?} {b:?}");
            }
        }
        for (_, line) in lines {
            assert!(frame.expand(0.1).contains_rect(*line), "{frame:?} {line:?}");
            assert_eq!(line.height() > line.width(), turned, "{line:?}");
        }
    }
}

/// Underlined and struck-through text prints with a stroke under, or
/// through, its glyphs, from the line's start to its last that is not a
/// space, at the bundled face's metrics (#106). Word and double underline
/// still refuse with 3.
#[test]
fn underlined_and_struck_through_text_prints_its_strokes() {
    let font =
        ttf_parser::Face::parse(include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0).unwrap();
    let unit = 12.0 / f64::from(font.units_per_em());
    let advance = |text: &str| {
        text.chars()
            .map(|ch| {
                f64::from(
                    font.glyph_hor_advance(font.glyph_index(ch).unwrap())
                        .unwrap(),
                )
            })
            .sum::<f64>()
            * unit
    };
    let masked = |faces: u16, mask: Option<u16>| {
        let mut decorated = label(1, "Due now ", rect(12.0, 10.0, 300.0, 20.0), 12.0, false);
        let run = &mut decorated.rich_text.as_mut().unwrap().character_runs[0].style;
        run.faces = Some(faces);
        run.face_mask = mask;
        Layout {
            def: Some(LayoutDef {
                base_width: 540.0,
                ..Default::default()
            }),
            parts: vec![Part {
                part_type: 4,
                height: 100.0,
                ..Default::default()
            }],
            objects: ObjectStore {
                root: vec![1],
                objects: vec![decorated],
                ..Default::default()
            },
            ..Default::default()
        }
    };
    let layout = |faces: u16| masked(faces, Some(faces | 256));
    let render = |layout: &Layout| {
        let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap();
        crate::report::render_pdf(layout, 1, paper, &[], |o, _| {
            Ok(o.text.clone().unwrap_or_default())
        })
        .map(|report| String::from_utf8_lossy(&report.bytes).into_owned())
        .map_err(|e| (e.code, e.message))
    };
    // The filled rectangles of a page's content: (x, y, width, height).
    let fills = |pdf: &str| {
        let lines: Vec<&str> = pdf.lines().collect();
        (lines.windows(2))
            .filter(|w| w[0].ends_with(" re") && w[1] == "f")
            .map(|w| {
                let n: Vec<f64> = w[0]
                    .split_whitespace()
                    .filter_map(|n| n.parse().ok())
                    .collect();
                (n[0], n[1], n[2], n[3])
            })
            .collect::<Vec<_>>()
    };
    let plain = fills(&render(&layout(0)).unwrap());
    for (faces, metrics) in [
        (1024, font.underline_metrics().unwrap()),
        (1, font.strikeout_metrics().unwrap()),
    ] {
        let pdf = render(&layout(faces)).unwrap();
        let origin = text_origins(&pdf, 1, "Due now ");
        assert_eq!(origin.len(), 1, "{faces}");
        let (_, x, baseline) = origin[0];
        let stroke: Vec<_> = fills(&pdf)
            .into_iter()
            .filter(|f| !plain.contains(f))
            .collect();
        assert_eq!(stroke.len(), 1, "{faces}: {stroke:?}");
        let (left, bottom, width, height) = stroke[0];
        let thickness = f64::from(metrics.thickness) * unit;
        // The stroke's top is the metric's position above the baseline.
        let top = baseline + f64::from(metrics.position) * unit;
        assert!((left - x).abs() < 0.01, "{faces}: {stroke:?}");
        assert!(
            (width - advance("Due now")).abs() < 0.01,
            "{faces}: {stroke:?}"
        );
        assert!((height - thickness).abs() < 0.01, "{faces}: {stroke:?}");
        assert!((bottom + height - top).abs() < 0.01, "{faces}: {stroke:?}");
    }
    // A face the run's mask leaves out, or turns off, draws nothing; a run
    // built without a mask sets every face it has.
    let strokes = |layout: &Layout| {
        let fills = fills(&render(layout).unwrap());
        fills.into_iter().filter(|f| !plain.contains(f)).count()
    };
    assert_eq!(strokes(&masked(1024, Some(256))), 0);
    assert_eq!(strokes(&masked(0, Some(1024))), 0);
    assert_eq!(strokes(&masked(1024, None)), 1);
    // A run underlined beside one that is not is a mixed style.
    let mut mixed = layout(1024);
    let rich = mixed.objects.objects[0].rich_text.as_mut().unwrap();
    let mut off = rich.character_runs[0].clone();
    off.style.faces = Some(0);
    (rich.character_runs[0].range, off.range) = (0..4, 4..8);
    rich.character_runs.push(off);
    assert_eq!(
        render(&mixed).unwrap_err(),
        (3, "Mixed character styles are unsupported".to_owned())
    );
    // A glyph advance wider than a narrow label's text box keeps its stroke
    // inside the box: an 8-point label, less its 1-point insets.
    let mut narrow = layout(1024);
    let object = &mut narrow.objects.objects[0];
    object.bounds = Some(rect(12.0, 10.0, 8.0, 40.0));
    object.text = Some("I".into());
    let run = &mut object.rich_text.as_mut().unwrap().character_runs[0];
    run.range = 0..1;
    run.style.font_size = Some(24.0);
    object.rich_text.as_mut().unwrap().text = "I".into();
    object.rich_text.as_mut().unwrap().paragraph_runs[0].range = 0..1;
    let (_, _, width, _) = (fills(&render(&narrow).unwrap()).into_iter())
        .find(|f| !plain.contains(f))
        .unwrap();
    assert!(width <= 6.0 + 0.01, "{width}");
    // Word underline (64) and double underline (128) are refused.
    for faces in [64, 128] {
        assert_eq!(
            render(&layout(faces)).unwrap_err(),
            (
                3,
                "Only regular, bold, italic, underlined and struck-through report text is \
                 supported"
                    .to_owned()
            ),
            "{faces}"
        );
    }
}

/// `{{PageNumber}}` prints each page's number, in a static label and in a
/// merge text's literal (any case), as FileMaker Pro 26.0.3's Save Records
/// as PDF wrote it on page *n* (calc-functions.md, O4), without touching
/// the merged field's value. An unclosed `{{` prints as it is, and a
/// symbol is read within one literal run, never across a merged field.
/// `{{PageCount}}` and symbols Browse does not show refuse, as do merge
/// variables and other symbols in an object whose data format presents
/// values.
#[test]
fn page_number_symbols_print_each_pages_number() {
    use om_layout::TextRun::{Literal, MergeField};
    let mut merged = label(3, "No.", rect(320.0, 610.0, 200.0, 24.0), 11.0, false);
    merged.text_runs = vec![
        Literal("No. {{pagenumber}} ".into()),
        MergeField("Name".into()),
    ];
    let mut noted = label(
        5,
        "Note {{ <<Name>> / Page {{PageNumber}}",
        rect(12.0, 60.0, 400.0, 20.0),
        12.0,
        false,
    );
    noted.text_runs = vec![
        Literal("Note {{ ".into()),
        MergeField("Name".into()),
        Literal(" / Page {{PageNumber}}".into()),
    ];
    // A merged field whose name holds the symbol keeps its name.
    let mut named = label(
        6,
        "<<Name {{PageNumber}}>> / Page {{PageNumber}}",
        rect(12.0, 85.0, 400.0, 20.0),
        12.0,
        false,
    );
    named.text_runs = vec![
        MergeField("Name {{PageNumber}}".into()),
        Literal(" / Page {{PageNumber}}".into()),
    ];
    // Literal text that looks like a placeholder is numbered as text.
    let mut angled = label(
        7,
        "<<Page {{PageNumber}}>> / <<Name>>",
        rect(12.0, 110.0, 400.0, 20.0),
        12.0,
        false,
    );
    angled.text_runs = vec![
        Literal("<<Page {{PageNumber}}>> / ".into()),
        MergeField("Name".into()),
    ];
    // A label the runs do not spell is numbered by whole symbols outside
    // placeholders, by number too.
    let mut stored = label(
        8,
        "Page {{1015}} of <<Name>> (draft)",
        rect(12.0, 135.0, 400.0, 20.0),
        12.0,
        false,
    );
    stored.text_runs = vec![
        Literal("Page {{1015}} of ".into()),
        MergeField("Name".into()),
    ];
    let layout = Layout {
        def: Some(LayoutDef {
            base_width: 540.0,
            ..Default::default()
        }),
        parts: vec![
            Part {
                part_type: 4,
                height: 600.0,
                ..Default::default()
            },
            Part {
                part_type: 7,
                top: 600.0,
                height: 40.0,
                ..Default::default()
            },
        ],
        objects: ObjectStore {
            root: vec![1, 2, 3, 4, 5, 6, 7, 8],
            objects: vec![
                label(1, "Body", rect(12.0, 10.0, 200.0, 20.0), 12.0, false),
                label(
                    2,
                    "Page {{PageNumber}}",
                    rect(12.0, 610.0, 200.0, 24.0),
                    11.0,
                    false,
                ),
                merged,
                label(4, "Draft {{", rect(12.0, 35.0, 200.0, 20.0), 12.0, false),
                noted,
                named,
                angled,
                stored,
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let render = |layout: &Layout| {
        let paper = om_layout::pagination::PageSize::for_layout(layout).unwrap();
        crate::report::render_pdf(layout, 2, paper, &[], |o, _| {
            Ok(match o.text_runs.as_slice() {
                [] => o.text.clone().unwrap_or_default(),
                runs => runs
                    .iter()
                    .map(|run| match run {
                        Literal(text) => text.clone(),
                        // A value that holds the symbol stays as it is.
                        _ => "{{PageNumber}}".to_owned(),
                    })
                    .collect(),
            })
        })
        .map_err(|e| e.message)
    };
    let report = render(&layout).unwrap();
    assert_eq!(report.plan.pages.len(), 2);
    let pdf = String::from_utf8_lossy(&report.bytes).into_owned();
    for (page, number) in [(0, "1"), (1, "2")] {
        let labels = text_origins(&pdf, 2, &format!("Page {number}"));
        assert_eq!(labels.iter().map(|o| o.0).collect::<Vec<_>>(), [page]);
        let merge = format!("No. {number} {{{{PageNumber}}}}");
        let merged = text_origins(&pdf, 2, &merge);
        assert_eq!(
            merged.iter().map(|o| o.0).collect::<Vec<_>>(),
            [page],
            "{merge}"
        );
        let note = format!("Note {{{{ {{{{PageNumber}}}} / Page {number}");
        let notes = text_origins(&pdf, 2, &note);
        assert_eq!(
            notes.iter().map(|o| o.0).collect::<Vec<_>>(),
            [page],
            "{note}"
        );
    }
    let drafts = text_origins(&pdf, 2, "Draft {{");
    assert_eq!(drafts.iter().map(|o| o.0).collect::<Vec<_>>(), [0, 1]);
    // Content that reads a merge text's label gets it numbered too, only
    // where a whole symbol is.
    let paper = om_layout::pagination::PageSize::for_layout(&layout).unwrap();
    let labels = crate::report::render_pdf(&layout, 2, paper, &[], |o, _| {
        Ok(o.text.clone().unwrap_or_default())
    })
    .unwrap();
    let labels = String::from_utf8_lossy(&labels.bytes).into_owned();
    for (page, number) in [(0, "1"), (1, "2")] {
        for label in [
            format!("Note {{{{ <<Name>> / Page {number}"),
            format!("<<Name {{{{PageNumber}}}}>> / Page {number}"),
            format!("<<Page {number}>> / <<Name>>"),
            format!("Page {number} of <<Name>> (draft)"),
        ] {
            let found = text_origins(&labels, 2, &label);
            assert_eq!(
                found.iter().map(|o| o.0).collect::<Vec<_>>(),
                [page],
                "{label}"
            );
        }
    }
    for symbol in ["{{PageCount}}", "{{1125}}", "{{PrivilegeSetName}}"] {
        let mut counted = layout.clone();
        counted.objects.objects[1].text = Some(format!("Page {{{{PageNumber}}}} of {symbol}"));
        assert_eq!(
            render(&counted).unwrap_err(),
            "Layout merge symbols other than {{PageNumber}}, {{RecordNumber}}, \
             {{CurrentDate}}, {{CurrentTime}}, {{UserName}} and {{AccountName}} are unsupported",
            "{symbol}"
        );
    }
    // A variable name with a space, which Set Variable accepts and Browse
    // shows as written.
    let mut spaced = layout.clone();
    spaced.objects.objects[1].text = Some("Printed by <<$$printed by>>".into());
    assert_eq!(
        render(&spaced).unwrap_err(),
        "Report object 2 holds a <<$...>> OpenMaker does not read as a merge variable; \
         how FileMaker reads it is unmeasured"
    );
    // A data format that presents dates (format 7, numeric with the full
    // year): FileMaker's for a variable or symbol is unmeasured.
    let mut formatted = layout.clone();
    formatted.objects.objects[1].data_format = Some(DataFormat {
        date: om_layout::DateFormat {
            flags: 7 << 24,
            ..Default::default()
        },
        ..DataFormat::new_field()
    });
    for (text, refused) in [
        ("Page {{PageNumber}}", false),
        ("Printed {{CurrentDate}}", true),
        ("Total <<$$total>>", true),
        ("Due <<ƒ:Get ( CurrentDate ) + 30>>", true),
    ] {
        formatted.objects.objects[1].text = Some(text.into());
        assert_eq!(
            render(&formatted).err(),
            refused.then(|| {
                "Report object 2 formats numbers, dates or times and holds a merge variable, \
                 layout symbol or layout calculation; whether FileMaker formats them is \
                 unmeasured"
                    .to_owned()
            }),
            "{text}"
        );
    }
}

/// [`document`] with layout symbols and a merge variable: the header shows
/// the user name and the date, each body the record's number by name and
/// by its selector's number (`{{1020}}`), then `$$suffix`'s second
/// repetition.
pub(super) fn symbols_document() -> RenderLayout {
    let mut document = document();
    let objects = &mut document.layout.objects;
    objects.objects[1] = label(
        2,
        "By {{UserName}} on {{CurrentDate}}",
        rect(12.0, 44.0, 500.0, 22.0),
        10.0,
        false,
    );
    objects.objects.push(label(
        11,
        "No. {{RecordNumber}} / {{1020}}<<$$suffix[2]>>",
        rect(360.0, 86.0, 170.0, 24.0),
        11.0,
        false,
    ));
    objects.root.push(11);
    document
}

/// Layout symbols print as Browse shows them
/// (`om_data::host::layout::merge_text`), on each record: the record
/// number its found-set position, the header's user name and date the
/// session's. In a portal row the record number is the row's, as in Browse
/// and Preview. A merge variable refuses (#596): this host does not read
/// the running script's variables.
#[test]
fn layout_symbols_print_as_browse_shows_them() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("symbols.pdf");
    let steps = |path: &std::path::Path| {
        vec![
            var("$$suffix", "\" of 9\""),
            var("$before", "Get ( CurrentDate )"),
            pdf(&crate::scripting::files::file_line(path), false),
            exit("Get ( LastError ) & \"|\" & Get ( UserName ) & \"|\" & $before & \"|\" & Get ( CurrentDate ) & \"|\" & Get ( AccountName )"),
        ]
    };
    let mut c = client(steps(&path));
    let mut document = symbols_document();
    let objects = &mut document.layout.objects.objects;
    objects[1] = label(
        2,
        "By {{UserName}} on {{CurrentDate}} as {{AccountName}} / {{1032}}",
        rect(12.0, 44.0, 500.0, 22.0),
        10.0,
        false,
    );
    let body = objects.iter_mut().find(|o| o.id == 11).unwrap();
    *body = label(
        11,
        "No. {{RecordNumber}} / {{1020}}",
        rect(360.0, 86.0, 170.0, 24.0),
        11.0,
        false,
    );
    c.server.lock().unwrap().refresh_render = Some(document);
    c.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    let result = c.result();
    let [error, user, before, after, account] = result.split('|').collect::<Vec<_>>()[..] else {
        panic!("{result}");
    };
    assert_eq!(error, "0", "{:?}", crate::scripting::host::last_failure());
    let pdf = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    // Each record's once, in found-set order over the three pages.
    let pages: Vec<usize> = (1..=9)
        .map(|n| {
            let numbered = text_origins(&pdf, 3, &format!("No. {n} / {n}"));
            assert_eq!(numbered.len(), 1, "{n}");
            numbered[0].0
        })
        .collect();
    assert!(
        pages.is_sorted() && pages[0] == 0 && pages[8] == 2,
        "{pages:?}"
    );
    // The header on each page; the date is the day the script ran on.
    let mut dates = vec![before];
    if after != before {
        dates.push(after);
    }
    let mut headers: Vec<usize> = (dates.iter())
        .flat_map(|date| {
            text_origins(
                &pdf,
                3,
                &format!("By {user} on {date} as {account} / {account}"),
            )
        })
        .map(|o| o.0)
        .collect();
    headers.sort();
    assert_eq!(headers, [0, 1, 2], "{dates:?}");

    // `$$suffix[2]` would print empty whatever the script set: refused, and
    // nothing is written.
    let refused = temporary.path().join("variables.pdf");
    let mut v = client(steps(&refused));
    v.server.lock().unwrap().refresh_render = Some(symbols_document());
    v.run_in(WindowState {
        layout: Some(1),
        record: Some(9),
        index: 2,
        ..Default::default()
    });
    assert!(v.result().starts_with("3|"), "{}", v.result());
    assert!(!refused.exists());

    // The report host answers a portal row's number there.
    let mut store = Store;
    let mut io = Io {
        provider: &mut c.provider,
        files: &mut c.files,
        store: &mut store,
        jobs: &c.jobs,
        responses: &c.responses,
    };
    let mut host = WorkerHost::new(&mut io, &mut c.session.s);
    host.report_record = Some((9, 2, 0));
    let row = crate::report::PortalRowContext {
        occurrence: 6,
        record: 101,
        number: 2,
    };
    for (row, shown) in [(None, "3"), (Some(row), "2")] {
        let context = crate::report::in_row(om_data::calc::eval::Context::record(5, 9), row);
        assert_eq!(
            om_data::host::layout::merge_text(&mut host, "{{RecordNumber}}", &context),
            shown
        );
    }
}
