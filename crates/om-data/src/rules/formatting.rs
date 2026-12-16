//! The character formatting of the text a write's calculations replace
//! (#1429; auto-entry.md, A styled previous value; calc-values.md 5).
//!
//! The host names the style of each stored run. Each run reaches the
//! evaluator with a placeholder style of its own, so the runs of a result
//! say which stored style each character came from. The evaluator moves
//! styles the way FileMaker does (`&` and `Substitute` keep them). Text a
//! formula adds unstyled is written unformatted. A style a formula sets
//! itself (`TextColor`), or text from formatting the host could not read,
//! refuses the write: OpenMaker writes no style the host did not supply.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use om_calc::{CharStyle, Text, Value};

/// A stored cell's formatted runs, in order: UTF-8 byte ranges of its
/// text, each with the id of a style that only the host interprets. The
/// text between them is unformatted.
pub type StoredRuns = Vec<(Range<usize>, u32)>;

/// The runs a write gives a cell: UTF-8 byte ranges of its new text, each
/// with a stored style id, or `None` for text written unformatted.
pub type WrittenRuns = Vec<(Range<usize>, Option<u32>)>;

/// The formatted text cells of the record a write changes, by cell: their
/// runs, or `None` for formatting the host cannot read (paragraph styles,
/// an unknown stream). The host supplies it in
/// [`super::WriteContext::stored_formatting`]. Without it, a calculated
/// value is written as plain text, as before #1429.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredFormatting(Arc<BTreeMap<u64, Option<StoredRuns>>>);

impl StoredFormatting {
    pub fn new(cells: BTreeMap<u64, Option<StoredRuns>>) -> Self {
        Self(Arc::new(cells))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn has(&self, cell: u64) -> bool {
        self.0.contains_key(&cell)
    }
}

/// Why a calculated value cannot be written with its formatting.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unwritable {
    /// A style the formula set, or one the host did not supply.
    Formatted,
    /// Text that came from formatting the host could not read.
    Unreadable,
    /// The same text in different formatting: unmeasured in FileMaker.
    Restyled,
    /// Text that reads the placeholders' names (`GetAsCSS`).
    ReadsStyles,
    /// A looked-up value over formatted text: the copied value's own
    /// formatting is not read.
    Copied,
}

impl Unwritable {
    pub(super) fn message(&self, field: &str) -> String {
        let reason = match self {
            Self::Formatted => "its calculated value has character formatting OpenMaker cannot write yet",
            Self::Unreadable => "its calculation keeps text whose formatting OpenMaker cannot read",
            Self::Restyled => "its calculation changes only the formatting of its text, which OpenMaker cannot write yet",
            Self::ReadsStyles => "its calculation reads the character formatting of its inputs, which OpenMaker cannot evaluate yet",
            Self::Copied => "its lookup would replace formatted text, and OpenMaker does not read the formatting of the copied value",
        };
        format!("Field {field}: {reason}. No values were changed.")
    }
}

/// Where a run of a calculated text came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Style(u32),
    /// The formatting of a cell the host could not read.
    Unreadable,
}

/// Begins each placeholder's font name. A noncharacter, so it does not
/// occur in a font name or a field's text.
const MARK: char = '\u{FDD0}';

fn placeholder(index: usize) -> CharStyle {
    CharStyle {
        font: Some(format!("{MARK}{index}")),
        ..CharStyle::default()
    }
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

/// The formatting `stored` gives `cell`, which holds `text`.
fn own(stored: Option<&StoredFormatting>, cell: u64, text: &str) -> Runs {
    let unreadable = || vec![(0..text.len(), Some(Origin::Unreadable))];
    match stored.and_then(|stored| stored.0.get(&cell)) {
        None => Vec::new(),
        _ if text.is_empty() => Vec::new(),
        Some(Some(runs)) => {
            let runs = runs
                .iter()
                .map(|(range, style)| (range.clone(), Origin::Style(*style)));
            tiled(runs, text).unwrap_or_else(unreadable)
        }
        Some(None) => unreadable(),
    }
}

/// The inputs of a write whose text carries placeholder styles, by cell,
/// and what each placeholder stands for.
#[derive(Debug, Default)]
pub(super) struct Marks {
    texts: BTreeMap<u64, Text>,
    origins: Vec<Origin>,
}

impl Marks {
    /// The cells of `stored`, each read with its placeholders while the
    /// row holds its stored text.
    pub(super) fn new(stored: &StoredFormatting, existing: &BTreeMap<u64, String>) -> Self {
        let mut marks = Self::default();
        for cell in stored.0.keys() {
            let text = existing.get(cell).map_or("", String::as_str);
            marks.set(*cell, text, &own(Some(stored), *cell, text));
        }
        marks
    }

    /// Read `cell` with the placeholders of `runs` while it holds `text`.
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
                Some(origin) => {
                    self.origins.push(*origin);
                    placeholder(self.origins.len() - 1)
                }
                None => CharStyle::default(),
            };
            marked.push_styled(piece, &style);
        }
        self.texts.insert(cell, marked);
    }

    /// The text of `cell` with its placeholders when the row holds `text`.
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
    fn origins(&self, value: &Value, text: &str) -> Result<Runs, Unwritable> {
        let Some(styled) = value.as_text() else {
            return Ok(Vec::new());
        };
        let runs = styled.styled_runs();
        if !runs.is_empty() && styled.as_str() != text {
            return Err(Unwritable::Formatted);
        }
        let mut origins = Vec::new();
        for (range, style) in runs {
            let index = style
                .font
                .as_deref()
                .and_then(|font| font.strip_prefix(MARK))
                .and_then(|index| index.parse::<usize>().ok())
                .filter(|index| style == placeholder(*index))
                .ok_or(Unwritable::Formatted)?;
            let origin = *self.origins.get(index).ok_or(Unwritable::Formatted)?;
            origins.push((range, origin));
        }
        tiled(origins, text).ok_or(Unwritable::Formatted)
    }

    /// The formatting a calculation writes into `cell`: `value` as text
    /// `text`, over `existing`, its stored text. `None` when the cell is
    /// written plain or left as stored. Later formulas read `cell` with
    /// the result's formatting.
    pub(super) fn written(
        &mut self,
        stored: Option<&StoredFormatting>,
        cell: u64,
        (value, text): (&Value, &str),
        existing: &str,
    ) -> Result<Option<WrittenRuns>, Unwritable> {
        if !self.texts.is_empty() && text.contains(MARK) {
            return Err(Unwritable::ReadsStyles);
        }
        let result = self.origins(value, text)?;
        // FileMaker kept the stored run when the measured history kept its
        // text. Its masked-out slots changed, which no reader shows.
        if text == existing && result == own(stored, cell, existing) {
            return Ok(None);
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
    pub(super) fn opaque(&mut self, cell: u64, text: &str) {
        let runs = tiled([(0..text.len(), Origin::Unreadable)], text);
        self.set(cell, text, &runs.unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text read unchanged keeps its stored runs. The same text without
    /// them, or with a style the formula set, is refused.
    #[test]
    fn a_change_to_formatting_alone_is_refused() {
        let formatting = StoredFormatting::new([(7, Some(vec![(0..2, 4), (2..5, 9)]))].into());
        let existing = BTreeMap::from([(7, "abcde".to_owned())]);
        let mut marks = Marks::new(&formatting, &existing);
        let kept = marks.value(7, "abcde").unwrap();
        let mut write =
            |value: &Value| marks.written(Some(&formatting), 7, (value, "abcde"), "abcde");
        assert_eq!(write(&kept), Ok(None));
        assert_eq!(write(&Value::text("abcde")), Err(Unwritable::Restyled));
        let red = CharStyle {
            color: Some(0xff0000),
            ..CharStyle::default()
        };
        let colored = Value::Text(Text::styled("abcde", red));
        assert_eq!(write(&colored), Err(Unwritable::Formatted));
    }
}
