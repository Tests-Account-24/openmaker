//! The character formatting of the text a write's calculations replace
//! (#1429; auto-entry.md, A styled previous value; calc-values.md 5).
//!
//! The host names the style of each stored run, one id for equal styles.
//! Each stored style reaches the evaluator as an opaque style
//! ([`CharStyle::opaque`]) of its own, so the runs of a result say which
//! stored style each character came from. The evaluator moves styles the
//! way FileMaker does (`&` and `Substitute` keep them, equal neighbours
//! merge). It does not know an opaque style's attributes: a function that
//! changes them, or a style laid over another one, gives an unknown style,
//! and `GetAsCSS` stops the evaluation. Text a formula adds unstyled is
//! written unformatted. A host can also write a new color or point size on Text.
//! Other new styles, unknown ones and text from formatting the host
//! could not read still refuse the write.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use om_calc::{CharStyle, Text, Value};

/// A stored cell's formatted runs, in order: UTF-8 byte ranges of its
/// text, each with the id of a style that only the host interprets. The
/// text between them is unformatted.
pub type StoredRuns = Vec<(Range<usize>, u32)>;

/// A style to copy exactly or a style a formula gives new text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrittenStyle {
    Stored(u32),
    /// 0xRRGGBB, including explicit black.
    Color(u32),
    /// Explicit size with inherited faces or a reset to Plain.
    Size {
        points: u16,
        plain: bool,
    },
}

/// The runs a write gives a cell: UTF-8 byte ranges of its new text, each
/// with a style, or `None` for text written unformatted.
pub type WrittenRuns = Vec<(Range<usize>, Option<WrittenStyle>)>;

/// The style of new text a host can write on a Text field: a color
/// alone, or a point size alone that inherits the faces or resets them to
/// Plain. `None` for any other style: a font, a face, a color and a size
/// together, or an opaque stored style.
pub fn new_style(style: &CharStyle) -> Option<WrittenStyle> {
    if style.font.is_some() || style.opaque.is_some() {
        return None;
    }
    match (style.color, style.size, style.flags) {
        (Some(rgb @ 0..=0xff_ffff), None, 0) => Some(WrittenStyle::Color(rgb)),
        (None, Some(points @ 1..), 0 | 0xffff_0000) => Some(WrittenStyle::Size {
            points,
            plain: style.flags != 0,
        }),
        _ => None,
    }
}

/// What the host read of a formatted text cell, or of a cell whose text
/// it could not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredCell {
    /// Its runs over the text the host supplied for it.
    Runs(StoredRuns),
    /// Its text, read exactly, beside formatting the host cannot read
    /// (paragraph styles, an unknown stream).
    Unreadable,
    /// Text the host could not read exactly, with or without formatting
    /// (bytes that are not masked SCSU, a header that does not match its
    /// chunks): the host supplied no text for it. A calculation that reads
    /// or replaces it is refused, since it would read it as empty (#2012),
    /// unless the user typed a value over it
    /// (<https://github.com/OpenMaker-Dev/openmaker/issues/2042>).
    Unknown,
    /// Text the host could not read, as [`Self::Unknown`], under a key a
    /// write of the cell would not replace: not the cell id's own form, or
    /// one of several keys for it. A write that gives the cell a value is
    /// refused too, since the stored text would stay beside the new one.
    Misplaced,
}

/// The formatted text cells of the record a write changes, and the cells
/// whose text the host could not read, by cell. The host supplies it in
/// [`super::WriteContext::stored_formatting`]. Without it, a calculated
/// value with formatting refuses the write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredFormatting {
    cells: Arc<BTreeMap<u64, StoredCell>>,
    calculated_styles: Option<Arc<BTreeMap<u32, WrittenStyle>>>,
    /// The most runs, unformatted ones included, the host can write into
    /// one cell.
    run_limit: usize,
}

impl StoredFormatting {
    pub fn new(cells: BTreeMap<u64, StoredCell>, run_limit: usize) -> Self {
        Self {
            cells: Arc::new(cells),
            calculated_styles: None,
            run_limit,
        }
    }

    /// Accept new styles from calculations. For unchanged text, compare
    /// them with equivalent stored styles by id, ignoring unmasked slots.
    pub fn with_calculated_styles(
        mut self,
        calculated_styles: BTreeMap<u32, WrittenStyle>,
    ) -> Self {
        self.calculated_styles = Some(Arc::new(calculated_styles));
        self
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub(super) fn has(&self, cell: u64) -> bool {
        self.cells.contains_key(&cell)
    }

    /// Whether the host could not read `cell`'s text.
    pub(super) fn unknown(&self, cell: u64) -> bool {
        matches!(
            self.cells.get(&cell),
            Some(StoredCell::Unknown | StoredCell::Misplaced)
        )
    }
}

/// Why a calculated value cannot be written with its formatting.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unwritable {
    /// A style the formula set, or one the host did not supply.
    Formatted,
    /// Text that came from formatting the host could not read.
    Unreadable,
    /// It reads or replaces a stored cell whose text the host could not
    /// read ([`StoredCell::Unknown`]).
    Unknown,
    /// The write gives a value to a stored cell whose text the host could
    /// not read under a key it would not replace ([`StoredCell::Misplaced`]).
    Misplaced,
    /// The same text in different formatting: unmeasured in FileMaker.
    Restyled,
    /// More runs than the host can write into one cell.
    TooManyRuns,
    /// It reads the attributes of stored formatting (`GetAsCSS`).
    ReadsStyles,
    /// A looked-up value over formatted text: the copied value's own
    /// formatting is not read.
    Copied,
    /// A looked-up value over stored text the host could not read
    /// ([`StoredCell::Unknown`]).
    CopiedOverUnknown,
}

impl Unwritable {
    pub(super) fn message(&self, field: &str) -> String {
        let reason = match self {
            Self::Formatted => "its calculated value has character formatting OpenMaker cannot write yet",
            Self::Unreadable => "its calculation keeps text whose formatting OpenMaker cannot read",
            Self::Unknown => "its calculation reads or replaces stored text that OpenMaker cannot read exactly",
            Self::Misplaced => "its stored text, which OpenMaker cannot read exactly, is under an irregular key that OpenMaker cannot replace",
            Self::Restyled => "its calculation changes only the formatting of its text, which OpenMaker cannot write yet",
            Self::TooManyRuns => "its calculated value has more character formatting runs than OpenMaker can store",
            Self::ReadsStyles => "its calculation reads the character formatting of its inputs, which OpenMaker cannot evaluate yet",
            Self::Copied => "its lookup would replace formatted text, and OpenMaker does not read the formatting of the copied value",
            Self::CopiedOverUnknown => "its lookup would replace stored text that OpenMaker cannot read exactly",
        };
        format!("Field {field}: {reason}. No values were changed.")
    }
}

/// Where a run of a calculated text came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Style(WrittenStyle),
    /// The formatting of a cell the host could not read.
    Unreadable,
}

/// Runs over a text by origin, covering it: `None` for unformatted text.
/// Empty when no run is formatted.
type Runs = Vec<(Range<usize>, Option<Origin>)>;

/// `runs`, in order and apart, over `text`, the text between them
/// unformatted. `None` when they do not fit `text`.
fn tiled(runs: impl IntoIterator<Item = (Range<usize>, Origin)>, text: &str) -> Option<Runs> {
    fn plain(out: &mut Runs, range: Range<usize>) {
        match out.last_mut() {
            _ if range.is_empty() => {}
            Some((last, None)) => last.end = range.end,
            _ => out.push((range, None)),
        }
    }
    let mut out = Vec::new();
    let mut end = 0;
    for (range, origin) in runs {
        if range.start < end || range.is_empty() || text.get(range.clone()).is_none() {
            return None;
        }
        plain(&mut out, end..range.start);
        end = range.end;
        out.push((range, Some(origin)));
    }
    plain(&mut out, end..text.len());
    if out.iter().all(|(_, origin)| origin.is_none()) {
        out.clear();
    }
    Some(out)
}

/// `runs` with equal neighbours joined: what a reader sees of them.
fn merged(runs: &Runs, calculated_styles: Option<&BTreeMap<u32, WrittenStyle>>) -> Runs {
    let mut out: Runs = Vec::with_capacity(runs.len());
    for (range, origin) in runs {
        // Only compare attributes here. When copying a stored run the host
        // still needs its exact style, including the masked-out bytes.
        let mut origin = *origin;
        if let Some(Origin::Style(WrittenStyle::Stored(id))) = origin {
            if let Some(&style) = calculated_styles.and_then(|c| c.get(&id)) {
                origin = Some(Origin::Style(style));
            }
        }
        match out.last_mut() {
            Some((last, previous)) if *previous == origin => last.end = range.end,
            _ => out.push((range.clone(), origin)),
        }
    }
    out
}

/// The formatting `stored` gives `cell`, which holds `text`.
fn own(stored: Option<&StoredFormatting>, cell: u64, text: &str) -> Runs {
    let unreadable = || vec![(0..text.len(), Some(Origin::Unreadable))];
    match stored.and_then(|stored| stored.cells.get(&cell)) {
        None | Some(StoredCell::Unknown | StoredCell::Misplaced) => Vec::new(),
        _ if text.is_empty() => Vec::new(),
        Some(StoredCell::Runs(runs)) => {
            let runs = runs
                .iter()
                .map(|(range, style)| (range.clone(), Origin::Style(WrittenStyle::Stored(*style))));
            tiled(runs, text).unwrap_or_else(unreadable)
        }
        Some(StoredCell::Unreadable) => unreadable(),
    }
}

/// Whether `changes` give `cell` a value that is not empty.
fn gives(changes: &BTreeMap<u64, Option<String>>, cell: u64) -> bool {
    changes
        .get(&cell)
        .and_then(Option::as_deref)
        .is_some_and(|value| !value.is_empty())
}

/// The inputs of a write whose text carries opaque styles, by cell, and
/// what each opaque style stands for.
#[derive(Debug, Default)]
pub(super) struct Marks {
    texts: BTreeMap<u64, Text>,
    /// By opaque style id.
    origins: Vec<Origin>,
    /// The cells whose text the host could not read.
    unknown: BTreeSet<u64>,
    /// Those under a key a write would not replace.
    misplaced: BTreeSet<u64>,
    /// Those the user typed a value over ([`Self::type_over`]).
    typed: BTreeSet<u64>,
    run_limit: usize,
}

impl Marks {
    /// The cells of `stored`, each read with its opaque styles while the
    /// row holds its stored text.
    pub(super) fn new(stored: &StoredFormatting, existing: &BTreeMap<u64, String>) -> Self {
        let mut marks = Self {
            run_limit: stored.run_limit,
            ..Self::default()
        };
        for (cell, formatting) in stored.cells.iter() {
            if matches!(formatting, StoredCell::Unknown | StoredCell::Misplaced) {
                marks.unknown.insert(*cell);
                if *formatting == StoredCell::Misplaced {
                    marks.misplaced.insert(*cell);
                }
                continue;
            }
            let text = existing.get(cell).map_or("", String::as_str);
            marks.set(*cell, text, &own(Some(stored), *cell, text));
        }
        marks
    }

    /// The cells whose text the host could not read.
    pub(super) fn unknown(&self) -> &BTreeSet<u64> {
        &self.unknown
    }

    /// A cell whose text the host could not read under a key it would not
    /// replace ([`StoredCell::Misplaced`]) that the write gives a value:
    /// one in `dirty` that `row` holds a value for.
    pub(super) fn misplaced(
        &self,
        row: &BTreeMap<u64, String>,
        dirty: &BTreeSet<u64>,
    ) -> Option<u64> {
        self.misplaced
            .iter()
            .copied()
            .find(|cell| dirty.contains(cell) && row.get(cell).is_some_and(|v| !v.is_empty()))
    }

    /// The cells whose text the host could not read that the user typed a
    /// value over in `changes`, those `typed` says hold the user's own
    /// entry, which [`Self::unread`] then reads as the write's row holds
    /// them: the value replaces the stored text
    /// (<https://github.com/OpenMaker-Dev/openmaker/issues/2042>). Only a
    /// user's own entry: a script step's value may have been computed from
    /// the cell read as empty
    /// (<https://github.com/OpenMaker-Dev/openmaker/issues/2235>). An empty
    /// value does not count: the host has no stored text to compare it
    /// with, so it writes no change, and the cell keeps its stored text.
    pub(super) fn type_over(
        &mut self,
        changes: &BTreeMap<u64, Option<String>>,
        typed: impl Fn(u64) -> bool,
    ) -> BTreeSet<u64> {
        let replaceable = self.unknown.difference(&self.misplaced);
        self.typed = replaceable
            .copied()
            .filter(|cell| typed(*cell) && gives(changes, *cell))
            .collect();
        self.typed.clone()
    }

    /// Whether `cell` holds stored text the host could not read while the
    /// write's row holds `row`: it does unless the user typed a value over
    /// it ([`Self::type_over`]) and the row still holds a value for it.
    pub(super) fn unread(&self, cell: u64, row: &BTreeMap<u64, String>) -> bool {
        self.unknown.contains(&cell)
            && !(self.typed.contains(&cell) && row.get(&cell).is_some_and(|v| !v.is_empty()))
    }

    /// These marks without their styles: every text reads plain, and the
    /// cells whose text the host could not read stay unread.
    pub(super) fn plain(&self) -> Self {
        Self {
            unknown: self.unknown.clone(),
            misplaced: self.misplaced.clone(),
            typed: self.typed.clone(),
            run_limit: self.run_limit,
            ..Self::default()
        }
    }

    /// The opaque style id of `origin`.
    fn id(&mut self, origin: Origin) -> u32 {
        let index = match self.origins.iter().position(|o| *o == origin) {
            Some(index) => index,
            None => {
                self.origins.push(origin);
                self.origins.len() - 1
            }
        };
        u32::try_from(index).unwrap_or(CharStyle::UNKNOWN)
    }

    /// Read `cell` with the opaque styles of `runs` while it holds `text`.
    fn set(&mut self, cell: u64, text: &str, runs: &Runs) {
        self.texts.remove(&cell);
        if runs.is_empty() {
            return;
        }
        let mut marked = Text::new();
        for (range, origin) in runs {
            let Some(piece) = text.get(range.clone()) else {
                return;
            };
            let style = match origin {
                Some(origin) => CharStyle::opaque(self.id(*origin)),
                None => CharStyle::default(),
            };
            marked.push_styled(piece, &style);
        }
        self.texts.insert(cell, marked);
    }

    /// The text of `cell` with its opaque styles when the row holds `text`.
    pub(super) fn value(&self, cell: u64, text: &str) -> Option<Value> {
        let marked = self.texts.get(&cell).filter(|m| m.as_str() == text)?;
        Some(Value::Text(marked.clone()))
    }

    /// The marked cells as the row holds them now.
    pub(super) fn values<'a>(
        &'a self,
        row: &'a BTreeMap<u64, String>,
    ) -> impl Iterator<Item = (u64, Value)> + 'a {
        self.texts
            .keys()
            .filter_map(|cell| Some((*cell, self.value(*cell, row.get(cell)?)?)))
    }

    /// The runs of `value`, written as `text`, by origin.
    fn origins(&self, value: &Value, text: &str, allow_new: bool) -> Result<Runs, Unwritable> {
        let Some(styled) = value.as_text() else {
            return Ok(Vec::new());
        };
        let runs = styled.styled_runs();
        if !runs.is_empty() && styled.as_str() != text {
            return Err(Unwritable::Formatted);
        }
        let mut origins = Vec::with_capacity(runs.len());
        for (range, style) in runs {
            let origin = match style.opaque {
                Some(id) if style == CharStyle::opaque(id) => {
                    *self.origins.get(id as usize).ok_or(Unwritable::Formatted)?
                }
                None if allow_new => Origin::Style(new_style(&style).ok_or(Unwritable::Formatted)?),
                _ => return Err(Unwritable::Formatted),
            };
            origins.push((range, origin));
        }
        tiled(origins, text).ok_or(Unwritable::Formatted)
    }

    /// The formatting a calculation writes into `cell`: `value` as text
    /// `text`, over `existing`, its stored text, while the write's row
    /// holds `row`. `None` when the cell is written plain or left as
    /// stored. Later formulas read `cell` with the result's formatting.
    pub(super) fn written(
        &mut self,
        stored: Option<&StoredFormatting>,
        cell: u64,
        (value, text): (&Value, &str),
        (existing, row): (&str, &BTreeMap<u64, String>),
        text_field: bool,
    ) -> Result<Option<WrittenRuns>, Unwritable> {
        if self.unread(cell, row) {
            return Err(Unwritable::Unknown);
        }
        let calculated_styles = stored.and_then(|s| s.calculated_styles.as_deref());
        let result = self.origins(value, text, text_field && calculated_styles.is_some())?;
        // FileMaker kept the stored run when the measured history kept its
        // text. Its masked-out slots changed, which no reader shows. Runs
        // the evaluator joined are the same formatting.
        if text == existing {
            let kept = own(stored, cell, existing);
            if merged(&result, calculated_styles) == merged(&kept, calculated_styles) {
                // Later formulas read the cell as stored, even where a
                // script's value for it was read before (#1990).
                self.set(cell, text, &kept);
                return Ok(None);
            }
        }
        if result
            .iter()
            .any(|(_, origin)| *origin == Some(Origin::Unreadable))
        {
            return Err(Unwritable::Unreadable);
        }
        if text == existing && !text.is_empty() {
            return Err(Unwritable::Restyled);
        }
        // Before the text is read with them again: a result can have many
        // more runs than a cell can hold.
        if result.len() > self.run_limit {
            return Err(Unwritable::TooManyRuns);
        }
        self.set(cell, text, &result);
        Ok((!result.is_empty()).then(|| {
            result
                .into_iter()
                .map(|(range, origin)| match origin {
                    Some(Origin::Style(style)) => (range, Some(style)),
                    _ => (range, None),
                })
                .collect()
        }))
    }

    /// Later formulas read `cell`, which now holds `text`, as formatting
    /// that cannot be written (a styled history the host formats itself).
    pub(super) fn unwritable(&mut self, cell: u64, text: &str) {
        let runs = tiled([(0..text.len(), Origin::Unreadable)], text);
        self.set(cell, text, &runs.unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text read unchanged keeps its stored runs, even two of one style
    /// the evaluator joins. The same text without them, or with a style
    /// the formula set or an unknown one, is refused, as is a cell whose
    /// text the host could not read, until the user types a value over it.
    #[test]
    fn a_change_to_formatting_alone_is_refused() {
        let runs = StoredCell::Runs(vec![(0..1, 4), (1..2, 4), (2..5, 9)]);
        let cells = [
            (7, runs),
            (8, StoredCell::Unknown),
            (9, StoredCell::Misplaced),
        ];
        let formatting = StoredFormatting::new(cells.into(), 117);
        let existing = BTreeMap::from([(7, "abcde".to_owned())]);
        let mut marks = Marks::new(&formatting, &existing);
        let kept = marks.value(7, "abcde").unwrap();
        assert_eq!(kept.as_text().unwrap().styled_runs().len(), 2);
        let mut write = |value: &Value| {
            marks.written(
                Some(&formatting),
                7,
                (value, "abcde"),
                ("abcde", &existing),
                true,
            )
        };
        assert_eq!(write(&kept), Ok(None));
        assert_eq!(write(&Value::text("abcde")), Err(Unwritable::Restyled));
        let red = CharStyle {
            color: Some(0xff0000),
            ..CharStyle::default()
        };
        for style in [red, CharStyle::opaque(CharStyle::UNKNOWN)] {
            let styled = Value::Text(Text::styled("abcde", style));
            assert_eq!(write(&styled), Err(Unwritable::Formatted));
        }
        // A row holding a value is not enough: only one the user typed,
        // and not over a cell under a key the host would not replace.
        let x = (&Value::text("x"), "x");
        let typed = BTreeMap::from([(8, "typed".to_owned())]);
        let unknown = marks.written(Some(&formatting), 8, x, ("", &typed), true);
        assert_eq!(unknown, Err(Unwritable::Unknown));
        let changes = [8, 9].map(|cell| (cell, Some("typed".to_owned())));
        let changes = BTreeMap::from(changes);
        // Not a value that is not the user's own entry: a step's.
        assert_eq!(marks.type_over(&changes, |cell| cell != 8), BTreeSet::new());
        assert_eq!(marks.type_over(&changes, |_| true), BTreeSet::from([8]));
        let row = BTreeMap::from([8, 9].map(|cell| (cell, "typed".to_owned())));
        let dirty = BTreeSet::from([8, 9]);
        assert_eq!(marks.misplaced(&row, &dirty), Some(9));
        let replaced = marks.written(Some(&formatting), 8, x, ("", &typed), true);
        assert_eq!(replaced, Ok(None));
    }
}
