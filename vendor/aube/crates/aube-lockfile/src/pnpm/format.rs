//! The YAML writer for `pnpm-lock.yaml` and `nub.lock`.
//!
//! pnpm dumps its lockfile with a fork of js-yaml (`@zkochan/js-yaml`), and a
//! lockfile is only stable across tools if both write the same bytes. This is
//! that dumper's layout and quoting, over a value tree. Two properties matter:
//! the bytes match pnpm's, and every value reads back as itself.
//!
//! Quoting depends on where a scalar lands: `>=8, <10` is a plain scalar in a
//! block map and two entries inside `{…}`. So each scalar is quoted as it is
//! written, knowing its place. Never restyle YAML that is already text.

use serde::Serialize;
use yaml_serde::{Mapping, Value};

/// js-yaml writes a mapping key longer than this in the explicit `? key` form,
/// since a YAML reader may refuse a longer implicit key.
const MAX_IMPLICIT_KEY: usize = 1024;

/// Render a lockfile document the way pnpm does.
pub(super) fn to_pnpm_yaml<T: Serialize>(document: &T) -> Result<String, yaml_serde::Error> {
    let mut out = String::new();
    match aube_manifest::to_yaml_value(document)? {
        Value::Mapping(map) if !map.is_empty() => write_block_map(&mut out, &map, 0, true, true),
        other => write_flow(&mut out, &other),
    }
    out.push('\n');
    Ok(out)
}

/// Where a scalar is written. This decides what it may contain unquoted, and
/// whether it can span lines.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// A key in a block map.
    Key,
    /// A value in a block map or block sequence, at this nesting level.
    Block(usize),
    /// Anything inside `{…}` or `[…]`.
    Flow,
}

/// Whether pnpm keeps the collection under `key` on one line. It goes by the
/// key name at any depth, so a dependency named `os` is written in flow form.
fn is_flow_key(key: Option<&str>, value: &Value) -> bool {
    match key {
        Some("cpu" | "engines" | "libc" | "os") => true,
        Some("resolution") => !matches!(
            value.get("type").and_then(Value::as_str),
            Some("binary" | "variations")
        ),
        _ => false,
    }
}

fn new_line(out: &mut String, level: usize) {
    out.push('\n');
    out.extend(std::iter::repeat_n("  ", level));
}

/// Write the entries of a non-empty map. `inline_first` puts the first entry
/// on the current line, after a `- ` or `: `. `spaced` puts a blank line above
/// each entry.
fn write_block_map(
    out: &mut String,
    map: &Mapping,
    level: usize,
    mut inline_first: bool,
    spaced: bool,
) {
    for (key, value) in map {
        if !std::mem::take(&mut inline_first) {
            if spaced {
                out.push('\n');
            }
            new_line(out, level);
        }
        let key = key_text(key);
        let explicit = write_key(out, &key, Place::Key);
        if explicit {
            new_line(out, level);
        }
        out.push(':');
        write_block_value(out, value, level + 1, Some(&key), explicit);
    }
}

/// Write what follows a `:` or `-`: a space and an inline value, or a nested
/// block on the lines below. `compact` starts that block on this line instead.
fn write_block_value(
    out: &mut String,
    value: &Value,
    level: usize,
    key: Option<&str>,
    compact: bool,
) {
    match value {
        Value::Mapping(map) if !map.is_empty() && !is_flow_key(key, value) => {
            if compact {
                out.push(' ');
            }
            let spaced = matches!(key, Some("importers" | "packages" | "snapshots"));
            write_block_map(out, map, level, compact, spaced);
        }
        Value::Sequence(items) if !items.is_empty() && !is_flow_key(key, value) => {
            if compact {
                out.push(' ');
            }
            for (index, item) in items.iter().enumerate() {
                if index > 0 || !compact {
                    new_line(out, level);
                }
                out.push('-');
                write_block_value(out, item, level + 1, None, true);
            }
        }
        Value::Mapping(_) | Value::Sequence(_) => {
            out.push(' ');
            write_flow(out, value);
        }
        scalar => {
            out.push(' ');
            write_scalar(out, scalar, Place::Block(level));
        }
    }
}

fn write_flow(out: &mut String, value: &Value) {
    match value {
        Value::Mapping(map) => {
            out.push('{');
            for (index, (key, value)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_key(out, &key_text(key), Place::Flow);
                out.push_str(": ");
                write_flow(out, value);
            }
            out.push('}');
        }
        Value::Sequence(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_flow(out, item);
            }
            out.push(']');
        }
        scalar => write_scalar(out, scalar, Place::Flow),
    }
}

/// A key as text. JavaScript object keys are always strings, so pnpm writes a
/// key that reads as a number or a boolean quoted.
fn key_text(key: &Value) -> String {
    match key {
        Value::String(text) => text.clone(),
        other => {
            let mut text = String::new();
            write_scalar(&mut text, other, Place::Key);
            text
        }
    }
}

/// Write a key, and say whether it needed the explicit `? ` form.
fn write_key(out: &mut String, key: &str, place: Place) -> bool {
    let start = out.len();
    write_string(out, key, place);
    let explicit = out[start..].encode_utf16().count() > MAX_IMPLICIT_KEY;
    if explicit {
        out.insert_str(start, "? ");
    }
    explicit
}

fn write_scalar(out: &mut String, value: &Value, place: Place) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_string(out, text, place),
        Value::Tagged(tagged) => write_flow(out, &tagged.value),
        Value::Mapping(_) | Value::Sequence(_) => write_flow(out, value),
    }
}

fn write_string(out: &mut String, text: &str, place: Place) {
    let multiline = text.contains('\n');
    let printable = text.chars().all(|c| c == '\n' || is_printable(c));
    match place {
        _ if text.is_empty() => out.push_str("''"),
        // pnpm writes a string ending in a blank line as a `|+` block, which
        // takes in the blank line it puts between entries and so reads back
        // longer. That string is quoted here instead.
        Place::Block(level) if printable && multiline && !ends_in_blank_line(text) => {
            write_literal(out, text, level)
        }
        _ if !printable || multiline => write_double_quoted(out, text),
        _ if is_plain(text, place) => out.push_str(text),
        _ => {
            out.push('\'');
            out.push_str(&text.replace('\'', "''"));
            out.push('\'');
        }
    }
}

fn ends_in_blank_line(text: &str) -> bool {
    text.strip_suffix('\n')
        .is_some_and(|body| body.is_empty() || body.ends_with('\n'))
}

/// Write a `|` block scalar. `-` says the text has no final newline, and an
/// indented first line needs the indentation width spelled out.
fn write_literal(out: &mut String, text: &str, level: usize) {
    out.push('|');
    if text.trim_start_matches('\n').starts_with(' ') {
        out.push('2');
    }
    let body = text.strip_suffix('\n').unwrap_or_else(|| {
        out.push('-');
        text
    });
    for line in body.split('\n') {
        new_line(out, if line.is_empty() { 0 } else { level });
        out.push_str(line);
    }
}

fn write_double_quoted(out: &mut String, text: &str) {
    use std::fmt::Write;
    out.push('"');
    for c in text.chars() {
        let escape = match c {
            '\0' => "\\0",
            '\x07' => "\\a",
            '\x08' => "\\b",
            '\t' => "\\t",
            '\n' => "\\n",
            '\x0B' => "\\v",
            '\x0C' => "\\f",
            '\r' => "\\r",
            '\x1B' => "\\e",
            '"' => "\\\"",
            '\\' => "\\\\",
            '\u{85}' => "\\N",
            '\u{A0}' => "\\_",
            '\u{2028}' => "\\L",
            '\u{2029}' => "\\P",
            c if is_printable(c) => {
                out.push(c);
                continue;
            }
            c => {
                // Every unprintable character is below U+10000.
                let code = c as u32;
                let _ = match code {
                    0..=0xFF => write!(out, "\\x{code:02X}"),
                    _ => write!(out, "\\u{code:04X}"),
                };
                continue;
            }
        };
        out.push_str(escape);
    }
    out.push('"');
}

fn is_printable(c: char) -> bool {
    matches!(c,
        ' '..='~'
        | '\u{A1}'..='\u{2027}'
        | '\u{202A}'..='\u{D7FF}'
        | '\u{E000}'..='\u{FEFE}'
        | '\u{FF00}'..='\u{FFFD}'
        | '\u{10000}'..)
}

/// Whether one line of printable text reads back as itself without quotes.
fn is_plain(text: &str, place: Place) -> bool {
    const FLOW_INDICATORS: [char; 5] = [',', '[', ']', '{', '}'];
    const INDICATORS: &str = "-?:,[]{}#&*!|=>'\"%@` ";
    if text.starts_with(|c| INDICATORS.contains(c)) || text.ends_with([' ', ':']) {
        return false;
    }
    let flow = place == Place::Flow;
    let mut previous = ' ';
    for c in text.chars() {
        let ends_scalar = match c {
            '#' => previous == ' ',
            ' ' => previous == ':',
            // pnpm leaves `a:?` and `a:,` bare in here. Nub's reader refuses
            // the first, and pnpm's own the second.
            '?' => flow && previous == ':',
            c => flow && FLOW_INDICATORS.contains(&c),
        };
        if ends_scalar {
            return false;
        }
        previous = c;
    }
    !reads_as_other_type(text)
}

/// Whether js-yaml would read the plain scalar `text` as something other than
/// a string.
fn reads_as_other_type(text: &str) -> bool {
    matches!(
        text,
        "~" | "null"
            | "Null"
            | "NULL"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | "<<"
    ) || is_number(text)
        || is_timestamp(text)
}

/// js-yaml's `int` and `float` types. `_` is a digit separator.
fn is_number(text: &str) -> bool {
    fn after_digits(text: &str) -> &str {
        text.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_')
    }
    if text.ends_with('_') {
        return false;
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    for (prefix, radix) in [("0b", 2), ("0o", 8), ("0x", 16)] {
        if let Some(digits) = unsigned.strip_prefix(prefix) {
            return digits.contains(|c| c != '_')
                && digits.chars().all(|c| c == '_' || c.is_digit(radix));
        }
    }
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") || matches!(text, ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    let rest = if unsigned.starts_with(|c: char| c.is_ascii_digit()) {
        let rest = after_digits(unsigned);
        rest.strip_prefix('.').map_or(rest, after_digits)
    } else {
        // js-yaml reads `+.5` as text. Nub's reader takes it for a number.
        match unsigned.strip_prefix('.') {
            Some(digits) if after_digits(digits) != digits => after_digits(digits),
            _ => return false,
        }
    };
    let Some(exponent) = rest.strip_prefix(['e', 'E']) else {
        return rest.is_empty();
    };
    let exponent = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
    !exponent.is_empty() && exponent.bytes().all(|b| b.is_ascii_digit())
}

/// js-yaml's `timestamp` type: a full date, optionally with a time and a zone.
fn is_timestamp(text: &str) -> bool {
    /// Take `min..=max` digits off the front.
    fn digits<'a>(text: &mut &'a str, min: usize, max: usize) -> Option<&'a str> {
        let count = text
            .bytes()
            .take(max)
            .take_while(u8::is_ascii_digit)
            .count();
        let (taken, rest) = text.split_at(count);
        *text = rest;
        (count >= min).then_some(taken)
    }
    fn take(text: &mut &str, expected: &[char]) -> Option<()> {
        *text = text.strip_prefix(expected)?;
        Some(())
    }
    fn parse(mut text: &str) -> Option<()> {
        let text = &mut text;
        digits(text, 4, 4)?;
        take(text, &['-'])?;
        let month = digits(text, 1, 2)?;
        take(text, &['-'])?;
        let day = digits(text, 1, 2)?;
        if text.is_empty() {
            return (month.len() == 2 && day.len() == 2).then_some(());
        }
        if take(text, &['T', 't']).is_none() {
            take(text, &[' '])?;
            *text = text.trim_start_matches(' ');
        }
        digits(text, 1, 2)?;
        take(text, &[':'])?;
        digits(text, 2, 2)?;
        take(text, &[':'])?;
        digits(text, 2, 2)?;
        if take(text, &['.']).is_some() {
            digits(text, 0, usize::MAX)?;
        }
        let zone = &mut text.trim_start_matches(' ');
        if text.is_empty() || *zone == "Z" {
            return Some(());
        }
        take(zone, &['-', '+'])?;
        digits(zone, 1, 2)?;
        if !zone.is_empty() {
            take(zone, &[':'])?;
            digits(zone, 2, 2)?;
        }
        zone.is_empty().then_some(())
    }
    parse(text).is_some()
}

#[cfg(test)]
mod tests {
    use super::to_pnpm_yaml;
    use yaml_serde::{Mapping, Value};

    fn map(entries: impl IntoIterator<Item = (String, Value)>) -> Value {
        let entries = entries.into_iter().map(|(k, v)| (Value::String(k), v));
        Value::Mapping(Mapping::from_iter(entries))
    }

    /// The YAML half of this fixture is what pnpm's own writer produced for
    /// the JSON half. It holds each shape the layout depends on: flow keys at
    /// any depth, blank lines between entries, nested lists, long keys, and
    /// text that looks like YAML.
    #[test]
    fn lays_out_a_document_as_pnpm_does() {
        let document: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/pnpm-writer.json")).unwrap();
        let expected = include_str!("../../tests/fixtures/pnpm-writer.yaml").replace("\r\n", "\n");
        let written = to_pnpm_yaml(&document).unwrap();
        assert!(
            written == expected,
            "expected:\n{expected}\nwrote:\n{written}"
        );
        assert_eq!(yaml_serde::from_str::<Value>(&written).unwrap(), document);
    }

    /// Each row is a string, then what pnpm's own writer makes of it as a
    /// value in a block map, inside `{…}`, and as a key.
    #[test]
    fn quotes_what_pnpm_quotes() {
        #[rustfmt::skip]
        let rows = [
            ("^10.0.0,>=14.0.0", "^10.0.0,>=14.0.0", "'^10.0.0,>=14.0.0'", "^10.0.0,>=14.0.0"),
            ("a[b]{c}", "a[b]{c}", "'a[b]{c}'", "a[b]{c}"),
            ("[a]", "'[a]'", "'[a]'", "'[a]'"),
            (">=8", "'>=8'", "'>=8'", "'>=8'"),
            ("1.0.0", "1.0.0", "1.0.0", "1.0.0"),
            ("1.10", "'1.10'", "'1.10'", "'1.10'"),
            ("1_000", "'1_000'", "'1_000'", "'1_000'"),
            ("0x1F", "'0x1F'", "'0x1F'", "'0x1F'"),
            ("0o17", "'0o17'", "'0o17'", "'0o17'"),
            ("-1e+3", "'-1e+3'", "'-1e+3'", "'-1e+3'"),
            (".5", "'.5'", "'.5'", "'.5'"),
            (".e0", ".e0", ".e0", ".e0"),
            ("+.INF", "'+.INF'", "'+.INF'", "'+.INF'"),
            ("null", "'null'", "'null'", "'null'"),
            ("true", "'true'", "'true'", "'true'"),
            ("yes", "yes", "yes", "yes"),
            ("<<", "'<<'", "'<<'", "'<<'"),
            ("2020-01-01", "'2020-01-01'", "'2020-01-01'", "'2020-01-01'"),
            ("2020-1-1", "2020-1-1", "2020-1-1", "2020-1-1"),
            ("2020-1-1 1:00:00 +1", "'2020-1-1 1:00:00 +1'", "'2020-1-1 1:00:00 +1'", "'2020-1-1 1:00:00 +1'"),
            ("@a/b", "'@a/b'", "'@a/b'", "'@a/b'"),
            ("a#b", "a#b", "a#b", "a#b"),
            ("a #b", "'a #b'", "'a #b'", "'a #b'"),
            ("a:b", "a:b", "a:b", "a:b"),
            ("a: b", "'a: b'", "'a: b'", "'a: b'"),
            ("a:", "'a:'", "'a:'", "'a:'"),
            ("a ", "'a '", "'a '", "'a '"),
            ("'a'", "'''a'''", "'''a'''", "'''a'''"),
            ("a'b", "a'b", "a'b", "a'b"),
            ("é", "é", "é", "é"),
            ("\t\u{A0}", r#""\t\_""#, r#""\t\_""#, r#""\t\_""#),
            ("\u{FEFF}", r#""\uFEFF""#, r#""\uFEFF""#, r#""\uFEFF""#),
            ("a\nb", "|-\n  a\n  b", r#""a\nb""#, r#""a\nb""#),
            ("a\n\nb\n", "|\n  a\n\n  b", r#""a\n\nb\n""#, r#""a\n\nb\n""#),
            ("\n b", "|2-\n\n   b", r#""\n b""#, r#""\n b""#),
            ("", "''", "''", "''"),
        ];
        for (text, block, flow, key) in rows {
            let value = map([("v".to_string(), Value::String(text.to_string()))]);
            assert_eq!(to_pnpm_yaml(&value).unwrap(), format!("v: {block}\n"));
            assert_eq!(
                to_pnpm_yaml(&map([("engines".to_string(), value)])).unwrap(),
                format!("engines: {{v: {flow}}}\n")
            );
            assert_eq!(
                to_pnpm_yaml(&map([(text.to_string(), Value::Bool(true))])).unwrap(),
                format!("{key}: true\n")
            );
        }
    }

    /// Every string of up to three characters that YAML could misread, in
    /// every place a lockfile holds free text.
    #[test]
    fn every_short_string_reads_back_as_itself() {
        const PIECES: &[&str] = &[
            ",", " ", "}", "]", "{", "[", ":", "#", "'", "\"", "x", "1", "\n", "-", "?", "&", "*",
            "!", "|", ">", "%", "@", "`", "=", "~", ".", "+", "\\", "\t", "é",
        ];
        let mut texts = vec![String::new()];
        let mut start = 0;
        for _ in 0..3 {
            let end = texts.len();
            for index in start..end {
                for piece in PIECES {
                    texts.push(format!("{}{piece}", texts[index]));
                }
            }
            start = end;
        }
        for texts in texts.chunks(512) {
            let strings = || texts.iter().cloned().map(Value::String);
            let list = || Value::Sequence(strings().collect());
            let values = || {
                map(strings()
                    .enumerate()
                    .map(|(i, text)| (format!("k{i}"), text)))
            };
            let keys = || map(texts.iter().map(|text| (text.clone(), Value::Bool(true))));
            // `packages` puts a blank line after each value.
            let document = map([
                ("values".to_string(), values()),
                ("keys".to_string(), keys()),
                ("list".to_string(), list()),
                ("packages".to_string(), values()),
                ("engines".to_string(), values()),
                ("resolution".to_string(), keys()),
                ("os".to_string(), list()),
            ]);
            let written = to_pnpm_yaml(&document).unwrap();
            match yaml_serde::from_str::<Value>(&written) {
                Ok(read) => assert!(read == document, "read back differently:\n{written}"),
                Err(err) => panic!("{err} in:\n{written}"),
            }
        }
    }
}
