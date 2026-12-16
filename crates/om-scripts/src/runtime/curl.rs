//! The variables Insert from URL's cURL options name in place of a file
//! (`-d @$data`, `--data-urlencode q@$v[2]`, `-D $$headers`). Step 160
//! reads the ones the data names before the request and sets the ones the
//! response writes; `om-url` sends and writes them. Both split the options
//! and read a reference here, so a reference one side resolves is the one
//! the other looks up.
//!
//! A reference is a variable's name as written (`$v`, `$$g`, `$my file`,
//! `$request and response`), or a name and a number repetition
//! (`$v[2]`, `$v[ 2.9 ]`, truncated as a calculation truncates it). It is
//! matched by that shape alone, never evaluated: anything else, a
//! calculated repetition (`$v[$i]`, `$v[-1]`), a comment (`$v//x`) or text
//! that is no variable, is not resolved, and the request is refused (3).
//! Claris documents `@$variable` as the variable's contents; whether
//! FileMaker takes a repetition or a name with spaces there is unmeasured.

use om_calc::eval::Repetition;
use om_calc::Value;

use super::steps::valid_variable_name;

/// The most bytes the variables a request's data reads may add to it, as
/// many as om-url takes of a response body. Past it the request is refused
/// (3): by step 160 before it copies any value, by om-url as it builds the
/// data. OpenMaker's bound; FileMaker's is unmeasured.
pub const MAX_DATA: usize = 256 * 1024 * 1024;

/// The options that take the next word as their value. om-url reads only
/// these and options without one; any other is ignored.
const WITH_VALUE: &[&str] = &[
    "-X",
    "--request",
    "-H",
    "--header",
    "-d",
    "--data",
    "--data-ascii",
    "--data-binary",
    "--data-raw",
    "--data-urlencode",
    "-u",
    "--user",
    "-D",
    "--dump-header",
    "-A",
    "--user-agent",
    "-e",
    "--referer",
    "-m",
    "--max-time",
    "--connect-timeout",
];

/// Split cURL options as a shell would: whitespace separates, `"..."` and
/// `'...'` quote, a backslash escapes the next character.
pub fn words(options: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = options.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', q) if q != Some('\'') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    started = true;
                }
            }
            (c, Some(q)) if c == q => quote = None,
            (c, Some(_)) => current.push(c),
            ('"' | '\'', None) => {
                quote = Some(c);
                started = true;
            }
            (c, None) if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (c, None) => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(current);
    }
    out
}

/// The options as (option, value): one that takes a value takes the next
/// word (`--opt=value` is not cURL syntax), others an empty one.
pub fn arguments(options: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut words = words(options).into_iter();
    while let Some(option) = words.next() {
        let value = if WITH_VALUE.contains(&option.as_str()) {
            words.next().unwrap_or_default()
        } else {
            String::new()
        };
        out.push((option, value));
    }
    out
}

/// What a data option's value reads in place of a file, as (`name`, the
/// text after `@`): `-d @$v` reads `$v` (`-d @file` is literal data), and
/// `--data-urlencode name@source` reads a variable or a file unless an `=`
/// comes first (`name=a@b` is literal). `None` for literal data and other
/// options (`--data-raw` never reads).
pub fn data_source<'a>(option: &str, value: &'a str) -> Option<(&'a str, &'a str)> {
    match option {
        "-d" | "--data" | "--data-ascii" | "--data-binary" => value
            .strip_prefix('@')
            .filter(|source| source.starts_with('$'))
            .map(|source| ("", source)),
        "--data-urlencode" => match value.split_once('=') {
            Some((name, _)) if !name.contains('@') => None,
            _ => value.split_once('@'),
        },
        _ => None,
    }
}

/// Each variable reference (`$...`) the options' data reads, in order,
/// repeats included.
pub fn references(options: &str) -> Vec<String> {
    arguments(options)
        .iter()
        .filter_map(|(option, value)| data_source(option, value))
        .map(|(_, source)| source)
        .filter(|source| source.starts_with('$'))
        .map(str::to_owned)
        .collect()
}

/// The variable and repetition a reference names; `None` for anything
/// else. A name FileMaker can name (`DBVarMap::ValidVariableName`) is
/// taken whole first, so `$request and response` and `$h［2］` (full-width
/// brackets) are names. Otherwise only `name[number]` is read, spaces
/// allowed before `[` and around the number, which is digits with an
/// optional decimal part.
pub fn variable(reference: &str) -> Option<(String, Repetition)> {
    if valid_variable_name(reference) {
        return Some((reference.to_owned(), Repetition::from(1)));
    }
    let (name, index) = reference.strip_suffix(']')?.split_once('[')?;
    let (name, index) = (name.trim_end(), index.trim());
    let (whole, fraction) = index.split_once('.').unwrap_or((index, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let number = digits(whole) && digits(fraction) && !(whole.is_empty() && fraction.is_empty());
    if !valid_variable_name(name) || !number {
        return None;
    }
    let n = om_calc::Number::from_literal(index, '.').ok()?;
    Some((name.to_owned(), Repetition::from_number(&n)?))
}

/// The key a data reference's value is sent under: the variable's name
/// case-folded, as variables are keyed, and its repetition, so `$V` and
/// `$v[1]` share one value.
pub fn key(reference: &str) -> Option<(String, Repetition)> {
    variable(reference).map(|(name, repetition)| (name.to_lowercase(), repetition))
}

/// The bytes a value's text takes, which bounds what sending it adds
/// ([`MAX_DATA`]): a number, date or time adds a few, counted when sent.
pub fn data_size(value: &Value) -> usize {
    match value {
        Value::Text(text)
        | Value::InvalidDate(text)
        | Value::NumberText(_, text)
        | Value::DateText(_, text)
        | Value::TimeText(_, text)
        | Value::TimestampText(_, text) => text.as_str().len(),
        Value::Container(container) => {
            container.text.as_str().len() + container.retained_data_size()
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_name_variables_and_repetitions() {
        assert_eq!(
            words(r#"-d "say \"hi\"" -d 'a\b'"#),
            ["-d", "say \"hi\"", "-d", "a\\b"]
        );
        assert_eq!(
            references(
                r#"-d @$body -D $$h --data-urlencode q@$v[2] -d "@$my file" -d $x -d a=b -d @$body"#
            ),
            ["$body", "$v[2]", "$my file", "$body"]
        );
        // Literal data and other options' values read nothing.
        assert!(references(
            "--data-raw @$v -H @$v -D @$v --data-urlencode n=a@$v -d @file --data-urlencode n@file"
        )
        .is_empty());
        let read = |r: &str| variable(r).map(|(name, rep)| (name, rep.as_i64()));
        assert_eq!(read("$body"), Some(("$body".into(), Some(1))));
        assert_eq!(read("$$g[2]"), Some(("$$g".into(), Some(2))));
        assert_eq!(read("$my file"), Some(("$my file".into(), Some(1))));
        // A name is taken whole first: a keyword and full-width brackets
        // are part of it.
        for name in ["$request and response", "$h［2］"] {
            assert_eq!(read(name), Some((name.into(), Some(1))));
        }
        // A number repetition truncates, as in a calculation.
        assert_eq!(read("$v [ 2.9 ]"), Some(("$v".into(), Some(2))));
        assert_eq!(read("$v[.5]"), Some(("$v".into(), Some(0))));
        for unresolved in [
            "$",
            "$$",
            "$$$x",
            "$v[$i]",
            "$v[-1]",
            "$v[x]",
            "$v[]",
            "$v[.]",
            "$v[2",
            "$v[2]x",
            "$v[[2]]",
            "$v[1e2]",
            "${x}",
            "$a and $b",
            "$v + 1",
            "$body//extra",
            "$v[2]//x",
            "$v[2/*x*/]",
            "$v/*x*/[2]",
        ] {
            assert_eq!(read(unresolved), None, "{unresolved}");
        }
    }
}
