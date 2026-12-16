//! File-scoped paper preferences, independent of layout margins and renderer.
use crate::{pagination::PageSize, Layout, Rect};

/// A paper Page Setup names, as FileMaker Pro 26 for macOS stores it with
/// "Format For" Any Printer (file-format.md 3.8): the upright sheet in
/// whole points, and the printer's bottom margin on it. The printer's
/// other margins are [`SIDE_MARGIN`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Paper {
    pub name: &'static str,
    pub width: f64,
    pub height: f64,
    pub bottom_margin: f64,
}

/// The printer's top, left and right margins on every paper, in points
/// (file-format.md 3.8).
const SIDE_MARGIN: f64 = 18.0;

/// Page Setup's papers, in its menu's order. Every size and margin is
/// what Pro stored for it at Page Setup's OK [O,
/// [#960](https://github.com/OpenMaker-Dev/openmaker/issues/960)]: its A4,
/// A3 and A5 are the ISO sizes rounded to whole points.
pub const PAPERS: [Paper; 6] = [
    Paper::new("US Letter", 612.0, 792.0, 40.0),
    Paper::new("US Legal", 612.0, 1008.0, 40.0),
    Paper::new("Tabloid", 792.0, 1224.0, 18.0),
    Paper::new("A4", 595.0, 842.0, 41.0),
    Paper::new("A3", 842.0, 1191.0, 18.0),
    Paper::new("A5", 420.0, 595.0, 18.0),
];

impl Paper {
    const fn new(name: &'static str, width: f64, height: f64, bottom_margin: f64) -> Self {
        Self {
            name,
            width,
            height,
            bottom_margin,
        }
    }

    /// The paper an upright `width` x `height` sheet is: the one it is
    /// within half a point of each way. So the exact ISO sizes OpenMaker
    /// offered before, 595.2756 x 841.8898 for A4, still read as the papers
    /// they round to, as Pro too names them (file-format.md 3.8; Pro then
    /// stores them as custom papers at its next OK). No two papers are
    /// within a point of each other.
    ///
    /// The sheet is measured as a page format stores it, its right and
    /// bottom edges f32s [`SIDE_MARGIN`] inside its width and height
    /// ([`PaperSettings::common_format`]), so a sheet names the paper it
    /// reads back as, and keeps that paper's margins across a save and a
    /// reopen: 595.49999 wide stores the edge 577.5 and reads back 595.5,
    /// so it is no A4 before the save either. The sheet itself is not
    /// rounded.
    pub fn of(width: f64, height: f64) -> Option<&'static Paper> {
        let stored = |side: f64| f64::from((side - SIDE_MARGIN) as f32) + SIDE_MARGIN;
        let (width, height) = (stored(width), stored(height));
        PAPERS
            .iter()
            .find(|p| (width - p.width).abs() < 0.5 && (height - p.height).abs() < 0.5)
    }
}

/// `LayoutDef.flags` bit `0x40`: Layout Setup > Printing's "Use fixed page
/// margins" is checked, and the layout prints within its stored
/// `customMargins` (layout-model.md 4.2, #609).
pub const FIXED_PAGE_MARGINS: u64 = 0x40;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Orientation {
    #[default]
    Portrait,
    Landscape,
}

/// The scales Page Setup accepts, 1.0 = 100%. FileMaker Pro stores 40%,
/// 60% and 100% (script-steps.md 11.6, #817); its limits are unmeasured
/// (#871), and 1% to 1000% is OpenMaker's choice.
pub const SCALES: std::ops::RangeInclusive<f64> = 0.01..=10.0;

/// Whether `scale` is in [`SCALES`], to the precision of the f32 a page
/// format stores it in: 1% stored reads 0.009999999776.
pub fn valid_scale(scale: f64) -> bool {
    let (low, high) = (*SCALES.start() as f32, *SCALES.end() as f32);
    (low..=high).contains(&(scale as f32))
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaperSettings {
    /// Unrotated sheet dimensions, in points (72 points = one inch).
    pub width: f64,
    pub height: f64,
    pub orientation: Orientation,
    /// Page Setup's scale, 1.0 = 100%: the layout prints at this fraction of
    /// its size, so a page holds `1 / scale` as much of it each way.
    pub scale: f64,
}

impl Default for PaperSettings {
    fn default() -> Self {
        Self {
            width: 612.0,
            height: 792.0,
            orientation: Orientation::Portrait,
            scale: 1.0,
        }
    }
}

impl PaperSettings {
    /// Bound custom paper to 1–200 inches on each axis, and the scale to
    /// [`SCALES`].
    pub fn validate(&self) -> Result<(), String> {
        if [self.width, self.height]
            .iter()
            .any(|v| !v.is_finite() || !(72.0..=14400.0).contains(v))
        {
            return Err(
                "Paper dimensions must be between 72 and 14400 points (1–200 inches).".into(),
            );
        }
        if !valid_scale(self.scale) {
            return Err("Scale must be between 1% and 1000%.".into());
        }
        Ok(())
    }

    /// The paper Page Setup names this sheet, if any ([`Paper::of`]).
    pub fn paper(&self) -> Option<&'static Paper> {
        Paper::of(self.width, self.height)
    }

    /// The printable margins a layout prints within on this sheet when
    /// Layout Setup's "Use fixed page margins" is off: the printer's, in
    /// sheet points. FileMaker Pro 26 for macOS with Any Printer stores
    /// them in the page setup, prints the starter layouts, which have the
    /// box off, within them on US Letter, and shows them in Layout Setup
    /// (layout-model.md 4.1, 4.2): 18 points, with the bottom one the
    /// paper's ([`PAPERS`]), and 18 for a custom paper (file-format.md
    /// 3.8). They are the same in either orientation, which Pro's are not
    /// ([#2226](https://github.com/OpenMaker-Dev/openmaker/issues/2226)).
    pub fn printer_margins(&self) -> Rect {
        Rect {
            top: SIDE_MARGIN,
            left: SIDE_MARGIN,
            bottom: self
                .paper()
                .map_or(SIDE_MARGIN, |paper| paper.bottom_margin),
            right: SIDE_MARGIN,
            ..Rect::default()
        }
    }

    /// This setup as the `Comm` chunk of a page format (script-steps.md
    /// 11.6, file-format.md 3.8): the tag, its u32 length 29, the
    /// orientation (0 portrait, 2 landscape), then big-endian f32s: the
    /// scale, the sheet upright around the printable origin (left, top,
    /// right, bottom), and the printable size in the page's orientation,
    /// divided by the scale. The printable area is inside the
    /// [`Self::printer_margins`], so each of [`PAPERS`] gives the bytes
    /// FileMaker Pro for macOS stores for it with Any Printer, and another
    /// sheet the ones Pro stores for a custom paper of its size at Page
    /// Setup's OK. Pro reads any of them whole.
    pub fn common_format(&self) -> [u8; 37] {
        let m = self.printer_margins();
        let (across, down) = (
            self.width - m.left - m.right,
            self.height - m.top - m.bottom,
        );
        let (printable_w, printable_h, orientation) = match self.orientation {
            Orientation::Portrait => (across, down, 0),
            Orientation::Landscape => (down, across, 2),
        };
        let mut out = [0u8; 37];
        out[..4].copy_from_slice(b"Comm");
        out[4..8].copy_from_slice(&29u32.to_be_bytes());
        out[8] = orientation;
        let values = [
            self.scale,
            -m.left,
            -m.top,
            self.width - m.left,
            self.height - m.top,
            printable_w / self.scale,
            printable_h / self.scale,
        ];
        for (i, value) in values.into_iter().enumerate() {
            let at = 9 + 4 * i;
            out[at..at + 4].copy_from_slice(&(value as f32).to_be_bytes());
        }
        out
    }

    /// Before a file has explicit settings, seed its dialog from the existing
    /// layout orientation. Once accepted, one preference applies to all layouts.
    pub fn initial(layout: &Layout) -> Result<Self, String> {
        let def = layout.def.as_ref().ok_or("The layout has no definition")?;
        // 1 and 2 are portrait and landscape as macOS (`kPMPortrait`,
        // `kPMLandscape`) and Windows (`DMORIENT_*`) number them; every
        // starter solution layout stores 1. 0 is read as portrait too.
        let orientation = match def.orientation {
            0 | 1 => Orientation::Portrait,
            2 => Orientation::Landscape,
            _ => return Err("Unsupported layout page orientation".into()),
        };
        Ok(Self {
            orientation,
            ..Self::default()
        })
    }

    /// The page as the layout sees it, in layout points: the sheet divided
    /// by the scale, as FileMaker stores the printable size (script-steps.md
    /// 11.6). The whole page is scaled, the printer's margins too, so they
    /// stay the same on paper. That a layout's fixed page margins are in
    /// layout points too, and so print scaled, is inferred: unmeasured.
    pub fn for_layout(&self, layout: &Layout) -> Result<PageSize, String> {
        self.validate()?;
        let def = layout.def.as_ref().ok_or("The layout has no definition")?;
        let (width, height) = match self.orientation {
            Orientation::Portrait => (self.width, self.height),
            Orientation::Landscape => (self.height, self.width),
        };
        let (width, height) = (width / self.scale, height / self.scale);
        // The stored `customMargins` apply only with "Use fixed page
        // margins" on. FileMaker Pro stores them with it off too (every
        // starter layout keeps 36 points) and then prints within the
        // printer's margins (#609). With the box checked and no rectangle
        // stored, the printer's margins are OpenMaker's choice.
        let fixed = def
            .custom_margins
            .as_ref()
            .filter(|_| def.flags & FIXED_PAGE_MARGINS != 0);
        let margins = match fixed {
            Some(m) => {
                let sides = [m.top, m.left, m.bottom, m.right];
                if sides.iter().any(|v| !v.is_finite() || *v < 0.0)
                    || m.left + m.right >= width
                    || m.top + m.bottom >= height
                {
                    return Err("The layout's fixed page margins leave no printable area".into());
                }
                Rect {
                    top: m.top,
                    left: m.left,
                    bottom: m.bottom,
                    right: m.right,
                    ..Rect::default()
                }
            }
            None => {
                let m = self.printer_margins();
                Rect {
                    top: m.top / self.scale,
                    left: m.left / self.scale,
                    bottom: m.bottom / self.scale,
                    right: m.right / self.scale,
                    ..Rect::default()
                }
            }
        };
        Ok(PageSize {
            width,
            height,
            margins,
            scale: self.scale,
        })
    }
}
