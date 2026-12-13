//! Prepending styled text to the measured local history cell
//! (auto-entry.md, A styled previous value). Retain each prior style
//! payload and shift the original run boundaries by UTF-16 units.

use super::{apply_values, error, key_bytes, rule_text, Cell, DataError, OwnedNode};
use om_data::{calc::CharStyle, rules::PreparedRecord, scripts::bytes_node};

/// Return the styled cells separately for exact readback after submission.
pub(crate) fn apply(
    node: &mut OwnedNode,
    ready: &mut PreparedRecord,
) -> Result<Vec<OwnedNode>, DataError> {
    let mut styled = Vec::new();
    for (&field, style) in &ready.history_prefixes {
        let key = key_bytes(field);
        let value = ready.values.remove(&field).flatten();
        let cell = value
            .as_deref()
            .and_then(|bytes| prepend(&key, node.child(&key), bytes, style))
            .ok_or_else(|| {
                DataError::with_code(
                    error::UNAVAILABLE,
                    "Cannot preserve the stored history formatting. No values were changed.",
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

type Style = [u8; 13];
const DEFAULT: Style = [0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 255, 0];

fn prepend(
    key: &[u8],
    previous: Option<&OwnedNode>,
    bytes: &[u8],
    style: &CharStyle,
) -> Option<OwnedNode> {
    let text = om_scsu::decode_scsu(bytes).ok()?;
    let units = u32::try_from(text.encode_utf16().count()).ok()?;
    let mut runs = Vec::new();
    let mut default = DEFAULT;
    if let Some(old) = previous {
        let cell = Cell::from_owned(old);
        let suffix = rule_text(&cell)?;
        let prefix = text.strip_suffix(&suffix)?;
        let mut offset = u32::try_from(prefix.encode_utf16().count()).ok()?;
        let format = old.child(&[0xff])?;
        let [stream] = format.children.as_slice() else {
            return None;
        };
        let raw = stream.value.as_deref()?;
        if old.value.is_some()
            || format.value.is_some()
            || stream.segment != [1]
            || !stream.children.is_empty()
            || raw.len() > 1000
            || old.child(&[0])?.value.as_deref()
                != Some(&header(om_scsu::encode_scsu(&suffix).len(), units - offset))
        {
            return None;
        }
        default = raw.get(default_offset(raw)?..)?.first_chunk().copied()?;
        if default[..2] != [0, 0] || default[12] != 0 {
            return None;
        }
        let decoded = om_layout::StyledText::from_cell(&cell)?;
        for run in decoded.character_runs {
            let style: Style = run.style.raw.try_into().ok()?;
            runs.push((offset, style));
            offset += suffix.get(run.range)?.encode_utf16().count() as u32;
        }
        // Byte equality also checks the terminal run, use counts, style
        // order, and that decoding did not discard any unknown data.
        let shift = prefix.encode_utf16().count() as u32;
        if runs.is_empty() || offset != units || encode(&runs, default, units, shift)? != raw {
            return None;
        }
    }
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
    if let Some(first) = runs.first_mut().filter(|(_, s)| *s == added) {
        first.0 = 0;
    } else {
        runs.insert(0, (0, added));
    }
    let stream = encode(&runs, default, units, 0)?;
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

fn encode(runs: &[(u32, Style)], default: Style, units: u32, shift: u32) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut styles = vec![(default, 1u32)];
    bytes.extend((runs.len() as u32 + 1).to_be_bytes());
    for &(start, style) in runs {
        let index = styles
            .iter()
            .position(|(s, _)| *s == style)
            .unwrap_or_else(|| {
                styles.push((style, 0));
                styles.len() - 1
            });
        styles[index].1 += 1;
        bytes.extend(start.checked_sub(shift)?.to_be_bytes());
        bytes.extend((index as u32).to_be_bytes());
    }
    bytes.extend(units.checked_sub(shift)?.to_be_bytes());
    bytes.extend(0u32.to_be_bytes());
    bytes.extend((styles.len() as u32).to_be_bytes());
    for (style, uses) in styles {
        bytes.extend(uses.to_be_bytes());
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(style);
    }
    (bytes.len() <= 1000).then_some(bytes)
}
