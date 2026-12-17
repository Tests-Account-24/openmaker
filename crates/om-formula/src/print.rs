//! The display printer: a formatted stream shown as FileMaker shows it
//! (`DBCalcScan::UnTokenizeToFunctor`, calc-encoding.md 4.2). Whitespace and
//! comments are verbatim, names come from the current catalogs, literals are
//! re-quoted, numbers re-formatted from their stored value.

use std::fmt::{self, Write};

use crate::catalog;
use crate::formatted::Token;
use crate::lex::{is_identifier_char, is_literal_escape_target, is_reserved_name, is_whitespace};
use crate::names::Names;
use crate::number::Number;
use crate::operand::Field;
use crate::parse::Context;

/// What FileMaker shows for a field, table occurrence or function the file
/// no longer has.
pub const FIELD_MISSING: &str = "<Field Missing>";
pub const TABLE_MISSING: &str = "<Table Missing>";
pub const FUNCTION_MISSING: &str = "<Function Missing>";

/// Show a formatted stream as text, with the names of `ctx.names` and the
/// file's decimal separator.
pub fn print(tokens: &[Token], ctx: &Context<'_>) -> String {
    let mut out = String::new();
    // Writing to a String does not fail.
    let _ = print_into(tokens, ctx, &mut out);
    out
}

/// [`print`], written into `out` a piece at a time, so a caller can bound
/// what it keeps of a text that a few tokens expand into (a long name
/// repeated many times). An error from `out` stops the printing.
pub fn print_into(tokens: &[Token], ctx: &Context<'_>, out: &mut dyn Write) -> fmt::Result {
    let names = ctx.names;
    for token in tokens {
        match token {
            Token::Separator => out.write_char(';')?,
            Token::LeftParen => out.write_char('(')?,
            Token::RightParen => out.write_char(')')?,
            Token::LeftBracket => out.write_char('[')?,
            Token::RightBracket => out.write_char(']')?,
            Token::Whitespace(t) => out.write_str(&t.value)?,
            Token::BlockComment(t) => {
                out.write_str("/*")?;
                out.write_str(&t.value)?;
                out.write_str("*/")?;
            }
            Token::LineComment(t) => {
                out.write_str("//")?;
                out.write_str(&t.value)?;
            }
            Token::Number(n, format) => match n {
                Number::Decimal(d) if ctx.decimal_comma => {
                    out.write_str(&d.display(*format).replace('.', ","))?
                }
                Number::Decimal(d) => out.write_str(&d.display(*format))?,
                Number::NotANumber => out.write_char('?')?,
                Number::Empty => {}
            },
            Token::Text(t) => literal(&t.value, out)?,
            Token::Field(f) => field(f, names, out)?,
            Token::Symbol(s) => name_or(Some(&s.name.value), "", out)?,
            Token::Variable(name) => out.write_str(name)?,
            Token::GetSelector(sel) => {
                out.write_str(catalog::get_selector_name(*sel).unwrap_or(FUNCTION_MISSING))?
            }
            Token::CustomFunction(key) => {
                let name = key
                    .id()
                    .and_then(|id| names.custom_function(id))
                    .map(|f| f.name);
                catalog_name(name, FUNCTION_MISSING, out)?;
            }
            Token::PluginFunction(id) => {
                let name = catalog::builtin(*id)
                    .map(|b| b.name)
                    .or_else(|| names.plugin_function(*id).map(|f| f.name));
                catalog_name(name, FUNCTION_MISSING, out)?;
            }
            Token::Op(op) => out.write_str(op.name().unwrap_or(FUNCTION_MISSING))?,
        }
    }
    Ok(())
}

/// Quote a text value for display (calc-encoding.md 4.2). Double an
/// ASCII backslash only where it would escape the next character or
/// the closing quote. Always escape a full-width backslash so the
/// scanner keeps its width. A return prints as ¶ and U+E004 as a
/// typed return (5.6).
fn literal(value: &str, out: &mut dyn Write) -> fmt::Result {
    out.write_char('"')?;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let escapes = chars
                    .peek()
                    .is_none_or(|&n| n == '\r' || is_literal_escape_target(n));
                out.write_str(if escapes { "\\\\" } else { "\\" })?;
            }
            '\r' => out.write_char('¶')?,
            c if is_literal_escape_target(c) => {
                out.write_char('\\')?;
                out.write_char(c)?;
            }
            '\u{E004}' => out.write_char('\r')?,
            c => out.write_char(c)?,
        }
    }
    out.write_char('"')
}

fn field(f: &Field, names: &dyn Names, out: &mut dyn Write) -> fmt::Result {
    let occurrence = f.occurrence.id();
    if f.flags & Field::TABLE_PRESENT != 0 {
        let name = occurrence.and_then(|o| names.occurrence_name(o));
        catalog_name(name, TABLE_MISSING, out)?;
        out.write_str("::")?;
    }
    let name = occurrence
        .zip(f.field.id())
        .and_then(|(o, id)| names.field_name(o, id));
    catalog_name(name, FIELD_MISSING, out)
}

/// The current name of a field, occurrence or function the formula refers
/// to by id, or `missing`. `${...}` ends at the first `}`, so a name
/// holding one cannot be written to read back as itself: it shows as
/// missing, a text that does not compile, rather than as one that would
/// compile to another reference (OpenMaker's choice; no text names it in
/// FileMaker either, calc-encoding.md 6.1).
fn catalog_name(name: Option<&str>, missing: &str, out: &mut dyn Write) -> fmt::Result {
    name_or(name.filter(|name| !name.contains('}')), missing, out)
}

fn name_or(name: Option<&str>, missing: &str, out: &mut dyn Write) -> fmt::Result {
    match name {
        Some(name) if needs_quotes(name) => {
            out.write_str("${")?;
            out.write_str(name)?;
            out.write_char('}')
        }
        Some(name) => out.write_str(name),
        None => out.write_str(missing),
    }
}

/// Whether a name must be written `${name}` to be read back as one name
/// (`DBCalcScan::QuoteName`): it is empty, holds a delimiter, or would
/// scan as something else (see `lex::is_reserved_name`).
pub(crate) fn needs_quotes(name: &str) -> bool {
    name.is_empty()
        || name
            .chars()
            .any(|c| !is_whitespace(c) && !is_identifier_char(c))
        || is_reserved_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::{NameTable, NoNames};
    use crate::{Opcode, Text};

    #[test]
    fn literals_escape_quotes_backslashes_and_pilcrows() {
        let mut out = String::new();
        literal("a\"b\\c\rd¶e\u{E004}f„", &mut out).unwrap();
        assert_eq!(out, "\"a\\\"b\\c¶d\\¶e\rf\\„\"");
        // FileMaker doubles a backslash only where it would escape.
        let shown = |v: &str| {
            let mut out = String::new();
            literal(v, &mut out).unwrap();
            out
        };
        assert_eq!(shown("\\\\server\\share"), "\"\\\\\\server\\share\"");
        assert_eq!(shown("\\;"), "\"\\;\"");
        assert_eq!(shown("a\\"), "\"a\\\\\"");
        assert_eq!(shown("\\\r"), "\"\\\\¶\"");

        // A full-width backslash can escape the closing quote, and a
        // preceding ASCII backslash can escape the full-width one.
        let ctx = Context::new(&NoNames);
        for source in [r#""\\\＼""#, r#""\＼path""#] {
            let compiled = crate::compile(source, &ctx).unwrap();
            let printed = print(&compiled.tokens, &ctx);
            assert_eq!(
                crate::compile(&printed, &ctx).unwrap(),
                compiled,
                "{source}"
            );
        }
    }

    #[test]
    fn fields_print_with_their_occurrence_when_qualified() {
        let mut names = NameTable::default();
        names.add_occurrence(0xd00002, "Contacts", 0x8002);
        names.add_field(0x8002, 2, "Last Name");
        let tokens = [
            Token::Op(Opcode(0x4e)),
            Token::Whitespace(Text::plain(" ")),
            Token::LeftParen,
            Token::Field(Field::new(0xd00002, 2, true)),
            Token::RightParen,
            Token::Op(Opcode::EQUAL),
            Token::Field(Field::new(0xd00002, 2, false)),
            Token::Op(Opcode::AND),
            Token::Field(Field::new(0xd00002, 9, false)),
        ];
        assert_eq!(
            print(&tokens, &Context::new(&names)),
            "IsEmpty (Contacts::Last Name)=Last Nameand<Field Missing>"
        );
        assert_eq!(
            print(&tokens[3..4], &Context::new(&NoNames)),
            "<Table Missing>::<Field Missing>"
        );
    }
}
