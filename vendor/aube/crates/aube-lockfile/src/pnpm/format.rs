//! pnpm writes `pnpm-lock.yaml` with `dump` from its js-yaml fork
//! (`@zkochan/js-yaml`), passing `blankLines: true, lineWidth: -1,
//! noCompatMode: true, noRefs: true, sortKeys: false`, or with a later writer
//! that keeps that layout ([`PnpmYamlWriter`]). This is that dumper, for the
//! values a lockfile holds: every scalar is quoted, and every map and list
//! flowed or blocked, by the rules pnpm's own output follows, so no field
//! needs its own formatting rule. Key order is the serializer's.
//!
//! Where pnpm's output would not read back as written, this departs from it:
//!
//! - A scalar nested in a flow collection stays on one line, double-quoted if
//!   it holds a line feed, as pnpm's later writers keep it. The fork writes a
//!   multi-line one there as a block scalar, which no YAML reader accepts
//!   inside `{}` or `[]`, pnpm's included.
//! - Three shapes pnpm leaves bare are quoted, so Nub reads its own file back
//!   unchanged, and pnpm reads the quoted form the same: a signed float with a
//!   leading dot (`+.5`), plain to the fork and js-yaml 4 and a number to Nub's
//!   reader; a `:` followed by one of `,[]{}?` inside `{}` or `[]`, which Nub's
//!   reader or pnpm's refuses; and a multi-line string ending in a blank line,
//!   whose `|+` block takes in the blank line pnpm writes after an entry and
//!   reads back longer under pnpm's reader too.

use aube_util::PnpmYamlWriter;
use yaml_serde::{Mapping, Number, Value};

/// `value` as `writer` writes it.
pub(super) fn to_pnpm_yaml<T: serde::Serialize>(
    value: &T,
    writer: PnpmYamlWriter,
) -> Result<String, yaml_serde::Error> {
    let value = aube_manifest::to_yaml_value(value)?;
    Ok(format!(
        "{}\n",
        Dumper(writer).node(0, &value, Context::root())
    ))
}

/// The dumper, reading numbers as one writer does.
#[derive(Clone, Copy)]
struct Dumper(PnpmYamlWriter);

/// The fork flows these keys' maps and lists on one line, and a `resolution`
/// map unless it is a runtime's `binary` or `variations`.
const SINGLE_LINE_KEYS: [&str; 4] = ["cpu", "engines", "os", "libc"];

/// js-yaml's `writeNode` arguments.
#[derive(Clone, Copy)]
struct Context<'a> {
    /// Block style allowed (`flowLevel` is unset, so only a flow parent stops
    /// it). A scalar that is not in a block stays on one line.
    block: bool,
    /// The node starts on its parent's line (`- key: …`).
    compact: bool,
    /// The key this node is the value of.
    key: Option<&'a str>,
}

impl<'a> Context<'a> {
    fn root() -> Self {
        Self {
            block: true,
            compact: true,
            key: None,
        }
    }

    fn flow() -> Self {
        Self {
            block: false,
            compact: false,
            key: None,
        }
    }
}

fn next_line(level: usize, blank_line: bool) -> String {
    format!(
        "\n{}{}",
        if blank_line { "\n" } else { "" },
        "  ".repeat(level)
    )
}

/// A map key as JavaScript holds it: always a string.
fn key_text(key: &Value) -> String {
    match key {
        Value::String(text) => text.clone(),
        Value::Number(number) => js_number(number),
        Value::Bool(value) => value.to_string(),
        Value::Null => "null".to_string(),
        other => yaml_serde::to_string(other).unwrap_or_default(),
    }
}

/// js-yaml writes a key longer than 1024 UTF-16 units in explicit form.
fn is_long(dump: &str) -> bool {
    dump.encode_utf16().count() > 1024
}

enum Style {
    Plain,
    Single,
    Literal,
    Double,
}

impl Dumper {
    fn node(self, level: usize, value: &Value, cx: Context<'_>) -> String {
        match value {
            Value::Mapping(map) => {
                let single_line = cx.key.is_some_and(|key| SINGLE_LINE_KEYS.contains(&key))
                    || (cx.key == Some("resolution")
                        && !matches!(
                            map.get("type").and_then(Value::as_str),
                            Some("variations" | "binary")
                        ));
                if cx.block && !map.is_empty() && !single_line {
                    let blank_lines = level == 0
                        || matches!(cx.key, Some("packages" | "importers" | "snapshots"));
                    self.block_mapping(level, map, cx.compact, blank_lines)
                } else {
                    self.flow_mapping(level, map)
                }
            }
            Value::Sequence(items) => {
                let single_line = cx.key.is_some_and(|key| SINGLE_LINE_KEYS.contains(&key));
                if cx.block && !items.is_empty() && !single_line {
                    self.block_sequence(level, items, cx.compact)
                } else {
                    let items: Vec<String> = items
                        .iter()
                        .map(|item| self.node(level, item, Context::flow()))
                        .collect();
                    format!("[{}]", items.join(", "))
                }
            }
            Value::String(text) => self.scalar(text, level, !cx.block, cx.block),
            Value::Null => "null".to_string(),
            Value::Bool(value) => value.to_string(),
            Value::Number(number) => js_number(number),
            Value::Tagged(tagged) => {
                format!("{} {}", tagged.tag, self.node(level, &tagged.value, cx))
            }
        }
    }

    fn block_mapping(
        self,
        level: usize,
        map: &Mapping,
        compact: bool,
        blank_lines: bool,
    ) -> String {
        let mut out = String::new();
        for (key, value) in map {
            let key = key_text(key);
            if !compact || !out.is_empty() {
                out.push_str(&next_line(level, blank_lines));
            }
            let key_dump = self.scalar(&key, level + 1, true, true);
            let explicit = is_long(&key_dump);
            if explicit {
                out.push_str("? ");
            }
            out.push_str(&key_dump);
            if explicit {
                out.push_str(&next_line(level, false));
            }
            let value_dump = self.node(
                level + 1,
                value,
                Context {
                    block: true,
                    compact: explicit,
                    key: Some(&key),
                },
            );
            out.push_str(if value_dump.starts_with('\n') {
                ":"
            } else {
                ": "
            });
            out.push_str(&value_dump);
        }
        if out.is_empty() {
            "{}".to_string()
        } else {
            out
        }
    }

    fn flow_mapping(self, level: usize, map: &Mapping) -> String {
        let pairs: Vec<String> = map
            .iter()
            .map(|(key, value)| {
                let key_dump = self.scalar(&key_text(key), level, true, false);
                let value_dump = self.node(level, value, Context::flow());
                let explicit = if is_long(&key_dump) { "? " } else { "" };
                format!("{explicit}{key_dump}: {value_dump}")
            })
            .collect();
        format!("{{{}}}", pairs.join(", "))
    }

    fn block_sequence(self, level: usize, items: &[Value], compact: bool) -> String {
        let mut out = String::new();
        for item in items {
            let dump = self.node(
                level + 1,
                item,
                Context {
                    block: true,
                    compact: true,
                    key: None,
                },
            );
            if !compact || !out.is_empty() {
                out.push_str(&next_line(level, false));
            }
            out.push_str(if dump.starts_with('\n') { "-" } else { "- " });
            out.push_str(&dump);
        }
        if out.is_empty() {
            "[]".to_string()
        } else {
            out
        }
    }

    /// js-yaml's `writeScalar`. `in_block` is false inside a flow collection,
    /// where `,[]{}` cannot stay plain.
    fn scalar(self, text: &str, level: usize, single_line: bool, in_block: bool) -> String {
        if text.is_empty() {
            return "''".to_string();
        }
        match self.scalar_style(text, single_line, in_block) {
            Style::Plain => text.to_string(),
            Style::Single => format!("'{}'", text.replace('\'', "''")),
            Style::Literal => {
                let indent = 2 * level.max(1);
                let body = indent_lines(text, indent);
                let body = body.strip_suffix('\n').unwrap_or(&body);
                format!("|{}{body}", block_header(text))
            }
            Style::Double => format!("\"{}\"", escape_double(text)),
        }
    }

    /// js-yaml's `chooseScalarStyle` for an unlimited line width and no forced
    /// quotes.
    fn scalar_style(self, text: &str, single_line: bool, in_block: bool) -> Style {
        let first = text.chars().next().unwrap_or(' ');
        let last = text.chars().next_back().unwrap_or(' ');
        let mut plain = is_plain_safe_first(first) && is_plain_safe_last(last);
        let mut has_line_break = false;
        let mut prev = None;
        for c in text.chars() {
            if !single_line && c == '\n' {
                has_line_break = true;
            } else if !is_printable(c) {
                return Style::Double;
            }
            // A departure from pnpm; see the module doc.
            let after_colon_in_flow =
                !in_block && prev == Some(':') && matches!(c, ',' | '[' | ']' | '{' | '}' | '?');
            plain = plain && is_plain_safe(c, prev, in_block) && !after_colon_in_flow;
            prev = Some(c);
        }
        if has_line_break {
            // A departure from pnpm's `|+`; see the module doc.
            if text == "\n" || text.ends_with("\n\n") {
                Style::Double
            } else {
                Style::Literal
            }
        } else if plain && !resolves_as_non_string(text, self.0) && !nub_reads_as_float(text) {
            Style::Plain
        } else {
            Style::Single
        }
    }
}

fn is_printable(c: char) -> bool {
    let c = u32::from(c);
    (0x20..=0x7E).contains(&c)
        || ((0xA1..=0xD7FF).contains(&c) && c != 0x2028 && c != 0x2029)
        || ((0xE000..=0xFFFD).contains(&c) && c != 0xFEFF)
        || (0x10000..=0x10FFFF).contains(&c)
}

fn is_white(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn is_ns_char_or_white(c: char) -> bool {
    is_printable(c) && c != '\u{FEFF}' && c != '\r' && c != '\n'
}

fn is_plain_safe(c: char, prev: Option<char>, in_block: bool) -> bool {
    let ns_or_white = is_ns_char_or_white(c);
    let ns = ns_or_white && !is_white(c);
    let safe = if in_block {
        ns_or_white
    } else {
        ns_or_white && !matches!(c, ',' | '[' | ']' | '{' | '}')
    };
    (safe && c != '#' && !(prev == Some(':') && !ns))
        || (prev.is_some_and(|p| is_ns_char_or_white(p) && !is_white(p)) && c == '#')
        || (prev == Some(':') && ns)
}

fn is_plain_safe_first(c: char) -> bool {
    is_printable(c)
        && c != '\u{FEFF}'
        && !is_white(c)
        && !matches!(
            c,
            '-' | '?'
                | ':'
                | ','
                | '['
                | ']'
                | '{'
                | '}'
                | '#'
                | '&'
                | '*'
                | '!'
                | '|'
                | '='
                | '>'
                | '\''
                | '"'
                | '%'
                | '@'
                | '`'
        )
}

fn is_plain_safe_last(c: char) -> bool {
    !is_white(c) && c != ':'
}

/// Whether `writer` reads `text` back as something other than a string: null,
/// a boolean, an integer, a float, a timestamp or a merge key, by js-yaml's
/// default schema or pnpm's copy of its patterns.
fn resolves_as_non_string(text: &str, writer: PnpmYamlWriter) -> bool {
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
    ) || is_yaml_int(text, writer)
        || is_yaml_float(text, writer)
        || is_yaml_timestamp(text)
}

/// Whether Nub's reader takes the plain scalar `text` for a float: Rust's
/// float syntax after one optional `+`, as `yaml_serde` reads it. That takes in
/// `+.5`, which the fork and js-yaml 4 read as text; see the module doc.
fn nub_reads_as_float(text: &str) -> bool {
    let unsigned = text.strip_prefix('+').unwrap_or(text);
    !unsigned.starts_with(['+', '-']) && unsigned.parse::<f64>().is_ok_and(f64::is_finite)
}

/// Whether `writer` reads `_` separators in a number.
fn reads_separators(writer: PnpmYamlWriter) -> bool {
    matches!(writer, PnpmYamlWriter::JsYamlFork | PnpmYamlWriter::Pnpm12)
}

fn is_yaml_int(text: &str, writer: PnpmYamlWriter) -> bool {
    if reads_separators(writer) {
        return is_fork_int(text);
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (digits, radix) = match unsigned.as_bytes() {
        [b'0', b'b', ..] => (&unsigned[2..], 2),
        [b'0', b'o', ..] => (&unsigned[2..], 8),
        [b'0', b'x', ..] => (&unsigned[2..], 16),
        _ => (unsigned, 10),
    };
    !digits.is_empty()
        && digits.chars().all(|c| c.is_digit(radix))
        && (writer != PnpmYamlWriter::JsYaml4 || parses_finite(digits, radix))
}

/// The fork's integer, which may carry `_` separators but neither start nor
/// end with one.
fn is_fork_int(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut ch = bytes.first().copied();
    if matches!(ch, Some(b'-' | b'+')) {
        i += 1;
        ch = bytes.get(i).copied();
    }
    let digits = |from: usize, radix: u32| -> bool {
        let rest = &bytes[from.min(bytes.len())..];
        rest.iter().any(|b| *b != b'_')
            && rest.last() != Some(&b'_')
            && rest
                .iter()
                .all(|b| *b == b'_' || char::from(*b).is_digit(radix))
    };
    if ch == Some(b'0') {
        if i + 1 == bytes.len() {
            return true;
        }
        match bytes.get(i + 1) {
            Some(b'b') => return digits(i + 2, 2),
            Some(b'x') => return digits(i + 2, 16),
            Some(b'o') => return digits(i + 2, 8),
            Some(b'_') => return false,
            _ => return digits(i + 1, 10),
        }
    }
    ch != Some(b'_') && digits(i, 10)
}

/// Whether JavaScript's `parseInt(digits, radix)` is finite: under `2^1024 -
/// 2^970`, where a double rounds up to infinity.
fn parses_finite(digits: &str, radix: u32) -> bool {
    if radix == 10 {
        return digits.parse::<f64>().is_ok_and(f64::is_finite);
    }
    let width = radix.trailing_zeros() as usize;
    let bits: String = digits
        .chars()
        .filter_map(|c| c.to_digit(radix))
        .map(|digit| format!("{digit:0width$b}"))
        .collect();
    let bits = bits.trim_start_matches('0');
    bits.len() < 1024 || (bits.len() == 1024 && bits[..54].contains('0'))
}

fn is_yaml_float(text: &str, writer: PnpmYamlWriter) -> bool {
    let separators = reads_separators(writer);
    if separators && text.ends_with('_') {
        return false;
    }
    let bytes = text.as_bytes();
    let unsigned = bytes
        .strip_prefix(b"-")
        .or_else(|| bytes.strip_prefix(b"+"))
        .unwrap_or(bytes);
    if matches!(unsigned, b".inf" | b".Inf" | b".INF")
        || matches!(bytes, b".nan" | b".NaN" | b".NAN")
    {
        return true;
    }
    let digits = |t: &[u8]| {
        t.iter()
            .take_while(|b| b.is_ascii_digit() || (separators && **b == b'_'))
            .count()
    };
    let exponent = |t: &[u8]| match t {
        [] => true,
        [b'e' | b'E', tail @ ..] => {
            let tail = tail
                .strip_prefix(b"-")
                .or_else(|| tail.strip_prefix(b"+"))
                .unwrap_or(tail);
            !tail.is_empty() && tail.iter().all(u8::is_ascii_digit)
        }
        _ => false,
    };
    // Only pnpm 11 and 12 take a sign before a leading dot.
    let leading_dot = if matches!(writer, PnpmYamlWriter::Pnpm11 | PnpmYamlWriter::Pnpm12) {
        unsigned
    } else {
        bytes
    };
    let matched = if let Some(fraction) = leading_dot.strip_prefix(b".") {
        let n = digits(fraction);
        n > 0 && exponent(&fraction[n..])
    } else if unsigned.first().is_some_and(u8::is_ascii_digit) {
        let mut rest = &unsigned[digits(unsigned)..];
        if let Some(fraction) = rest.strip_prefix(b".") {
            rest = &fraction[digits(fraction)..];
        }
        exponent(rest)
    } else {
        false
    };
    matched && (writer != PnpmYamlWriter::JsYaml4 || text.parse::<f64>().is_ok_and(f64::is_finite))
}

/// js-yaml's `YYYY-MM-DD` and timestamp patterns, which every writer shares.
fn is_yaml_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    walk_date(bytes) || walk_timestamp(bytes)
}

fn walk_date(bytes: &[u8]) -> bool {
    bytes.len() == 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn walk_timestamp(bytes: &[u8]) -> bool {
    struct Cursor<'a> {
        bytes: &'a [u8],
        at: usize,
    }
    impl Cursor<'_> {
        fn digits(&mut self, min: usize, max: usize) -> bool {
            let n = self.bytes[self.at..]
                .iter()
                .take(max)
                .take_while(|b| b.is_ascii_digit())
                .count();
            self.at += n;
            n >= min
        }
        fn byte(&mut self, wanted: impl Fn(u8) -> bool) -> bool {
            let ok = self.bytes.get(self.at).is_some_and(|b| wanted(*b));
            self.at += usize::from(ok);
            ok
        }
        fn blanks(&mut self) -> usize {
            let n = self.bytes[self.at..]
                .iter()
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .count();
            self.at += n;
            n
        }
        fn done(&self) -> bool {
            self.at == self.bytes.len()
        }
    }
    let mut c = Cursor { bytes, at: 0 };
    if !(c.digits(4, 4)
        && c.byte(|b| b == b'-')
        && c.digits(1, 2)
        && c.byte(|b| b == b'-')
        && c.digits(1, 2))
    {
        return false;
    }
    if !c.byte(|b| b == b'T' || b == b't') && c.blanks() == 0 {
        return false;
    }
    if !(c.digits(1, 2)
        && c.byte(|b| b == b':')
        && c.digits(2, 2)
        && c.byte(|b| b == b':')
        && c.digits(2, 2))
    {
        return false;
    }
    if c.byte(|b| b == b'.') {
        c.digits(0, usize::MAX);
    }
    if c.done() {
        return true;
    }
    c.blanks();
    if c.byte(|b| b == b'Z') {
        return c.done();
    }
    if !(c.byte(|b| b == b'-' || b == b'+') && c.digits(1, 2)) {
        return false;
    }
    if c.byte(|b| b == b':') && !c.digits(2, 2) {
        return false;
    }
    c.done()
}

/// js-yaml's `blockHeader` for an indent of 2. No string that would take `+`
/// chomping gets here.
fn block_header(text: &str) -> String {
    let indicator = if text.trim_start_matches('\n').starts_with(' ') {
        "2"
    } else {
        ""
    };
    let chomp = if text.ends_with('\n') { "" } else { "-" };
    format!("{indicator}{chomp}\n")
}

/// Every line but an empty one, indented.
fn indent_lines(text: &str, spaces: usize) -> String {
    let pad = " ".repeat(spaces);
    text.split_inclusive('\n')
        .map(|line| {
            if line.is_empty() || line == "\n" {
                line.to_string()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect()
}

fn escape_double(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let escape = match u32::from(c) {
            0x00 => Some("\\0"),
            0x07 => Some("\\a"),
            0x08 => Some("\\b"),
            0x09 => Some("\\t"),
            0x0A => Some("\\n"),
            0x0B => Some("\\v"),
            0x0C => Some("\\f"),
            0x0D => Some("\\r"),
            0x1B => Some("\\e"),
            0x22 => Some("\\\""),
            0x5C => Some("\\\\"),
            0x85 => Some("\\N"),
            0xA0 => Some("\\_"),
            0x2028 => Some("\\L"),
            0x2029 => Some("\\P"),
            _ => None,
        };
        match escape {
            Some(escape) => out.push_str(escape),
            None if is_printable(c) => out.push(c),
            None => {
                let code = u32::from(c);
                let (handle, width) = match code {
                    0..=0xFF => ('x', 2),
                    0x100..=0xFFFF => ('u', 4),
                    _ => ('U', 8),
                };
                out.push_str(&format!("\\{handle}{code:0width$X}"));
            }
        }
    }
    out
}

/// A number as JavaScript's `toString` writes it, with js-yaml's float rules.
fn js_number(number: &Number) -> String {
    if let Some(n) = number.as_i64() {
        return n.to_string();
    }
    if let Some(n) = number.as_u64() {
        return n.to_string();
    }
    let n = number.as_f64().unwrap_or(f64::NAN);
    if n.is_nan() {
        return ".nan".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { ".inf" } else { "-.inf" }.to_string();
    }
    if n == 0.0 && n.is_sign_negative() {
        return "-0.0".to_string();
    }
    let integral = n.fract() == 0.0;
    let text = if (1e-6..1e21).contains(&n.abs()) || n == 0.0 {
        if integral {
            format!("{n:.0}")
        } else {
            n.to_string()
        }
    } else {
        let exponential = format!("{n:e}");
        match exponential.split_once('e') {
            Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
            _ => exponential,
        }
    };
    let without_dot = {
        let digits = text.trim_start_matches(['-', '+']);
        digits
            .split_once('e')
            .is_some_and(|(mantissa, _)| mantissa.bytes().all(|b| b.is_ascii_digit()))
    };
    if !integral && without_dot {
        text.replacen('e', ".e", 1)
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::to_pnpm_yaml;
    use aube_util::PnpmYamlWriter::{self, JsYaml4, JsYamlFork, Pnpm11, Pnpm12};
    use yaml_serde::{Mapping, Value};

    const WRITERS: [PnpmYamlWriter; 4] = [JsYamlFork, JsYaml4, Pnpm11, Pnpm12];

    fn written(text: &str, writer: PnpmYamlWriter) -> String {
        to_pnpm_yaml(&std::collections::BTreeMap::from([("k", text)]), writer).unwrap()
    }

    #[test]
    fn a_pnpm_lockfile_dumps_back_to_its_own_bytes() {
        let long = "@typescript-eslint/eslint-plugin@7.18.0(@typescript-eslint/parser@7.18.0(eslint@8.57.1)(typescript@5.6.3))(eslint@8.57.1)(typescript@5.6.3)";
        let yaml = format!(
            "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

catalogs:
  default:
    esbuild:
      specifier: ^0.27.0
      version: 0.27.7
  evens:
    is-even:
      specifier: ^1.0.0
      version: 1.0.0

importers:

  .:
    dependencies:
      esbuild:
        specifier: 'catalog:'
        version: 0.27.7
      engines: {{specifier: ^1.0.0, version: 1.0.0}}
      pinned:
        specifier: '=1.0.0'
        version: 1.0.0

packages:

  '@rollup/rollup-darwin-arm64@4.61.0':
    resolution: {{integrity: sha512-aaa==}}
    engines: {{'0': node >= 0.8.0, cordovaDependencies: {{0.2.3: {{cordova: '>=2'}}}}, npm: 3}}
    cpu: [arm64]
    os: [darwin, linux]
    libc: [glibc]
    deprecated: |-
      first line
      second line
    hasBin: true

  node@runtime:24.4.1:
    resolution:
      type: variations
      variants:
        - resolution:
            archive: tarball
            type: binary
          targets:
            - cpu: arm64
              os: darwin

snapshots:

  '{long}':
    dependencies:
      '@typescript-eslint/parser': 7.18.0(eslint@8.57.1)(typescript@5.6.3)
    optional: true
    transitivePeerDependencies:
      - supports-color

  empty@1.0.0: {{}}
"
        );
        let value: yaml_serde::Value = yaml_serde::from_str(&yaml).unwrap();
        for writer in WRITERS {
            assert_eq!(to_pnpm_yaml(&value, writer).unwrap(), yaml, "{writer:?}");
        }
    }

    /// A number in a `serde_json` value, such as `engines: {node: 18}`, is
    /// written as a number, under the `arbitrary_precision` every build has.
    #[test]
    fn a_json_number_is_written_as_the_number_it_spells() {
        let engines: serde_json::Value =
            serde_json::from_str(r#"{"engines": {"node": 18, "npm": 1.5, "yarn": 1e3}}"#).unwrap();
        for writer in WRITERS {
            assert_eq!(
                to_pnpm_yaml(&engines, writer).unwrap(),
                "engines: {node: 18, npm: 1.5, yarn: 1000}\n",
                "{writer:?}"
            );
        }
    }

    /// A single-line key's map is a flow however deep it sits, so a workspace
    /// project at `os` is one. Every scalar inside it, keys included, stays on
    /// one line, and the lockfile reads back as it was.
    #[test]
    fn a_multi_line_scalar_in_a_flow_stays_on_one_line() {
        let value: yaml_serde::Value = yaml_serde::from_str(
            r#"importers:
  os:
    dependencies:
      a: {specifier: ">=3.0.0\n<4.0.0", version: 3.0.0}
      "b\nc": {specifier: ^1.0.0, version: 1.0.0}
    os: ["linux\nx"]
"#,
        )
        .unwrap();
        let expected = r#"importers:

  os: {dependencies: {a: {specifier: ">=3.0.0\n<4.0.0", version: 3.0.0}, "b\nc": {specifier: ^1.0.0, version: 1.0.0}}, os: ["linux\nx"]}
"#;
        for writer in WRITERS {
            let yaml = to_pnpm_yaml(&value, writer).unwrap();
            assert_eq!(yaml, expected, "{writer:?}");
            assert_eq!(
                yaml_serde::from_str::<yaml_serde::Value>(&yaml)
                    .ok()
                    .as_ref(),
                Some(&value),
                "{writer:?} must read back what it wrote:\n{yaml}"
            );
        }
    }

    /// The cases where js-yaml's rules part from libyaml's: an indicator only
    /// js-yaml reserves, a YAML 1.1 word only libyaml quotes, and a string
    /// only js-yaml's schema reads as a timestamp. Every writer agrees on them.
    #[test]
    fn scalars_are_quoted_as_js_yaml_quotes_them() {
        let cases = [
            ("=1.0.0", "'=1.0.0'"),
            (">=1.0.0 <2.0.0", "'>=1.0.0 <2.0.0'"),
            ("<2.0.0", "<2.0.0"),
            ("~1.0.0", "~1.0.0"),
            ("~", "'~'"),
            ("*", "'*'"),
            ("@scope/name", "'@scope/name'"),
            ("yes", "yes"),
            ("on", "on"),
            ("null", "'null'"),
            ("0x1F", "'0x1F'"),
            ("1e3", "'1e3'"),
            ("2020-01-01", "'2020-01-01'"),
            ("2020-01-01T00:00:00.000Z", "'2020-01-01T00:00:00.000Z'"),
            ("a: b", "'a: b'"),
            ("a #b", "'a #b'"),
            ("a#b", "a#b"),
            ("trailing ", "'trailing '"),
            ("ends:", "'ends:'"),
            ("it's", "it's"),
            ("tab\there", "\"tab\\there\""),
        ];
        for (text, expected) in cases {
            for writer in WRITERS {
                let yaml = written(text, writer);
                assert_eq!(yaml, format!("k: {expected}\n"), "{writer:?} on {text:?}");
            }
        }
    }

    /// The writers part on which strings read back as numbers: the fork and
    /// pnpm 12 read `_` separators, js-yaml 4 no number past a double's
    /// range, and pnpm 11 and 12 a signed leading-dot float, which every
    /// writer quotes here.
    #[test]
    fn each_writer_quotes_the_numbers_it_reads() {
        let digits = "9".repeat(400);
        let max_hex = format!("0x{}", "f".repeat(256));
        let under_max_hex = format!("0x{}b{}", "f".repeat(13), "f".repeat(242));
        // Quoted by `[fork, js-yaml 4, pnpm 11, pnpm 12]`; plain otherwise.
        let cases = [
            ("1_000", [true, false, false, true]),
            ("0x1_F", [true, false, false, true]),
            ("1_0.5", [true, false, false, true]),
            // Quoted by every writer, since Nub's reader takes them for numbers.
            ("+.5", [true, true, true, true]),
            ("+.5e3", [true, true, true, true]),
            (".5", [true, true, true, true]),
            ("1.", [true, true, true, true]),
            ("1e400", [true, false, true, true]),
            ("1e-400", [true, true, true, true]),
            (digits.as_str(), [true, false, true, true]),
            (max_hex.as_str(), [true, false, true, true]),
            (under_max_hex.as_str(), [true, true, true, true]),
        ];
        for (text, quoted) in cases {
            for (writer, quoted) in WRITERS.into_iter().zip(quoted) {
                let expected = if quoted {
                    format!("'{text}'")
                } else {
                    text.to_string()
                };
                assert_eq!(
                    written(text, writer),
                    format!("k: {expected}\n"),
                    "{writer:?} on {text:?}"
                );
            }
        }
    }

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
        for writer in WRITERS {
            let written = to_pnpm_yaml(&document, writer).unwrap();
            assert!(
                written == expected,
                "{writer:?} expected:\n{expected}\nwrote:\n{written}"
            );
            assert_eq!(yaml_serde::from_str::<Value>(&written).unwrap(), document);
        }
    }

    /// Each row is a string, then what pnpm's own writer makes of it as a
    /// value in a block map, inside `{…}`, and as a key. `1_000` is a number to
    /// the writers that read `_` separators, the fork and pnpm 12's.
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
        for writer in [JsYamlFork, Pnpm12] {
            for (text, block, flow, key) in rows {
                let value = map([("v".to_string(), Value::String(text.to_string()))]);
                assert_eq!(
                    to_pnpm_yaml(&value, writer).unwrap(),
                    format!("v: {block}\n"),
                    "{writer:?}"
                );
                assert_eq!(
                    to_pnpm_yaml(&map([("engines".to_string(), value)]), writer).unwrap(),
                    format!("engines: {{v: {flow}}}\n"),
                    "{writer:?}"
                );
                assert_eq!(
                    to_pnpm_yaml(&map([(text.to_string(), Value::Bool(true))]), writer).unwrap(),
                    format!("{key}: true\n"),
                    "{writer:?}"
                );
            }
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
            for writer in WRITERS {
                let written = to_pnpm_yaml(&document, writer).unwrap();
                match yaml_serde::from_str::<Value>(&written) {
                    Ok(read) => assert!(
                        read == document,
                        "{writer:?} read back differently:\n{written}"
                    ),
                    Err(err) => panic!("{writer:?}: {err} in:\n{written}"),
                }
            }
        }
    }
}
