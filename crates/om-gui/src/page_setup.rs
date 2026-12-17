//! Portable Page Setup; native records are preserved as provenance, never
//! dispatched to a printer or interpreted as layout margin preferences.
use om_layout::paper::{Orientation, PaperSettings};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    pub paper: PaperSettings,
    /// Original key 87 bytes, including opaque platform chunks. UI changes do
    /// not rewrite this source record; only `paper` controls portable reports.
    pub native_page_format: Option<Vec<u8>>,
}

impl Settings {
    pub fn new(paper: PaperSettings) -> Self {
        Self {
            paper,
            native_page_format: None,
        }
    }

    /// The paper a file's stored page setup gives (`[2, 87]`,
    /// `CalcSchema::page_format`), when its common format reads: the file
    /// session's paper until a Page Setup is accepted in it.
    pub fn stored_paper(
        schema: Option<&om_data::host::CalcSchema>,
    ) -> Option<om_layout::paper::PaperSettings> {
        let bytes = schema?.page_format.as_deref()?;
        Self::restored(bytes).ok().map(|settings| settings.paper)
    }

    pub fn restored(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > 1024 * 1024 {
            return Err("Page format exceeds 1 MiB".into());
        }
        let mut rest = bytes;
        let mut paper = None;
        while !rest.is_empty() {
            let header = rest.get(..8).ok_or("Truncated page format chunk header")?;
            // stored_specs.rs::print_record and its re-encoder use BE lengths.
            let len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
            let payload = rest
                .get(8..)
                .and_then(|r| r.get(..len))
                .ok_or("Truncated page format chunk")?;
            rest = &rest[8 + len..];
            if &header[..4] != b"Comm" {
                continue;
            }
            if paper.is_some() || payload.len() != 29 {
                return Err("Invalid or duplicate common page format".into());
            }
            // Swap stream scalar order, inferred for f32 from the BE stream
            // convention (script-steps.md 11.0) and rich_text.rs paragraph f32s.
            // Native common-format acceptance remains unmeasured.
            let values: Vec<f64> = payload[1..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|n| f64::from(f32::from_be_bytes(*n)))
                .collect();
            if values.iter().any(|v| !v.is_finite()) {
                return Err("Non-finite page format number".into());
            }
            let scale = values[0];
            if !om_layout::paper::valid_scale(scale) {
                return Err("Page Setup scale must be between 1% and 1000%".into());
            }
            let orientation = match payload[0] {
                0 => Orientation::Portrait,
                2 => Orientation::Landscape,
                _ => return Err("Unsupported page orientation".into()),
            };
            let (left, top, right, bottom) = (values[1], values[2], values[3], values[4]);
            // The rectangle is the upright sheet in either orientation and at
            // any scale, while the printable size is the page's own, in
            // layout points: a landscape US Letter stores 734 x 576 on the
            // sheet -18, -18 to 594, 774, and 1223.33 x 960 at 60% [O: Comm
            // chunks FileMaker Pro 26 for macOS saved, #817]. Turned upright
            // and multiplied back by the scale, it is checked against the
            // sheet like a portrait one at 100%.
            let (printable_w, printable_h) = match orientation {
                Orientation::Portrait => (values[5] * scale, values[6] * scale),
                Orientation::Landscape => (values[6] * scale, values[5] * scale),
            };
            let (width, height) = (right - left, bottom - top);
            // The printable origin must lie inside the sheet. Printer insets
            // are validated but not substituted for fixed layout margins.
            if left > 0.0
                || top > 0.0
                || printable_w <= 0.0
                || printable_h <= 0.0
                || printable_w > right + 0.1
                || printable_h > bottom + 0.1
            {
                return Err("Invalid paper rectangle or printable dimensions".into());
            }
            let candidate = PaperSettings {
                width,
                height,
                orientation,
                scale,
            };
            candidate.validate()?;
            paper = Some(candidate);
        }
        Ok(Self {
            paper: paper.ok_or("Page format has no supported Comm chunk")?,
            native_page_format: Some(bytes.to_vec()),
        })
    }
}

/// The same unrotated sheet, orientation and scale editor works on a
/// file preference in Page Setup and on a private copy in Print.
pub(crate) fn paper_controls(ui: &mut egui::Ui, paper: &mut PaperSettings) {
    // A stored sheet within half a point of a paper shows as it, so a
    // file holding the exact ISO A4 an earlier OpenMaker stored still
    // shows A4; the sheet changes only when a paper is chosen.
    let selected = paper.paper().map_or("Custom", |p| p.name);
    egui::ComboBox::from_label("Paper size")
        .selected_text(selected)
        .show_ui(ui, |ui| {
            for choice in &om_layout::paper::PAPERS {
                if ui
                    .selectable_label(selected == choice.name, choice.name)
                    .clicked()
                {
                    paper.width = choice.width;
                    paper.height = choice.height;
                }
            }
        });
    ui.horizontal(|ui| {
        fn sheet(side: &mut f64) -> egui::DragValue<'_> {
            egui::DragValue::new(side).speed(1.0).range(72.0..=14400.0)
        }
        let width_label = ui.label("Width (pt)");
        if let Some(width) = edited(ui, width_label.id, paper.width, sheet) {
            paper.width = width;
        }
        let height_label = ui.label("Height (pt)");
        if let Some(height) = edited(ui, height_label.id, paper.height, sheet) {
            paper.height = height;
        }
    });
    ui.label("Custom dimensions: 72 points = 1 inch; enter unrotated sheet dimensions.");
    ui.horizontal(|ui| {
        ui.label("Orientation");
        ui.selectable_value(&mut paper.orientation, Orientation::Portrait, "Portrait");
        ui.selectable_value(&mut paper.orientation, Orientation::Landscape, "Landscape");
    });
    ui.horizontal(|ui| {
        // Edited as a percentage.
        let label = ui.label("Scale");
        let percent = edited(ui, label.id, paper.scale * 100.0, |percent| {
            egui::DragValue::new(percent)
                .speed(1.0)
                .range(
                    *om_layout::paper::SCALES.start() * 100.0
                        ..=*om_layout::paper::SCALES.end() * 100.0,
                )
                .suffix(" %")
        });
        if let Some(percent) = percent {
            paper.scale = percent / 100.0;
        }
    });
}

/// `drag` on a copy of `stored`, labelled by `label`: the value an edit
/// gives, if any. Only an edit writes a value back, so a stored one is kept
/// as it is: an ISO A4 an earlier OpenMaker saved (595.2756 x 841.8898),
/// or an f32 scale (0.6 reads 0.6000000238). The field shows at most two
/// decimals ("595.28", "60"), and leaving it reparses what it shows, which
/// is no edit.
fn edited(
    ui: &mut egui::Ui,
    label: egui::Id,
    stored: f64,
    drag: impl FnOnce(&mut f64) -> egui::DragValue<'_>,
) -> Option<f64> {
    let text = |value: f64| egui::emath::format_with_decimals_in_range(value, 0..=2);
    let shown = text(stored).parse().unwrap_or(stored);
    let mut value = stored;
    let edit = ui
        .add(drag(&mut value).custom_formatter(move |value, _| text(value)))
        .labelled_by(label);
    (edit.changed() && value != shown && value != stored).then_some(value)
}

pub(crate) fn dialog(
    ui: &mut egui::Ui,
    settings: &mut Settings,
) -> Option<crate::scripting::Answer> {
    use crate::{scripting::Answer, widgets};
    let paper = &mut settings.paper;
    ui.heading("Page Setup");
    ui.label("Paper settings apply to every layout in this file for this open session.");
    ui.add_space(8.0);
    paper_controls(ui, paper);
    ui.label("Layout margins are preserved.");
    let valid = paper.validate();
    if let Err(message) = &valid {
        ui.colored_label(crate::theme::RED_INK, message);
    }
    ui.add_space(12.0);
    let mut answer = None;
    ui.horizontal(|ui| {
        if widgets::dialog_button(ui, "Cancel", false, true).clicked()
            || ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            answer = Some(Answer::PageSetup(None));
        }
        if (widgets::dialog_button(ui, "OK", true, valid.is_ok()).clicked()
            || ui.input(|i| i.key_pressed(egui::Key::Enter)))
            && valid.is_ok()
            && answer.is_none()
        {
            answer = Some(Answer::PageSetup(Some(settings.clone())));
        }
    });
    answer
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    // Literal synthetic Swap-stream fixture: A4 portrait, 100%, 8.5pt insets,
    // plus an opaque platform record. No catalog/customer bytes are used.
    pub(crate) const A4: &[u8] = b"Comm\x00\x00\x00\x1d\x00\x3f\x80\x00\x00\xc1\x08\x00\x00\xc1\x08\x00\x00\x44\x12\xb1\x48\x44\x50\x57\x0a\x44\x10\x91\x48\x44\x4e\x37\x0aM_PM\x00\x00\x00\x03raw";

    /// The `Comm` chunk FileMaker Pro 26 for macOS stored in a file's page
    /// setup `[2, 87]` (before its `M_PM` print record, left out here): US
    /// Letter portrait at 100%, the sheet -18, -18 to 594, 774 around a
    /// 576 x 734 printable area, the printer's 18 / 40 / 18 / 18 margins.
    pub(crate) const STORED_LETTER: &[u8] = b"Comm\x00\x00\x00\x1d\x00\x3f\x80\x00\x00\xc1\x90\x00\x00\xc1\x90\x00\x00\x44\x14\x80\x00\x44\x41\x80\x00\x44\x10\x00\x00\x44\x37\x80\x00";

    /// The same, landscape, from a Print Setup step FileMaker Pro 26 for
    /// macOS saved: the sheet is still upright, and the printable size is
    /// the page's own, 734 x 576 (#817).
    const STORED_LETTER_LANDSCAPE: &[u8] = b"Comm\x00\x00\x00\x1d\x02\x3f\x80\x00\x00\xc1\x90\x00\x00\xc1\x90\x00\x00\x44\x14\x80\x00\x44\x41\x80\x00\x44\x37\x80\x00\x44\x10\x00\x00";

    /// The `Comm` chunk FileMaker Pro 26 for macOS stored for A4 portrait
    /// at 100% with Any Printer (#876's run L): the sheet -18, -18 to 577,
    /// 824, so 595 x 842, around a 559 x 783 printable area, the bottom
    /// margin 41 points.
    const STORED_A4: &[u8] = b"Comm\x00\x00\x00\x1d\x00\x3f\x80\x00\x00\xc1\x90\x00\x00\xc1\x90\x00\x00\x44\x10\x40\x00\x44\x4e\x00\x00\x44\x0b\xc0\x00\x44\x43\xc0\x00";

    /// `format` (one `Comm` chunk first) turned landscape the way FileMaker
    /// stores it: the orientation byte, and the printable size swapped.
    pub(crate) fn landscape(format: &[u8]) -> Vec<u8> {
        let mut bytes = format.to_vec();
        bytes[8] = 2;
        let (width, height) = (bytes[29..33].to_vec(), bytes[33..37].to_vec());
        bytes[29..33].copy_from_slice(&height);
        bytes[33..37].copy_from_slice(&width);
        bytes
    }

    /// `format` (one `Comm` chunk first) at `scale`, the way FileMaker
    /// stores it: the scale, and the printable size divided by it (here in
    /// double precision; #817 gives the stored sizes to two decimals).
    pub(crate) fn scaled(format: &[u8], scale: f32) -> Vec<u8> {
        let mut bytes = format.to_vec();
        bytes[9..13].copy_from_slice(&scale.to_be_bytes());
        for at in [29, 33] {
            let size = f32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
            let size = (f64::from(size) / f64::from(scale)) as f32;
            bytes[at..at + 4].copy_from_slice(&size.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn page_setup_common_format_is_bounded_and_preserves_native_records() {
        let settings = Settings::restored(A4).unwrap();
        assert!((settings.paper.width - 595.27).abs() < 0.01);
        assert!((settings.paper.height - 841.86).abs() < 0.01);
        assert_eq!(settings.native_page_format.as_deref(), Some(A4));
        // Native bytes read as the sheet they describe: the big-endian f32
        // reading holds for what FileMaker Pro writes.
        let stored = Settings::restored(STORED_LETTER).unwrap();
        assert_eq!(
            (
                stored.paper.width,
                stored.paper.height,
                stored.paper.orientation
            ),
            (612.0, 792.0, Orientation::Portrait)
        );
        let stored = Settings::restored(STORED_LETTER_LANDSCAPE).unwrap();
        assert_eq!(
            (
                stored.paper.width,
                stored.paper.height,
                stored.paper.orientation
            ),
            (612.0, 792.0, Orientation::Landscape)
        );
        assert_eq!(landscape(STORED_LETTER), STORED_LETTER_LANDSCAPE);
        // What OpenMaker saves in a file (#112) is FileMaker Pro's own
        // `Comm` for US Letter in either orientation, and any setup it
        // saves reads back as itself.
        let letter = PaperSettings::default();
        assert_eq!(letter.common_format(), STORED_LETTER);
        let turned = PaperSettings {
            orientation: Orientation::Landscape,
            ..letter
        };
        assert_eq!(turned.common_format(), STORED_LETTER_LANDSCAPE);
        // At 50%, the `Comm` FileMaker Pro read whole in #876's run W2:
        // the sheet as stored, the printable size 1468 x 1152.
        let half = PaperSettings {
            scale: 0.5,
            ..turned
        };
        assert_eq!(
            half.common_format(),
            *b"Comm\x00\x00\x00\x1d\x02\x3f\x00\x00\x00\xc1\x90\x00\x00\xc1\x90\x00\x00\x44\x14\x80\x00\x44\x41\x80\x00\x44\xb7\x80\x00\x44\x90\x00\x00"
        );
        let a4 = PaperSettings {
            width: 595.2756,
            height: 841.8898,
            orientation: Orientation::Landscape,
            scale: 0.5,
        };
        let back = Settings::restored(&a4.common_format()).unwrap().paper;
        assert_eq!((back.orientation, back.scale), (a4.orientation, a4.scale));
        assert!((back.width - a4.width).abs() < 0.001 && (back.height - a4.height).abs() < 0.001);
        // FileMaker Pro's A4 is Page Setup's A4, and OpenMaker saves it as
        // Pro does. The exact ISO A4 an earlier OpenMaker saved still
        // shows as A4.
        let pro_a4 = Settings::restored(STORED_A4).unwrap().paper;
        assert_eq!(pro_a4.paper().map(|p| p.name), Some("A4"));
        assert_eq!(pro_a4.common_format(), STORED_A4);
        assert_eq!(a4.paper().map(|p| p.name), Some("A4"));
        // Each other paper's `Comm` is the one Pro stores for it, a custom
        // paper's too: the sheet within the paper's printer margins
        // (file-format.md 3.8, runs A and P).
        for (name, (width, height), printable) in [
            ("US Legal", (612.0, 1008.0), [576.0, 950.0]),
            ("Tabloid", (792.0, 1224.0), [756.0, 1188.0]),
            ("A3", (842.0, 1191.0), [806.0, 1155.0]),
            ("A5", (420.0, 595.0), [384.0, 559.0]),
            ("Custom", (500.0, 700.0), [464.0, 664.0]),
        ] {
            let paper = PaperSettings {
                width,
                height,
                ..PaperSettings::default()
            };
            let mut pro = STORED_LETTER.to_vec();
            for (at, value) in [21, 25, 29, 33].into_iter().zip(
                [width as f32 - 18.0, height as f32 - 18.0]
                    .into_iter()
                    .chain(printable),
            ) {
                pro[at..at + 4].copy_from_slice(&value.to_be_bytes());
            }
            assert_eq!(paper.paper().map_or("Custom", |p| p.name), name);
            assert_eq!(paper.common_format()[..], pro[..], "{name}");
        }
        // A sheet is the paper it reads back as: 595.49999 wide stores the
        // right edge 577.5 and reads back 595.5, no A4 either way.
        let edge = PaperSettings {
            width: 595.49999,
            height: 842.0,
            ..PaperSettings::default()
        };
        let back = Settings::restored(&edge.common_format()).unwrap().paper;
        assert_eq!((edge.paper(), back.paper()), (None, None));
        // The same at 60% and 40%: FileMaker Pro stores the printable size
        // divided by the scale, 1223.33 x 960 and 1835 x 1440 (#817).
        for (scale, printable) in [(0.6, (1223.33, 960.0)), (0.4, (1835.0, 1440.0))] {
            let bytes = scaled(STORED_LETTER_LANDSCAPE, scale);
            let size = |at: usize| f32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
            assert!((size(29) - printable.0).abs() < 0.01);
            assert!((size(33) - printable.1).abs() < 0.01);
            let stored = Settings::restored(&bytes).unwrap();
            assert_eq!(
                stored.paper,
                PaperSettings {
                    width: 612.0,
                    height: 792.0,
                    orientation: Orientation::Landscape,
                    scale: f64::from(scale),
                }
            );
        }
        // The range's ends, as the f32 a page format holds them.
        for scale in [0.01, 10.0] {
            assert!(Settings::restored(&scaled(A4, scale)).is_ok(), "{scale}");
        }
        for bad in [
            A4[..A4.len() - 1].to_vec(),
            // Scales out of range, and a printable size that is not divided
            // by the scale, so is larger than the sheet multiplied back.
            scaled(A4, 0.0),
            scaled(A4, 20.0),
            {
                let mut b = A4.to_vec();
                b[9..13].copy_from_slice(&2.0f32.to_be_bytes());
                b
            },
            {
                let mut b = A4.to_vec();
                b[13..17].copy_from_slice(&f32::NAN.to_be_bytes());
                b
            },
            {
                let mut b = A4.to_vec();
                b.extend_from_slice(A4);
                b
            },
        ] {
            assert!(Settings::restored(&bad).is_err());
        }
        let mut layout = om_layout::Layout {
            def: Some(om_layout::LayoutDef {
                custom_margins: Some(om_layout::Rect {
                    left: 20.0,
                    top: 30.0,
                    right: 40.0,
                    bottom: 50.0,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut landscape = settings.paper.clone();
        landscape.orientation = Orientation::Landscape;
        // Stored margins apply only with "Use fixed page margins" on, flag
        // 0x40 (#609): off, the page uses the printer's, A4's for this
        // sheet within half a point of it.
        let page = landscape.for_layout(&layout).unwrap();
        let m = page.margins;
        assert_eq!((m.top, m.left, m.bottom, m.right), (18.0, 18.0, 41.0, 18.0));
        layout.def.as_mut().unwrap().flags |= om_layout::paper::FIXED_PAGE_MARGINS;
        let page = landscape.for_layout(&layout).unwrap();
        let m = page.margins;
        assert_eq!((m.top, m.left, m.bottom, m.right), (30.0, 20.0, 50.0, 40.0));
        layout.def.as_mut().unwrap().flags &= !om_layout::paper::FIXED_PAGE_MARGINS;
        assert_eq!(
            (page.width, page.height),
            (landscape.height, landscape.width)
        );
        layout.def.as_mut().unwrap().orientation = 99;
        assert!(
            landscape.for_layout(&layout).is_ok(),
            "explicit file preference overrides layout orientation"
        );
    }
}
