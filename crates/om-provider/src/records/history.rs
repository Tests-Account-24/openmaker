//! Write the measured local history cell (auto-entry.md, A styled
//! previous value). Validate the old stream before replacing it or
//! shifting its runs past the prepended text.

use super::formatting::{cell, stored, DEFAULT};
use super::OwnedNode;
use om_data::rules::HistoryStyle;

pub(super) fn styled_cell(
    key: &[u8],
    previous: Option<&OwnedNode>,
    bytes: &[u8],
    change: &HistoryStyle,
) -> Option<OwnedNode> {
    let text = om_scsu::decode_scsu(bytes).ok()?;
    let mut runs = Vec::new();
    let mut default = DEFAULT;
    // Validate the old stream even for an explicit replacement. Unknown
    // stored formatting must still refuse the edit.
    if let Some(old) = previous {
        let old = stored(old)?;
        default = old.default;
        if let HistoryStyle::Prepend(_) = change {
            let shift = text.strip_suffix(&old.text)?.len();
            runs = old
                .runs
                .into_iter()
                .map(|(range, style)| (range.start + shift..range.end + shift, style))
                .collect();
        }
    }
    let style = match change {
        HistoryStyle::Prepend(style) | HistoryStyle::Replace(style) => style,
    };
    let mut added = default;
    let (mask, faces): (u16, u16) = match style.flags {
        0xffff0000 => (0x3fb4, 0),
        0x200 => (0x0024, 0x200),
        _ => return None,
    };
    added[..2].copy_from_slice(&mask.to_be_bytes());
    added[4..6].copy_from_slice(&faces.to_be_bytes());
    added[8..11].copy_from_slice(&style.color?.to_be_bytes()[1..]);
    added[11] = 255;
    let end = runs.first().map_or(text.len(), |(range, _)| range.start);
    match runs.first_mut() {
        Some((range, first)) if *first == added => range.start = 0,
        _ => runs.insert(0, (0..end, added)),
    }
    cell(key, bytes, &text, &runs, default)
}
