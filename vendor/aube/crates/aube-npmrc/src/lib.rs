//! `.npmrc` text read as npm reads it: the `ini` package's line grammar
//! ([`entries`]), then `@npmcli/config`'s `${VAR}` expansion ([`expand`]),
//! and the per-registry keys its settings file under ([`registry_key`]).
//! Every reader of an `.npmrc` goes through here, so a value means the same
//! to the install engine as to the launcher's own registry lookups.

mod key;
pub use key::{credential_key, default_port, registry_key};

/// Every `key=value` assignment in `content`, in file order, decoded as
/// npm's `ini` package (v7) decodes a line:
///
/// - `;` and `#` start a comment anywhere in an unquoted value, unless
///   escaped as `\;` or `\#` (`\\` is a backslash);
/// - a value in double quotes is read as a JSON string, and one in single
///   quotes has the quotes removed (and is then read as a JSON string if it
///   is one);
/// - a key with no `=` means `true`;
/// - a line ending in `\` does not continue onto the next one;
/// - a key after a `[section]` header belongs to that section, which npm
///   and pnpm never read as a setting, so it is left out;
/// - a key keeps a trailing `[]`.
///
/// Nothing is expanded here; see [`expand`].
pub fn entries(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut in_section = false;
    for line in lines(content) {
        let start = line.trim_start_matches(is_js_space);
        if start.is_empty() || start.starts_with([';', '#']) {
            continue;
        }
        in_section |= is_section_header(line);
        if in_section {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key, unescape(value)),
            None => (line, "true".to_string()),
        };
        let key = unescape(key);
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

/// The physical lines of `content`, broken where `ini` breaks them: at `\n`,
/// `\r\n` and a lone `\r`, each one break, with no empty line after the last.
/// An editor that keeps or replaces lines walks these, so it sees the
/// settings [`entries`] reads; `str::lines` reads a file of lone `\r` breaks
/// as one line holding every setting.
pub fn lines(content: &str) -> impl Iterator<Item = &str> {
    let mut rest = content;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (line, tail) = rest.split_at(rest.find(['\r', '\n']).unwrap_or(rest.len()));
        rest = tail
            .strip_prefix("\r\n")
            .or_else(|| tail.get(1..))
            .unwrap_or("");
        Some(line)
    })
}

/// Whether `line` opens a `[section]` (`ini`'s `^\[([^\]]*)\]\s*$`: no
/// leading space, and no `]` inside). `ini` reads every key after one as part
/// of that section, never as a setting.
pub fn is_section_header(line: &str) -> bool {
    line.strip_prefix('[')
        .and_then(|rest| rest.trim_end().strip_suffix(']'))
        .is_some_and(|name| !name.contains(']'))
}

/// Where a new setting goes among a file's `lines`: above its first
/// `[section]` header and the comments and blank lines directly over it, the
/// last place a key still reads as a setting. `lines.len()` with no section.
pub fn setting_insert_index<S: AsRef<str>>(lines: &[S]) -> usize {
    let Some(header) = lines.iter().position(|l| is_section_header(l.as_ref())) else {
        return lines.len();
    };
    let mut at = header;
    while at > 0 {
        let line = lines[at - 1].as_ref().trim_start();
        if !(line.is_empty() || line.starts_with([';', '#'])) {
            break;
        }
        at -= 1;
    }
    at
}

/// `ini`'s `unsafe`: one key or value, trimmed, unquoted, comment cut.
fn unescape(raw: &str) -> String {
    let value = raw.trim_matches(is_js_space);
    let quoted = |q: char| value.starts_with(q) && value.ends_with(q);
    if quoted('"') {
        return json_string(value).unwrap_or_else(|| value.to_string());
    }
    if quoted('\'') {
        let inner = value.get(1..value.len().saturating_sub(1)).unwrap_or("");
        return json_string(inner).unwrap_or_else(|| inner.to_string());
    }
    let mut out = String::with_capacity(value.len());
    let mut escaped = false;
    for c in value.chars() {
        if escaped {
            if !matches!(c, '\\' | ';' | '#') {
                out.push('\\');
            }
            out.push(c);
            escaped = false;
        } else if matches!(c, ';' | '#') {
            break;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    if escaped {
        out.push('\\');
    }
    out.trim_matches(is_js_space).to_string()
}

/// JavaScript's `trim()` and `\s`, which `ini` uses: whitespace plus the byte
/// order mark. So a leading BOM drops from a key or a comment, while a line
/// it opens is never a `[section]` header, since `ini` tests `^\[` first.
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `JSON.parse` of a JSON string literal, or `None` where it would throw.
fn json_string(text: &str) -> Option<String> {
    let body = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut units: Vec<u16> = Vec::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            c if (c as u32) < 0x20 => return None,
            '\\' => {
                let unit = match chars.next()? {
                    '"' => '"' as u16,
                    '\\' => '\\' as u16,
                    '/' => '/' as u16,
                    'b' => 0x08,
                    'f' => 0x0c,
                    'n' => '\n' as u16,
                    'r' => '\r' as u16,
                    't' => '\t' as u16,
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if hex.len() != 4 {
                            return None;
                        }
                        u16::from_str_radix(&hex, 16).ok()?
                    }
                    _ => return None,
                };
                units.push(unit);
            }
            c => units.extend(c.encode_utf16(&mut [0; 2]).iter()),
        }
    }
    Some(String::from_utf16_lossy(&units))
}

/// `value` as a `.npmrc` value that [`entries`] (and npm) read back exactly:
/// JSON-quoted when it holds `=`, `\\`, a line break or surrounding space,
/// starts with `[`, or looks quoted, as npm's `ini` writer decides (plus the
/// backslash it leaves out), and otherwise with `;` and `#` escaped.
pub fn encode(value: &str) -> String {
    let looks_quoted = value.len() > 1
        && [('"', '"'), ('\'', '\'')]
            .iter()
            .any(|&(a, b)| value.starts_with(a) && value.ends_with(b));
    if value.contains(['=', '\\', '\r', '\n'])
        || value.starts_with('[')
        || looks_quoted
        || value.trim() != value
    {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for c in value.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        return out;
    }
    value.replace(';', "\\;").replace('#', "\\#")
}

/// How a `${...}` placeholder that names no set variable reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Env {
    /// npm and pnpm 10: an unset `${VAR}` stays as written, and only
    /// `${VAR?}` reads as empty.
    Npm,
    /// pnpm 11: an unset `${VAR}` reads as empty, and `${VAR-default}` and
    /// `${VAR:-default}` (also when `VAR` is empty) supply a value.
    Pnpm11,
    /// The user's `config.yaml` of pnpm 11: as [`Env::Pnpm11`], but an unset `${VAR}`
    /// without a default is an error there, and stays as written here.
    Pnpm11Yaml,
}

/// Replace each `${VAR}` in `text` with `lookup(VAR)`. A placeholder after an
/// odd run of backslashes is literal, and each pair of backslashes before one
/// reads as a single backslash, as in npm and pnpm.
pub fn expand(text: &str, env: Env, mut lookup: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("${") {
        let (before, from) = rest.split_at(at);
        let slashes = before.len() - before.trim_end_matches('\\').len();
        let body_end = from[2..].find(['$', '{', '}']).map(|i| i + 2);
        let Some(end) = body_end.filter(|&i| from.as_bytes()[i] == b'}' && i > 2) else {
            out.push_str(before);
            out.push_str("${");
            rest = &from[2..];
            continue;
        };
        let name = &from[2..end];
        let placeholder = &from[..=end];
        out.push_str(&before[..before.len() - slashes]);
        out.push_str(&"\\".repeat(slashes / 2));
        if slashes % 2 == 1 {
            out.push_str(placeholder);
        } else {
            out.push_str(&resolve(name, env, &mut lookup).unwrap_or_else(|| placeholder.into()));
        }
        rest = &from[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The text a placeholder body stands for, or `None` to leave it as written.
fn resolve(
    name: &str,
    env: Env,
    lookup: &mut impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    if let Some(var) = name.strip_suffix('?') {
        return Some(lookup(var).unwrap_or_default());
    }
    match env {
        Env::Npm => lookup(name),
        Env::Pnpm11 | Env::Pnpm11Yaml => {
            if let Some((var, fallback)) = name.split_once('-') {
                let (var, on_empty) = match var.strip_suffix(':') {
                    Some(var) => (var, true),
                    None => (var, false),
                };
                if !var.is_empty() && !var.contains(':') && !fallback.is_empty() {
                    return Some(match lookup(var) {
                        Some(value) if !(on_empty && value.is_empty()) => value,
                        _ => fallback.to_string(),
                    });
                }
            }
            lookup(name).or_else(|| (env == Env::Pnpm11).then(String::new))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(content: &str) -> Vec<(String, String)> {
        entries(content)
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_string(), value.to_string())
    }

    #[test]
    fn values_read_as_npms_ini_parser_reads_them() {
        let content = "\u{feff}a=1 # note\nb=2;x\nc=\"x#y\"\nd=p\\#q\\;r\\\\s\\t\ne=tail\\\nf\n\
                       g='q'\nh=\"a\\\"b\\u0041\"\n  ; comment\n# comment\nlist[]=x\n=v\n \
                       [x]\n[section]\nregistry=http://section.example/\n";
        assert_eq!(
            decoded(content),
            [
                pair("a", "1"),
                pair("b", "2"),
                pair("c", "x#y"),
                pair("d", "p#q;r\\s\\t"),
                pair("e", "tail\\"),
                pair("f", "true"),
                pair("g", "q"),
                pair("h", "a\"bA"),
                pair("list[]", "x"),
                pair("[x]", "true"),
            ]
        );
    }

    #[test]
    fn lines_break_where_ini_breaks_them() {
        fn split(text: &str) -> Vec<&str> {
            lines(text).collect()
        }
        assert_eq!(
            split("a=1\r\nb=2\rc=3\n\nd=4\r"),
            ["a=1", "b=2", "c=3", "", "d=4"]
        );
        assert_eq!(split("a=1\r\r\nb=2\n"), ["a=1", "", "b=2"]);
        assert_eq!(split("a=1\n\r"), ["a=1", ""]);
        assert_eq!(split("a=1"), ["a=1"]);
        assert_eq!(split(""), [] as [&str; 0]);
    }

    #[test]
    fn a_byte_order_mark_opens_no_section() {
        assert_eq!(
            decoded("\u{feff}[s]\nk=v\n"),
            [pair("[s]", "true"), pair("k", "v")]
        );
        assert_eq!(setting_insert_index(&["\u{feff}[s]", "k=v"]), 2);
        assert_eq!(decoded("\u{feff}# c\nk=v"), [pair("k", "v")]);
    }

    #[test]
    fn a_new_setting_goes_above_the_first_section() {
        assert_eq!(setting_insert_index(&["a=1", "b=2"]), 2);
        assert_eq!(
            setting_insert_index(&["a=1", "", "; tool x", "[x]", "k=v", "[y]"]),
            1
        );
        assert_eq!(setting_insert_index(&["# only", "[x]"]), 0);
    }

    #[test]
    fn a_bad_json_string_keeps_its_quotes() {
        assert_eq!(decoded("a=\"x\\qy\""), [pair("a", "\"x\\qy\"")]);
        assert_eq!(decoded("a='x\\qy'"), [pair("a", "x\\qy")]);
        assert_eq!(decoded("a=\"x\" # c"), [pair("a", "\"x\"")]);
    }

    #[test]
    fn an_encoded_value_reads_back_unchanged() {
        for value in [
            "plain",
            "http://a.example/#x",
            "a;b",
            "a=b",
            "\\x",
            "tail\\",
            " pad ",
            "[x]",
            "\"q\"",
            "'q'",
            "line\nbreak\ttab",
            "\"",
            "",
            "${VAR}",
        ] {
            let line = format!("k={}", encode(value));
            assert_eq!(decoded(&line), [pair("k", value)], "{line}");
        }
        assert_eq!(encode("http://a.example/"), "http://a.example/");
    }

    #[test]
    fn placeholders_expand_per_package_manager() {
        let lookup = |name: &str| match name {
            "SET" => Some("v".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let npm = |text: &str| expand(text, Env::Npm, lookup);
        let pnpm11 = |text: &str| expand(text, Env::Pnpm11, lookup);
        assert_eq!(npm("a${SET}b"), "avb");
        assert_eq!(npm("${NOPE}"), "${NOPE}");
        assert_eq!(npm("${NOPE?}"), "");
        assert_eq!(npm("${NOPE:-d}"), "${NOPE:-d}");
        assert_eq!(
            npm("\\${SET} \\\\${SET} \\\\\\${SET}"),
            "${SET} \\v \\${SET}"
        );
        assert_eq!(npm("${} ${A${SET}"), "${} ${Av");
        assert_eq!(pnpm11("${NOPE}"), "");
        assert_eq!(pnpm11("${NOPE?}"), "");
        assert_eq!(pnpm11("${NOPE-d} ${NOPE:-d}"), "d d");
        assert_eq!(pnpm11("${EMPTY-d}|${EMPTY:-d}"), "|d");
        assert_eq!(pnpm11("${SET:-d}"), "v");
        let yaml = |text: &str| expand(text, Env::Pnpm11Yaml, lookup);
        assert_eq!(yaml("${SET} ${NOPE-d} ${EMPTY:-d} ${NOPE?}"), "v d d ");
        assert_eq!(yaml("${NOPE}${EMPTY}"), "${NOPE}");
    }
}
