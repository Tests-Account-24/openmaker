//! The character runs of record cells a write changes (#1429;
//! auto-entry.md, A styled previous value). Read a stored cell's runs for
//! the record rules, which name each style by its index in [`Styles`],
//! then write the runs a calculation gives, the measured history among
//! them. Only forms this writer reproduces byte for byte are read
//! (layout-model.md 8.1): the 12-byte header, a single character stream
//! of at most 1000 bytes and 13-byte styles. The rules refuse a change to
//! text in any other form, and any calculation that reads or replaces a
//! cell whose text is not read exactly, formatted or not.

use std::collections::BTreeMap;
use std::ops::Range;

use super::{
    apply_values, error, history, key_bytes, stored_cell_text, Cell, DataError, OwnedNode,
    MOD_COUNT,
};
use om_data::rules::{
    PreparedRecord, RecordEnvironment, StoredCell, StoredFormatting, WriteContext, WrittenRuns,
    WrittenStyle,
};
use om_data::scripts::bytes_node;

pub(super) type Style = [u8; 13];
pub(super) const DEFAULT: Style = [0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 255, 0];

/// The largest character stream this writer stores: one chunk.
const STREAM_LIMIT: usize = 1000;
/// The bytes of a stream with no runs but its terminal one: the run count,
/// that run, the style count and one 21-byte style entry.
const STREAM_BASE: usize = 4 + 8 + 4 + 21;
/// The most runs a stream of [`STREAM_LIMIT`] bytes holds: each run takes
/// 8 bytes, and a formatted one at least one more style entry.
const MAX_RUNS: usize = (STREAM_LIMIT - STREAM_BASE - 21) / 8;

/// The styles the rules name by index, and each formatted cell's default
/// style (index 0 of its stream).
#[derive(Default)]
pub(crate) struct Styles {
    styles: Vec<Style>,
    defaults: BTreeMap<u64, Style>,
}

/// The formatted text cells of stored record `node` for the rules, and
/// the styles they name, with every cell whose text the rules are not
/// given (`text_values`). `None`: there is no such cell.
pub(crate) fn read(node: &OwnedNode) -> (Option<StoredFormatting>, Styles) {
    let mut styles = Styles::default();
    let mut cells = BTreeMap::new();
    // The keys of each cell, which the reader takes by numeric value. A
    // write replaces only the one in the cell id's own form (`key_bytes`).
    let mut keys = BTreeMap::<u64, Vec<&[u8]>>::new();
    for child in &node.children {
        if let Some(id) = om_hbam::slot::be_uint(&child.segment) {
            keys.entry(id).or_default().push(&child.segment);
        }
    }
    for child in &node.children {
        let Some(id) = om_hbam::slot::be_uint(&child.segment) else {
            continue;
        };
        if child.child(&[0xff]).is_none() {
            // Bytes that are not masked SCSU, or chunks that disagree with
            // their header (#2012): unknown, as formatted text is below,
            // so that no calculation reads the cell as empty.
            if id != MOD_COUNT && stored_cell_text(&Cell::from_owned(child)).is_none() {
                cells.insert(id, StoredCell::Unknown);
            }
            continue;
        }
        let formatting = match stored(child) {
            Some(stored) => {
                styles.defaults.insert(id, stored.default);
                // A style with no mask bits sets nothing: unformatted text.
                let runs = stored.runs.into_iter();
                let runs = runs
                    .filter(|(_, style)| style[..2] != [0, 0] || style[12] != 0)
                    .map(|(range, style)| (range, styles.id(style)));
                StoredCell::Runs(runs.collect())
            }
            // The rules read this text (`text_values`) beside formatting
            // they may not keep.
            None if stored_cell_text(&Cell::from_owned(child)).is_some() => StoredCell::Unreadable,
            // Text chunks that disagree with their header: the rules have
            // no text for the cell, and must not read it as empty.
            None => StoredCell::Unknown,
        };
        if cells.get(&id) != Some(&StoredCell::Unknown) {
            cells.insert(id, formatting);
        }
    }
    // Text the rules have no text for under a key a write would leave
    // beside the new one: one in another form than the id's own, or with
    // another key of the same id.
    for (id, keys) in keys {
        if cells.get(&id) == Some(&StoredCell::Unknown) && keys != [key_bytes(id).as_slice()] {
            cells.insert(id, StoredCell::Misplaced);
        }
    }
    let formatting = (!cells.is_empty()).then(|| {
        let known = styles
            .styles
            .iter()
            .enumerate()
            .filter_map(|(id, style)| Some((id as u32, calculated_style(style)?)))
            .collect();
        StoredFormatting::new(cells, MAX_RUNS).with_calculated_styles(known)
    });
    (formatting, styles)
}

/// Whether a calculation's value of stored `cell` carries its character
/// formatting exactly (`RecordValues::inexact_styles`): it has none, or
/// this writer reads it and a calculation can set each of its styles,
/// so text written back in the styles the value gives it keeps them
/// (<https://github.com/OpenMaker-Dev/openmaker/issues/2389>). A color's
/// alpha other than 255, a size of 0 points (a calculation reads no size
/// from it, and a write of the text keeps none), an attribute or form
/// this writer does not read, or paragraph styles are not.
pub(crate) fn read_exactly(cell: &Cell) -> bool {
    let Cell::Nested(entries) = cell else {
        return true;
    };
    if !entries
        .iter()
        .any(|(path, _)| path.first().is_some_and(|key| key == &[0xff]))
    {
        return true;
    }
    let mut node = OwnedNode::list(Vec::new(), Vec::new());
    for (path, value) in entries {
        let path: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
        node.ensure(&path).value.clone_from(value);
    }
    stored(&node).is_some_and(|stored| {
        stored.runs.iter().all(|(_, style)| {
            (style[..2] == [0, 0] && style[12] == 0)
                || calculated_style(style)
                    .is_some_and(|style| !matches!(style, WrittenStyle::Size { points: 0, .. }))
        })
    })
}

/// A new record or one with no stored formatting can acquire styles.
pub(crate) fn blank() -> StoredFormatting {
    // Most records have no styles. Share the two empty maps across
    // rule evaluations, including previews.
    static BLANK: std::sync::LazyLock<StoredFormatting> = std::sync::LazyLock::new(|| {
        StoredFormatting::new(BTreeMap::new(), MAX_RUNS).with_calculated_styles(BTreeMap::new())
    });
    BLANK.clone()
}

/// The attributes a formula can set, ignoring masked-out slots
/// (layout-model.md 8.1). A stored style with any other attributes
/// can only be copied unchanged.
fn calculated_style(style: &Style) -> Option<WrittenStyle> {
    if style[12] != 0 {
        return None;
    }
    let mask = u16::from_be_bytes([style[0], style[1]]);
    match mask {
        4 if style[11] == 255 => Some(WrittenStyle::Color(u32::from_be_bytes([
            0, style[8], style[9], style[10],
        ]))),
        2 | 0x3fb2 if mask == 2 || style[4..6] == [0, 0] => Some(WrittenStyle::Size {
            points: u16::from_be_bytes([style[6], style[7]]),
            plain: mask == 0x3fb2,
        }),
        _ => None,
    }
}

/// `environment` with `formatting` for the rules to read, if any.
pub(crate) fn environment(
    environment: &RecordEnvironment,
    formatting: Option<StoredFormatting>,
) -> Option<RecordEnvironment> {
    let context = WriteContext {
        stored_formatting: Some(formatting?),
        ..environment.context.clone()
    };
    Some(RecordEnvironment {
        context,
        ..environment.clone()
    })
}

impl Styles {
    fn id(&mut self, style: Style) -> u32 {
        let index = match self.styles.iter().position(|s| *s == style) {
            Some(index) => index,
            None => {
                self.styles.push(style);
                self.styles.len() - 1
            }
        };
        index as u32
    }

    /// Cell `id` holding masked SCSU `bytes` in `runs`. Unformatted text
    /// takes the cell's default style.
    fn cell(&self, id: u64, bytes: &[u8], runs: &WrittenRuns) -> Option<OwnedNode> {
        let text = om_scsu::decode_scsu(bytes).ok()?;
        let default = self.defaults.get(&id).copied().unwrap_or(DEFAULT);
        let runs = runs
            .iter()
            .map(|(range, style)| {
                let style = match style {
                    Some(WrittenStyle::Stored(index)) => *self.styles.get(*index as usize)?,
                    Some(WrittenStyle::Color(rgb)) => {
                        let mut style = default;
                        style[..2].copy_from_slice(&4u16.to_be_bytes());
                        style[8..11].copy_from_slice(&rgb.to_be_bytes()[1..]);
                        style[11] = 255;
                        style
                    }
                    Some(WrittenStyle::Size { points, plain }) => {
                        let mut style = default;
                        let mask: u16 = if *plain { 0x3fb2 } else { 2 };
                        style[..2].copy_from_slice(&mask.to_be_bytes());
                        style[4..6].fill(0);
                        style[6..8].copy_from_slice(&points.to_be_bytes());
                        style
                    }
                    None => default,
                };
                Some((range.clone(), style))
            })
            .collect::<Option<Vec<_>>>()?;
        cell(&key_bytes(id), bytes, &text, &runs, default)
    }
}

/// Write the prepared history and formatted cells over `node` with the
/// plain ones. Return the formatted cells for exact readback after
/// submission.
pub(crate) fn apply(
    node: &mut OwnedNode,
    ready: &mut PreparedRecord,
    styles: &Styles,
) -> Result<Vec<OwnedNode>, DataError> {
    let mut styled = Vec::new();
    for (&field, style) in &ready.history_styles {
        let key = key_bytes(field);
        let value = ready.values.remove(&field).flatten();
        let cell = value
            .as_deref()
            .and_then(|bytes| history::styled_cell(&key, node.child(&key), bytes, style))
            .ok_or_else(|| {
                DataError::with_code(
                    error::UNAVAILABLE,
                    "Cannot preserve the stored history formatting. No values were changed.",
                )
            })?;
        styled.push(cell);
    }
    for (&id, runs) in &ready.formatting {
        let value = ready.values.remove(&id).flatten();
        let cell = value
            .as_deref()
            .and_then(|bytes| styles.cell(id, bytes, runs))
            .ok_or_else(|| {
                DataError::with_code(
                    error::UNAVAILABLE,
                    "Cannot keep the stored character formatting of a calculated value. \
                     No values were changed.",
                )
            })?;
        styled.push(cell);
    }
    apply_values(node, std::mem::take(&mut ready.values));
    for cell in &styled {
        node.set_child(cell.clone());
    }
    Ok(styled)
}

/// A stored cell's text and character runs (UTF-8 byte ranges).
pub(super) struct Stored {
    pub text: String,
    pub default: Style,
    pub runs: Vec<(Range<usize>, Style)>,
}

/// `old`'s runs, when this writer would write its stream back byte for
/// byte, including style order, use counts and any terminal run.
pub(super) fn stored(old: &OwnedNode) -> Option<Stored> {
    let cell = Cell::from_owned(old);
    let text = stored_cell_text(&cell)?;
    let units = u32::try_from(text.encode_utf16().count()).ok()?;
    let format = old.child(&[0xff])?;
    let [stream] = format.children.as_slice() else {
        return None;
    };
    let raw = stream.value.as_deref()?;
    if old.value.is_some()
        || format.value.is_some()
        || stream.segment != [1]
        || !stream.children.is_empty()
        || raw.len() > STREAM_LIMIT
        || old.child(&[0])?.value.as_deref()
            != Some(&header(om_scsu::encode_scsu(&text).len(), units))
    {
        return None;
    }
    let default: Style = raw.get(default_offset(raw)?..)?.first_chunk().copied()?;
    // In the measured calculations style zero belongs to the first
    // visible run. In the history it is an unstyled terminal run.
    let terminal = default[..2] == [0, 0] && default[12] == 0;
    if !terminal && calculated_style(&default).is_none() {
        return None;
    }
    let decoded = om_layout::StyledText::from_cell(&cell)?;
    if decoded.text != text {
        return None;
    }
    let mut runs = Vec::new();
    for run in decoded.character_runs {
        let style: Style = run.style.raw.try_into().ok()?;
        if !terminal
            && (style[..2] != [0, 0] || style[12] != 0)
            && calculated_style(&style).is_none()
        {
            return None;
        }
        runs.push((run.range, style));
    }
    // Byte equality also checks the terminal run, use counts, style
    // order, and that decoding did not discard any unknown data.
    let terminal = terminal.then_some((units, default));
    if runs.is_empty() || encode(&starts(&text, &runs)?, terminal)? != raw {
        return None;
    }
    Some(Stored {
        text,
        default: terminal.map_or(DEFAULT, |(_, style)| style),
        runs,
    })
}

/// The cell `key` holding masked SCSU `bytes`, `text`, in `runs`, which
/// cover it in order.
pub(super) fn cell(
    key: &[u8],
    bytes: &[u8],
    text: &str,
    runs: &[(Range<usize>, Style)],
    default: Style,
) -> Option<OwnedNode> {
    let units = u32::try_from(text.encode_utf16().count()).ok()?;
    let starts = starts(text, runs)?;
    // The calculated streams start and end styled. Keep the terminal
    // default for histories, other stored styles and plain ends.
    let compact = default == DEFAULT
        && starts
            .first()
            .is_some_and(|(_, s)| calculated_style(s).is_some())
        && starts
            .last()
            .is_some_and(|(_, s)| calculated_style(s).is_some())
        && starts
            .iter()
            .all(|(_, s)| *s == default || calculated_style(s).is_some());
    let stream = encode(&starts, (!compact).then_some((units, default)))?;
    let mut children = vec![OwnedNode::leaf([0], header(bytes.len(), units))];
    for (i, piece) in bytes.chunks(1000).enumerate() {
        children.push(OwnedNode::leaf(
            om_hbam::serial::encode(i as u64 + 1),
            piece,
        ));
    }
    children.push(OwnedNode::list([0xff], vec![bytes_node(&[1], &stream)]));
    Some(OwnedNode::list(key, children))
}

/// The UTF-16 offset each of `runs` starts at, when they cover `text`.
fn starts(text: &str, runs: &[(Range<usize>, Style)]) -> Option<Vec<(u32, Style)>> {
    let mut starts = Vec::with_capacity(runs.len());
    let (mut end, mut offset) = (0, 0u32);
    for (range, style) in runs {
        if range.start != end || range.is_empty() {
            return None;
        }
        starts.push((offset, *style));
        let units = text.get(range.clone())?.encode_utf16().count();
        offset = offset.checked_add(u32::try_from(units).ok()?)?;
        end = range.end;
    }
    (end == text.len()).then_some(starts)
}

fn header(bytes: usize, units: u32) -> Vec<u8> {
    [bytes as u32, units, 5]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect()
}

fn default_offset(raw: &[u8]) -> Option<usize> {
    let count = u32::from_be_bytes(*raw.first_chunk()?) as usize;
    (count <= raw.len() / 8).then(|| 16 + 8 * count)
}

fn encode(runs: &[(u32, Style)], terminal: Option<(u32, Style)>) -> Option<Vec<u8>> {
    // Every run adds 8 bytes; its style may add 21 more.
    if STREAM_BASE + 8 * runs.len() > STREAM_LIMIT {
        return None;
    }
    let mut bytes = Vec::with_capacity(STREAM_LIMIT);
    let mut styles = Vec::new();
    if let Some((_, default)) = terminal {
        styles.push((default, 1u32));
    }
    bytes.extend((runs.len() as u32 + u32::from(terminal.is_some())).to_be_bytes());
    for &(start, style) in runs {
        let index = styles
            .iter()
            .position(|(s, _)| *s == style)
            .unwrap_or_else(|| {
                styles.push((style, 0));
                styles.len() - 1
            });
        styles[index].1 += 1;
        bytes.extend(start.to_be_bytes());
        bytes.extend((index as u32).to_be_bytes());
    }
    if let Some((units, _)) = terminal {
        bytes.extend(units.to_be_bytes());
        bytes.extend(0u32.to_be_bytes());
    }
    bytes.extend((styles.len() as u32).to_be_bytes());
    for (style, uses) in styles {
        bytes.extend(uses.to_be_bytes());
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(style);
    }
    (bytes.len() <= STREAM_LIMIT).then_some(bytes)
}
