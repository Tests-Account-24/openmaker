//! The variables Insert from URL's cURL options name in place of a file
//! (`-d @$data`, `--data-urlencode q@$v[2]`, `-D $$headers`). Step 160
//! reads the ones the data names before the request and sets the ones the
//! response writes; `om-url` sends and writes them. Both split the options
//! and read a reference here, so a reference one side resolves is the one
//! the other looks up.
//!
//! A reference is read as a calculation reads it: a variable (`$v`, `$$g`,
//! `$my file`, whose name runs over the spaces between its words) with an
//! optional repetition that is a number (`$v[2]`). Anything else, a
//! calculated repetition (`$v[$i]`, `$v[-1]`) or text that is not a
//! variable, is not resolved, and the request is refused (3). Claris
//! documents `@$variable` as the variable's contents; whether FileMaker
//! takes a repetition or a name with spaces there is unmeasured.

use om_calc::eval::Repetition;
use om_formula::{Context, Expr, NoNames, Number, Opcode, FORMAT_FLOAT};

use super::steps::valid_variable_name;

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

/// The references the options' data may read, as written: in each word,
/// the text after its first `@` when it starts with `$` (`-d @$v[2]`,
/// `--data-urlencode q@$q`), in order, without repeats.
pub fn references(options: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in words(options) {
        if let Some((_, reference)) = word.split_once('@') {
            if reference.starts_with('$') && !out.iter().any(|r| r == reference) {
                out.push(reference.to_owned());
            }
        }
    }
    out
}

/// The variable and repetition a reference names, compiled as the
/// calculation `reference` would be; `None` for anything but a variable
/// FileMaker can name (`DBVarMap::ValidVariableName`) with no repetition
/// (the first) or a number one, truncated as a calculation truncates it.
pub fn variable(reference: &str) -> Option<(String, Repetition)> {
    let compiled = om_formula::compile(reference, &Context::new(&NoNames)).ok()?;
    let (name, repetition) = match compiled.expr {
        Expr::Variable(name) => (name, Repetition::from(1)),
        Expr::Call { op, mut args } if op == Opcode::GET_VAR_REP => {
            let (Some(Expr::Variable(name)), Some(Expr::Number(Number::Decimal(n))), None) =
                (args.pop(), args.pop(), args.pop())
            else {
                return None;
            };
            let n = om_calc::Number::from_literal(&n.display(FORMAT_FLOAT), '.').ok()?;
            (name, Repetition::from_number(&n)?)
        }
        _ => return None,
    };
    valid_variable_name(&name).then_some((name, repetition))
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
            ["$body", "$v[2]", "$my file"]
        );
        let read = |r: &str| variable(r).map(|(name, rep)| (name, rep.as_i64()));
        assert_eq!(read("$body"), Some(("$body".into(), Some(1))));
        assert_eq!(read("$$g[2]"), Some(("$$g".into(), Some(2))));
        assert_eq!(read("$my file"), Some(("$my file".into(), Some(1))));
        // A number repetition truncates, as in a calculation.
        assert_eq!(read("$v[ 2.9 ]"), Some(("$v".into(), Some(2))));
        assert_eq!(read("$v[0]"), Some(("$v".into(), Some(0))));
        for unresolved in [
            "$",
            "$$",
            "$$$x",
            "$v[$i]",
            "$v[-1]",
            "$v[x]",
            "$v[]",
            "$v[2",
            "$v[2]x",
            "${x}",
            "$a and $b",
            "$v + 1",
        ] {
            assert_eq!(read(unresolved), None, "{unresolved}");
        }
    }
}
