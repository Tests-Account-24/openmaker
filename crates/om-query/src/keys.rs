//! The keys a field's indexes hold for a record's stored values
//! (query-program.md 7.1-7.3), as a host builds them: what OpenMaker Server
//! writes into a file it hosts, and what a client keys a find with when the
//! host has no index yet ([`crate::find::ClientFind`]).
//!
//! Every key here is cut as an index holds it, to its first
//! [`om_collate::INDEX_KEY_LIMIT`] bytes (7.1), so that the keys a host
//! stores and the keys its readers compute agree for long values. A
//! record's index entries ([`record_value_entries`], [`word_entries`]) add
//! [`om_collate::TOO_LONG_KEY`] when one of its keys was cut, as FileMaker
//! stores them; readers skip that entry ([`crate::index`]).

use std::collections::BTreeSet;

use om_collate::{DateOrder, NumberFormat};
use om_hbam::DataType;

/// Each nonempty line of a Text value has its own value-index entry
/// (query-program.md 7.1). CRLF leaves an empty line between its halves.
pub const VALUE_SEPARATORS: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];

/// The value-index key of an empty value, text or typed (7.2, 7.3:
/// `DBMetaTree::KNullEntry`).
pub const EMPTY_TEXT_KEY: &[u8] = &[0x01];

/// The value-index key under which a number, date, time or timestamp index
/// lists a value FileMaker cannot read as one (7.3: `KInvalidEntry`), such as
/// `abc` in a number field or a date stored as `?`. No other key starts with
/// `fe`.
pub const INVALID_KEY: &[u8] = &[0xfe, 0xff];

/// How a file writes numbers, dates and timestamps, which reading their
/// stored text depends on: its date order and its number format (decimal
/// and thousands separators). A [`DateOrder`] alone reads numbers as en-US
/// does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub order: DateOrder,
    pub numbers: NumberFormat,
}

impl From<DateOrder> for Reading {
    fn from(order: DateOrder) -> Reading {
        Reading {
            order,
            numbers: NumberFormat::default(),
        }
    }
}

// An index key must fit a key segment of the file (hbam-writer.md 2.2).
const _: () = assert!(om_collate::INDEX_KEY_LIMIT <= om_hbam::writer::MAX_SEGMENT);

/// `key` as an index holds it, and whether it was cut to do so.
fn held(mut key: Vec<u8>) -> (Vec<u8>, bool) {
    let cut = om_collate::cut_index_key(&mut key);
    (key, cut)
}

/// Keys as an index holds them: their set, and whether one was cut.
#[derive(Default)]
struct Held {
    keys: BTreeSet<Vec<u8>>,
    cut: bool,
}

impl Held {
    fn add(&mut self, key: Vec<u8>) {
        let (key, cut) = held(key);
        self.cut |= cut;
        self.keys.insert(key);
    }

    /// The keys with [`om_collate::TOO_LONG_KEY`] when one was cut, but
    /// in Unicode raw, which FileMaker never flags (7.1).
    fn entries(mut self, text: TextKeys) -> BTreeSet<Vec<u8>> {
        if self.cut && text != TextKeys::Raw {
            self.keys.insert(om_collate::TOO_LONG_KEY.to_vec());
        }
        self.keys
    }
}

/// How a text field's indexes key text: the form its index language
/// (`Locale::Type`, field definition bytes 4..7) gives (query-program.md
/// 7.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextKeys {
    /// Language 0: no key at all.
    None,
    /// English (21) and English international (77): `01`, then the
    /// DUCET 5.2.0 primary weight of each collation element
    /// ([`om_collate::text_key`]).
    #[default]
    Collated,
    /// System (1) and Unicode standard (3): the collated form, `00 00` and
    /// the secondary weights ([`om_collate::padded_text_key`]).
    CollatedPadded,
    /// Unicode raw (2): `01`, then the UTF-16BE code units.
    Raw,
    /// Japanese (31): `01`, then the Japanese tailoring's weights for kana
    /// and the kanji of JIS X 0208 level 1, the table's for every other
    /// character ([`om_collate::japanese_key`]). A text holding a kanji
    /// outside level 1 has no key in it ([`Self::key`] is `None`): a writer
    /// or a check needing that text's key must refuse it, not skip it.
    /// Not yet the form of [`Self::of_language`] 31, so no reader or writer
    /// uses it (#299).
    Japanese,
}

impl TextKeys {
    /// The form of index language `language`. `None` for the languages
    /// that tailor the table (German, Japanese and the other localized
    /// ones), whose keys are not established.
    pub fn of_language(language: u32) -> Option<TextKeys> {
        match language {
            0 => Some(TextKeys::None),
            21 | 77 => Some(TextKeys::Collated),
            1 | 3 => Some(TextKeys::CollatedPadded),
            2 => Some(TextKeys::Raw),
            _ => None,
        }
    }

    /// The form used for `text` in a stored value index: the usual
    /// [`Self::of_language`] form, or [`Self::Collated`] for Japanese (31)
    /// text in the shared form (query-program.md 7.2). This includes the
    /// measured shared weights of `々` (`11d7`), `〇` (`1205`),
    /// `ー` (`11dd`) and `㐀` (`a3cb`). Other
    /// kana, their marks and kanji are outside this shared-form check.
    pub fn of_language_for(language: u32, text: &str) -> Option<TextKeys> {
        const JAPANESE: u32 = 31;
        let tailored = |c: char| {
            !matches!(c, '々' | '〇' | 'ー' | '㐀')
                && matches!(
                    u32::from(c),
                    0x3005..=0x3007
                        | 0x3040..=0x30FF
                        | 0x31F0..=0x31FF
                        | 0x3400..=0x4DBF
                        | 0x4E00..=0x9FFF
                        | 0xF900..=0xFAFF
                        | 0xFF61..=0xFF9F
                        | 0x1_AFF0..=0x1_AFFF
                        | 0x1_B000..=0x1_B16F
                        | 0x2_0000..=0x3_FFFF
                )
        };
        match language {
            JAPANESE if !text.chars().any(tailored) => Some(TextKeys::Collated),
            _ => TextKeys::of_language(language),
        }
    }

    /// Whether every character of `text` keys in this form: always, but in
    /// [`TextKeys::Japanese`], which does not key a kanji outside level 1
    /// and the other characters [`om_collate::japanese_key`] names. A value
    /// that does not has no index keys at all ([`record_value_keys`],
    /// [`word_keys`]), and whoever needs them must refuse it.
    pub fn keys(self, text: &str) -> bool {
        match self {
            TextKeys::Japanese => om_collate::japanese_key(text).is_some(),
            _ => true,
        }
    }

    /// The key of one line or word as an index holds it: its first
    /// [`om_collate::INDEX_KEY_LIMIT`] bytes (7.1).
    pub fn key(self, text: &str) -> Option<Vec<u8>> {
        self.whole_key(text).map(|key| held(key).0)
    }

    /// The whole key of one line or word, before an index cuts it: what
    /// tells apart values that share a cut key.
    pub fn whole_key(self, text: &str) -> Option<Vec<u8>> {
        match self {
            TextKeys::None => None,
            TextKeys::Collated => Some(om_collate::text_key(text)),
            TextKeys::CollatedPadded => Some(om_collate::padded_text_key(text)),
            TextKeys::Raw => Some(
                std::iter::once(0x01)
                    .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
                    .collect(),
            ),
            TextKeys::Japanese => om_collate::japanese_key(text),
        }
    }
}

/// The value-index keys of a stored value (query-program.md 7.2, 7.3): one
/// per non-empty line of a text value in the `text` form (the empty text's
/// key for empty text); for a number, date, time or timestamp its typed key,
/// [`EMPTY_TEXT_KEY`] when empty and [`INVALID_KEY`] when it is not one
/// ([`typed_value_keys`]). Each is cut as the index holds it (7.1).
pub fn value_keys(
    data_type: DataType,
    value: &str,
    reading: impl Into<Reading>,
    text: TextKeys,
) -> Vec<Vec<u8>> {
    whole_value_keys(data_type, value, reading.into(), text)
        .into_iter()
        .map(|key| held(key).0)
        .collect()
}

/// [`value_keys`] before the index cuts them.
fn whole_value_keys(
    data_type: DataType,
    value: &str,
    reading: Reading,
    text: TextKeys,
) -> Vec<Vec<u8>> {
    match data_type {
        // A value with a character the form does not key has none, not the
        // keys of its other lines (`TextKeys::keys`).
        DataType::Text if !text.keys(value) => Vec::new(),
        DataType::Text => {
            let mut keys: Vec<Vec<u8>> = value
                .split(VALUE_SEPARATORS)
                .filter(|line| !line.is_empty())
                .filter_map(|line| text.whole_key(line))
                .collect();
            if keys.is_empty() {
                keys.extend(text.whole_key(""));
            }
            keys
        }
        DataType::Number | DataType::Date | DataType::Time | DataType::Timestamp => {
            typed_value_keys(data_type, value, reading)
        }
        DataType::Container | DataType::Unknown(_) => Vec::new(),
    }
}

/// The value-index keys of a number, date, time or timestamp value
/// (query-program.md 7.3), its text read as the file writes such values
/// (`reading`):
///
/// - an empty value: [`EMPTY_TEXT_KEY`];
/// - a value read as one: its key ([`om_collate::number_key_in`], read as
///   FileMaker reads a number: `12abc34` is 1234, and the others);
/// - a timestamp stored as a date alone, as FileMaker stores one whose time
///   was invalid: the date's midnight key and [`INVALID_KEY`];
/// - a number holding no number (no digit, `N/A`, `?`), and a date, time or
///   timestamp with no digit (stored as `?`): [`INVALID_KEY`];
/// - other text in a date, time or timestamp field, which OpenMaker does not
///   read: no key.
pub fn typed_value_keys(
    data_type: DataType,
    value: &str,
    reading: impl Into<Reading>,
) -> Vec<Vec<u8>> {
    let Reading { order, numbers } = reading.into();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return vec![EMPTY_TEXT_KEY.to_vec()];
    }
    let key = match data_type {
        // The text as stored: the reading treats spaces itself (`1e3 ` is
        // 13 where the thousands separator is a space, calc-values.md 13).
        DataType::Number => {
            return vec![
                om_collate::number_key_in(value, numbers).unwrap_or_else(|| INVALID_KEY.to_vec())
            ]
        }
        DataType::Date => om_collate::date_key(trimmed, order),
        DataType::Time => om_collate::time_key(trimmed),
        DataType::Timestamp => match om_collate::timestamp_key(trimmed, order) {
            Some(key) => Some(key),
            None => match om_collate::date_key(trimmed, order) {
                // The date's key is also the timestamp key of its midnight.
                Some(date) => return vec![date, INVALID_KEY.to_vec()],
                None => None,
            },
        },
        _ => None,
    };
    match key {
        Some(key) => vec![key],
        None if !trimmed.bytes().any(|b| b.is_ascii_digit()) => vec![INVALID_KEY.to_vec()],
        None => Vec::new(),
    }
}

/// A record's value-index keys for one field: those of each repetition's
/// value, or of the empty value when every repetition is empty (an
/// inference for repeating fields: a find matches any repetition). Each is
/// cut as the index holds it (7.1).
pub fn record_value_keys(
    data_type: DataType,
    texts: &[String],
    reading: impl Into<Reading>,
    text: TextKeys,
) -> BTreeSet<Vec<u8>> {
    held_value_keys(data_type, texts, reading.into(), text).keys
}

/// A record's entries in a field's value index, as a host stores them:
/// [`record_value_keys`] and, when one of them was cut,
/// [`om_collate::TOO_LONG_KEY`] (7.1).
pub fn record_value_entries(
    data_type: DataType,
    texts: &[String],
    reading: impl Into<Reading>,
    text: TextKeys,
) -> BTreeSet<Vec<u8>> {
    held_value_keys(data_type, texts, reading.into(), text).entries(text)
}

fn held_value_keys(
    data_type: DataType,
    texts: &[String],
    reading: Reading,
    text: TextKeys,
) -> Held {
    let filled: Vec<&String> = texts.iter().filter(|t| !t.is_empty()).collect();
    let empty = String::new();
    let values = if filled.is_empty() {
        vec![&empty]
    } else {
        filled
    };
    let mut held = Held::default();
    // A repetition with a character the form does not key leaves the
    // record without keys, not with the others' (`TextKeys::keys`).
    if data_type == DataType::Text && !values.iter().all(|value| text.keys(value)) {
        return held;
    }
    for value in values {
        for key in whole_value_keys(data_type, value, reading, text) {
            held.add(key);
        }
    }
    held
}

/// A record's word-index keys for one field: every word of every
/// repetition (query-program.md 7.3), in the `text` form, each cut as the
/// index holds it (7.1).
pub fn word_keys(texts: &[String], text: TextKeys) -> BTreeSet<Vec<u8>> {
    held_word_keys(texts, text).keys
}

/// A record's entries in a field's word index, as a host stores them:
/// [`word_keys`] and, when one of them was cut,
/// [`om_collate::TOO_LONG_KEY`] (7.1).
pub fn word_entries(texts: &[String], text: TextKeys) -> BTreeSet<Vec<u8>> {
    held_word_keys(texts, text).entries(text)
}

fn held_word_keys(texts: &[String], text: TextKeys) -> Held {
    let mut held = Held::default();
    // As for value keys: none for a record with a keyless character.
    if !texts.iter().all(|value| text.keys(value)) {
        return held;
    }
    for word in texts.iter().flat_map(|value| om_collate::words(value)) {
        if let Some(key) = text.whole_key(word) {
            held.add(key);
        }
    }
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_values_are_keyed_per_line() {
        let order = DateOrder::MonthDayYear;
        assert_eq!(
            value_keys(DataType::Text, "", order, TextKeys::Collated),
            [EMPTY_TEXT_KEY]
        );
        assert_eq!(
            value_keys(DataType::Text, "Test", order, TextKeys::Collated),
            [om_collate::text_key("Test")]
        );
        assert_eq!(
            value_keys(DataType::Text, "a\rb", order, TextKeys::Collated).len(),
            2
        );
        assert_eq!(
            value_keys(DataType::Number, "", order, TextKeys::Collated),
            [EMPTY_TEXT_KEY]
        );
        // The six keys carrying the same record ID in Pro (7.1).
        assert_eq!(
            value_keys(
                DataType::Text,
                "LF1\nLF2\u{2028}LS3\u{2029}PS4\rTail\r\nEnd",
                order,
                TextKeys::Collated
            ),
            ["LF1", "LF2", "LS3", "PS4", "Tail", "End"].map(om_collate::text_key)
        );
        // query-program.md 7.1: a key's first 219 bytes, and `ff 80`.
        let english = TextKeys::Collated;
        let texts = |value: &str| [value.to_string()];
        let long = "x".repeat(300);
        let cut = om_collate::text_key(&"x".repeat(109));
        let too_long = om_collate::TOO_LONG_KEY.to_vec();
        let value = |v: &str| record_value_entries(DataType::Text, &texts(v), order, english);
        assert_eq!(value(&long), [cut.clone(), too_long.clone()].into());
        assert_eq!(
            record_value_keys(DataType::Text, &texts(&long), order, english),
            [cut.clone()].into()
        );
        assert_eq!(value(&"x".repeat(109)), [cut.clone()].into());
        assert_eq!(
            value(&format!("short\r{long}")),
            [om_collate::text_key("short"), cut.clone(), too_long.clone()].into()
        );
        assert_eq!(
            word_entries(&texts(&format!("a {long}")), english),
            [om_collate::text_key("a"), cut.clone(), too_long].into()
        );
        assert_eq!(value_keys(DataType::Text, &long, order, english), [cut]);
        // Unicode raw keeps 109 code units and is never flagged.
        let raw = TextKeys::Raw.key(&long).unwrap();
        assert_eq!(raw.len(), om_collate::INDEX_KEY_LIMIT);
        let raw_value = record_value_entries(DataType::Text, &texts(&long), order, TextKeys::Raw);
        assert_eq!(raw_value, [raw.clone()].into());
        assert_eq!(word_entries(&texts(&long), TextKeys::Raw), [raw].into());
        let padded = TextKeys::CollatedPadded.key(&long).unwrap();
        assert_eq!(padded.len(), om_collate::INDEX_KEY_LIMIT);
        // A number key keeps 200 digits (7.3).
        let fraction = format!("0.{}", "1".repeat(500));
        assert_eq!(
            value_keys(DataType::Number, &fraction, order, english)[0].len(),
            2 + 100
        );
        // A Japanese value with a character the form does not key (a kanji
        // outside JIS X 0208 level 1) has no keys at all: not the empty
        // value's, nor its other lines' or repetitions' (#299).
        let japanese = TextKeys::Japanese;
        let japanese_value = |values: &[&str]| {
            let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
            (
                record_value_entries(DataType::Text, &values, order, japanese),
                word_entries(&values, japanese),
            )
        };
        let none = (BTreeSet::new(), BTreeSet::new());
        assert_eq!(japanese_value(&["\u{f900}"]), none);
        assert_eq!(japanese_value(&["中\r\u{f900}"]), none);
        assert_eq!(japanese_value(&["中", "\u{f900}"]), none);
        assert!(!japanese.keys("中\u{f900}") && japanese.keys("中"));
        let key = om_collate::japanese_key("中").unwrap();
        assert_eq!(
            japanese_value(&["中"]),
            ([key.clone()].into(), [key].into())
        );
    }

    #[test]
    fn typed_keys_keep_the_order_of_their_values() {
        // Byte order is value order (7.3), empty values first and values
        // FileMaker cannot read last.
        let number = |n: &str| typed_value_keys(DataType::Number, n, DateOrder::MonthDayYear);
        let ordered = [
            "", "-100", "-25", "-2.51", "-2.5", "-2", "-1.25", "-1.2", "-0.5", "-0.05", "0",
            "0.05", "0.5", "1", "2", "2.5", "2.51", "3", "10", "10.5", "25", "100", "N/A",
        ];
        let keys: Vec<Vec<u8>> = ordered.iter().map(|n| number(n).remove(0)).collect();
        for (pair, numbers) in keys.windows(2).zip(ordered.windows(2)) {
            assert!(pair[0] < pair[1], "{:?} < {:?}", numbers[0], numbers[1]);
        }
        // Digits among other text are read as FileMaker reads them.
        assert_eq!(number("abc12"), number("12"));
    }
}
