//! Number literals in their stored decimal form (`Draco::FixPt`,
//! calc-encoding.md 2.2; calc-values.md 2.1-2.2), the source literal parser
//! and the display text. Arithmetic belongs to `om-calc`.

use crate::codec::{Reader, Result};
use crate::error::DecodeErrorKind;

/// A stored number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Number {
    /// Tag 0: an empty number.
    Empty,
    /// Tag 1: `?` (`kNaNResult`).
    NotANumber,
    /// Tag 2.
    Decimal(Decimal),
}

/// A sign-magnitude decimal in base 10^9 words, as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decimal {
    pub negative: bool,
    /// Integer words, most significant first, each 0..=999,999,999.
    pub whole: Vec<u32>,
    /// Fraction words: digits 1-9, 10-18, ... after the point.
    pub fraction: Vec<u32>,
    /// Display precision (`mPrecision - mExtraPrecision`): 16 unless the
    /// literal was written with more fractional digits.
    pub precision: u16,
}

/// Guard digits FileMaker holds beyond the display precision.
const EXTRA_PRECISION: u16 = 2;

/// The most fractional digits a precision counts: `FixPt::SetPrecision`
/// clamps to 16..=800 (calc-values.md 2.1).
const MAX_PRECISION: u16 = 800;

/// The magnitudes (n in 10^n) of the nonzero literals FileMaker reads
/// (calc-values.md 2.1: 10^800 or more, or below 10^-799, is error 1218).
const LITERAL_MAGNITUDES: std::ops::Range<i64> = -799..800;

/// The display precision `FixPt::ReadAsPolish` takes from a stored one: its
/// absolute value as a signed 16-bit number, raised to at least 16 and
/// capped at 800 (calc-encoding.md 2.2).
fn read_precision(precision: u16) -> u16 {
    (precision as i16).unsigned_abs().clamp(16, MAX_PRECISION)
}

/// How many fraction words hold `precision` digits plus the guard digits,
/// as `FixPt::ReadAsPolish` reads them.
fn fraction_words(precision: u16) -> usize {
    usize::from((read_precision(precision) + EXTRA_PRECISION).div_ceil(9))
}

/// The format word of a number token in the formatted stream (4.1).
pub const FORMAT_FLOAT: u16 = 0x0020;
/// Written with an exponent.
pub const FORMAT_SCIENTIFIC: u16 = 0x0040;

impl Number {
    pub(crate) fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.u8()? {
            0 => Ok(Self::Empty),
            1 => Ok(Self::NotANumber),
            2 => {
                let count = r.u16()? as i16;
                let precision = r.u16()?;
                let whole = (0..count.unsigned_abs())
                    .map(|_| r.u32())
                    .collect::<Result<_>>()?;
                let fraction = (0..fraction_words(precision))
                    .map(|_| r.u32())
                    .collect::<Result<_>>()?;
                Ok(Self::Decimal(Decimal {
                    negative: count < 0,
                    whole,
                    fraction,
                    precision,
                }))
            }
            _ => Err(r.error(DecodeErrorKind::Malformed("number"))),
        }
    }

    pub(crate) fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Empty => out.push(0),
            Self::NotANumber => out.push(1),
            Self::Decimal(d) => {
                out.push(2);
                let count = d.whole.len() as i16;
                let count = if d.negative { -count } else { count };
                out.extend_from_slice(&count.to_be_bytes());
                out.extend_from_slice(&d.precision.to_be_bytes());
                for word in d.whole.iter().chain(&d.fraction) {
                    out.extend_from_slice(&word.to_be_bytes());
                }
            }
        }
    }
}

impl Decimal {
    /// Parse a source literal (`DBCalcScan::GetNumber`, 6.1): digits, an
    /// optional point and digits, an optional `E`, sign and digits. A
    /// literal holds exactly the digits written, with precision 16 or the
    /// number of fractional digits if more (calc-values.md 2.1). `None` when
    /// FileMaker cannot evaluate it (error 1218): no digits, a point with no
    /// digit after it, an exponent without digits, or a magnitude of 10^800
    /// or more, or below 10^-799. `None` too, OpenMaker's choice, for more
    /// than 800 fractional digits, counting the zeros an exponent moves in:
    /// no `FixPt` holds that precision (calc-encoding.md 2.2).
    pub fn parse_literal(text: &str) -> Option<Self> {
        let (mantissa, exponent) = match text.find(['e', 'E']) {
            Some(i) => (&text[..i], Some(&text[i + 1..])),
            None => (text, None),
        };
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((i, f)) => {
                if f.is_empty() {
                    return None;
                }
                (i, f)
            }
            None => (mantissa, ""),
        };
        let digits_ok = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if !digits_ok(int_part) || !digits_ok(frac_part) || int_part.len() + frac_part.len() == 0 {
            return None;
        }
        let exponent: i64 = match exponent {
            None => 0,
            Some(e) => {
                let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
                if digits.is_empty() || !digits_ok(digits) {
                    return None;
                }
                let value = digits.parse::<i64>().unwrap_or(i64::MAX / 2).min(100_000);
                if e.starts_with('-') {
                    -value
                } else {
                    value
                }
            }
        };
        // All digits, and the position of the point counted from their start.
        let all: Vec<u8> = int_part
            .bytes()
            .chain(frac_part.bytes())
            .map(|b| b - b'0')
            .collect();
        let point = int_part.len() as i64 + exponent;
        let first = all.iter().position(|&d| d != 0);
        if let Some(first) = first {
            // Magnitude 10^(point - first - 1).
            let magnitude = point - first as i64 - 1;
            if !LITERAL_MAGNITUDES.contains(&magnitude) {
                return None;
            }
        }
        // The fractional digits: those after the point, with the zeros an
        // exponent moves in before them.
        let precision = u16::try_from((all.len() as i64 - point).max(0))
            .ok()
            .filter(|&p| p <= MAX_PRECISION)?
            .max(16);
        let mut int_digits = Vec::new();
        let mut frac_digits = Vec::new();
        for (i, &d) in all.iter().enumerate() {
            if (i as i64) < point {
                int_digits.push(d);
            } else {
                frac_digits.push(d);
            }
        }
        // Zeros the exponent moves in on either side of the written digits.
        if point > all.len() as i64 {
            int_digits.extend(std::iter::repeat(0).take((point - all.len() as i64) as usize));
        }
        if point < 0 {
            let mut padded = vec![0; (-point) as usize];
            padded.extend(frac_digits);
            frac_digits = padded;
        }
        Some(Self::from_digits(&int_digits, &frac_digits, precision))
    }

    /// Build from decimal digits (most significant first).
    fn from_digits(int_digits: &[u8], frac_digits: &[u8], precision: u16) -> Self {
        let int_digits = {
            let lead = int_digits.iter().take_while(|&&d| d == 0).count();
            &int_digits[lead..]
        };
        let mut whole = Vec::new();
        let mut end = int_digits.len();
        while end > 0 {
            let start = end.saturating_sub(9);
            whole.push(
                int_digits[start..end]
                    .iter()
                    .fold(0, |acc, &d| acc * 10 + u32::from(d)),
            );
            end = start;
        }
        if whole.is_empty() {
            whole.push(0);
        }
        whole.reverse();
        let mut fraction = vec![0u32; fraction_words(precision)];
        for (i, &d) in frac_digits.iter().take(fraction.len() * 9).enumerate() {
            fraction[i / 9] += u32::from(d) * 10u32.pow(8 - (i % 9) as u32);
        }
        Self {
            negative: false,
            whole,
            fraction,
            precision,
        }
    }

    /// Integer digits without leading zeros (empty for zero) and fractional
    /// digits without trailing zeros.
    fn digits(&self) -> (String, String) {
        let mut int = String::new();
        for word in &self.whole {
            if !int.is_empty() {
                int.push_str(&format!("{word:09}"));
            } else if *word != 0 {
                int = word.to_string();
            }
        }
        let mut frac: String = self.fraction.iter().map(|w| format!("{w:09}")).collect();
        frac.truncate(frac.trim_end_matches('0').len());
        (int, frac)
    }

    /// The literal as FileMaker displays it in a formula
    /// (`FixPt::GetFormattedText` with the stored format word, 4.2): plain
    /// decimal without a leading zero before the point (`.5`), or with
    /// [`FORMAT_SCIENTIFIC`] one digit, the point, the other digits (`0` if
    /// none) and a signed exponent (`1.5E+20`), as calc-values.md 2.7
    /// describes number text.
    ///
    /// The text of a literal [`Decimal::parse_literal`] gives reads back as
    /// the same literal, its precision included: the parser gives precision
    /// 16, or the count of fractional digits written when that is more. So
    /// a precision above 16 keeps the trailing zeros it counts
    /// (`.0000000000000000000` for a zero of precision 19), and `.0` is left
    /// out where it would count one digit too many (`1E-16`). How FileMaker
    /// shows these is unmeasured (calc-encoding.md 4.2); where
    /// calc-values.md 2.7's text already reads back, it is that text.
    ///
    /// Stored bytes can hold what no literal gives. The precision shown is
    /// the one FileMaker's reader takes ([`read_precision`]): the plain
    /// form pads to at most 800 fraction digits, and the scientific form
    /// pads its precision only within the literal magnitudes, so the text
    /// stays as long as the stored digits plus at most 1,599 zeros. Such a
    /// token's text compiles to another token or fails to compile (1218),
    /// which a caller that compiles it back and compares refuses; Specify
    /// Calculation recompiles its text on OK, so it can change such a
    /// token's stored precision.
    pub fn display(&self, format: u16) -> String {
        let (int, frac) = self.digits();
        // Zero has no sign (calc-values.md 2.7).
        let zero = int.is_empty() && frac.is_empty();
        let sign = if self.negative && !zero { "-" } else { "" };
        let precision = usize::from(read_precision(self.precision));
        if format & FORMAT_SCIENTIFIC == 0 {
            let frac = if precision > 16 && frac.len() < precision {
                format!("{frac:0<precision$}")
            } else {
                frac
            };
            return match (int.is_empty(), frac.is_empty()) {
                (true, true) => "0".into(),
                (false, true) => format!("{sign}{int}"),
                _ => format!("{sign}{int}.{frac}"),
            };
        }
        let all = format!("{int}{frac}");
        let (lead, rest, exponent) = match all.find(|c| c != '0') {
            Some(first) => {
                let (lead, rest) = all[first..].trim_end_matches('0').split_at(1);
                (lead, rest, int.len() as i64 - first as i64 - 1)
            }
            // Zero, written `0.0E+0`, or `0.0E-(p-1)` for a precision p
            // above 16.
            None if precision > 16 => ("0", "", 1 - precision as i64),
            None => ("0", "", 0),
        };
        // `lead.restE±n` reads back with precision max(16, d - n), d the
        // number of digits in `rest`. Outside the literal magnitudes no
        // text reads back, and the zeros would grow with the exponent.
        let wanted = precision as i64 + exponent;
        let rest = if precision > 16
            && LITERAL_MAGNITUDES.contains(&exponent)
            && wanted >= rest.len() as i64
        {
            format!("{rest:0<width$}", width = wanted as usize)
        } else if rest.is_empty() && exponent > -16 {
            "0".into()
        } else {
            rest.into()
        };
        let exp_sign = if exponent < 0 { '-' } else { '+' };
        let exponent = exponent.unsigned_abs();
        if rest.is_empty() {
            format!("{sign}{lead}E{exp_sign}{exponent}")
        } else {
            format!("{sign}{lead}.{rest}E{exp_sign}{exponent}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(d: &Decimal) -> Vec<u8> {
        let mut out = Vec::new();
        Number::Decimal(d.clone()).write(&mut out);
        out
    }

    #[test]
    fn one_is_one_whole_word_and_two_fraction_words() {
        // calc-encoding.md 2.2: `1` = `02 0001 0010 00000001 00000000 00000000`.
        let one = Decimal::parse_literal("1").unwrap();
        let bytes = stored(&one);
        assert_eq!(bytes, [2, 0, 1, 0, 16, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut r = Reader::new(&bytes);
        assert_eq!(Number::read(&mut r).unwrap(), Number::Decimal(one));
        assert_eq!(Decimal::parse_literal("584").unwrap().whole, [0x248]);
    }

    #[test]
    fn literals_hold_the_digits_written() {
        let d = Decimal::parse_literal("1234567890.5").unwrap();
        assert_eq!(d.whole, [1, 234_567_890]);
        assert_eq!(d.fraction, [500_000_000, 0]);
        let d = Decimal::parse_literal("0.12345678901234567").unwrap();
        assert_eq!((d.precision, d.fraction.len()), (17, 3));
        let d = Decimal::parse_literal("1.5E3").unwrap();
        assert_eq!(d.whole, [1500]);
        let d = Decimal::parse_literal("25E-2").unwrap();
        assert_eq!(d.fraction[0], 250_000_000);
    }

    #[test]
    fn invalid_literals_are_rejected() {
        for text in ["5.", "1e800", "1e-800", "1E", "1E+", "."] {
            assert_eq!(Decimal::parse_literal(text), None, "{text}");
        }
        assert!(Decimal::parse_literal("1e799").is_some());
        // More than 800 fractional digits, the exponent's zeros included, is
        // a precision no FixPt holds; 65,536 once wrapped to precision 16.
        let zeros = |n| format!("0.{}", "0".repeat(n));
        assert_eq!(Decimal::parse_literal(&zeros(800)).unwrap().precision, 800);
        assert_eq!(Decimal::parse_literal("15E-800").unwrap().precision, 800);
        assert_eq!(Decimal::parse_literal(&zeros(801)), None);
        assert_eq!(Decimal::parse_literal("155E-801"), None);
        let ones = format!("0.{}", "1".repeat(65_536));
        assert_eq!(Decimal::parse_literal(&ones), None);
        assert_eq!(Decimal::parse_literal("0E-801"), None);
    }

    /// Stored precisions and exponents beyond what a literal gives print
    /// without panicking, at the precision FileMaker's reader takes and
    /// without zeros past the literal limits (AGENTS.md rule 6).
    #[test]
    fn stored_numbers_beyond_the_literal_limits_print_bounded() {
        // `10.` with 65,535 zeros and `E0`, as the parser compiled it before
        // it refused more than 800 fractional digits: 65,535 reads as -1, so
        // precision 16 with two fraction words.
        let bytes = [2, 0, 1, 0xff, 0xff, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0];
        let Number::Decimal(ten) = Number::read(&mut Reader::new(&bytes)).unwrap() else {
            panic!("a decimal");
        };
        assert_eq!(ten.display(FORMAT_SCIENTIFIC), "1.0E+1");
        let zero = Decimal {
            whole: vec![0],
            ..ten.clone()
        };
        assert_eq!(zero.display(FORMAT_FLOAT), "0");
        // Precision 1,000 shows as 800, the most a FixPt holds.
        let precise = Decimal {
            precision: 1000,
            fraction: vec![0; 90],
            ..zero
        };
        assert_eq!(precise.display(FORMAT_FLOAT).len(), 801);
        assert_eq!(precise.display(FORMAT_SCIENTIFIC), "0.0E-799");
        // 10^71,991 at precision 17: no zeros for the exponent.
        let mut whole = vec![0; 8000];
        whole[0] = 1;
        let huge = Decimal {
            whole,
            precision: 17,
            fraction: vec![0; 3],
            ..ten
        };
        assert_eq!(huge.display(FORMAT_SCIENTIFIC), "1.0E+71991");
    }

    #[test]
    fn display_matches_number_text() {
        let show = |t: &str, f| Decimal::parse_literal(t).unwrap().display(f);
        assert_eq!(show("0.5", FORMAT_FLOAT), ".5");
        assert_eq!(show("10", FORMAT_FLOAT), "10");
        assert_eq!(show("1000000000", FORMAT_FLOAT), "1000000000");
        assert_eq!(show("0", FORMAT_FLOAT), "0");
        assert_eq!(show("1E20", FORMAT_SCIENTIFIC), "1.0E+20");
        assert_eq!(show("1.5e-3", FORMAT_SCIENTIFIC), "1.5E-3");
    }
}
