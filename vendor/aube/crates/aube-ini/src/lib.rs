// Ported from npm's `ini` 7.0.0 (https://github.com/npm/ini), whose notice
// follows. A copy is in vendor/aube/licenses/npm-ini-LICENSE.
//
// The ISC License
//
// Copyright (c) Isaac Z. Schlueter and Contributors
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR
// IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.

//! The `.npmrc` grammar as npm's `ini` package reads and writes it. npm and
//! every pnpm major load `.npmrc` (and pnpm's `auth.ini`) through that
//! package, and every `.npmrc` reader and writer in the engine and the CLI
//! goes through this crate, so a file means the same thing to all of them.
//! Separate readers drifted before: one stripped an inline `# comment`, the
//! others sent it to the registry as part of the URL.
//!
//! - A line ending in `\` is not joined to the next one. `ini` splits on line
//!   breaks alone, so `cache=C:\npm\` keeps its backslash and the next
//!   setting survives.
//! - An unquoted value ends at the first unescaped `;` or `#`, and `\;`, `\#`
//!   and `\\` stand for the character.
//! - A line with no `=` sets its key to `true`.
//! - A quoted value is read as a JSON string, so `"C:\\npm"` is `C:\npm`.
//!
//! One deliberate difference: a quoted value that is not valid JSON, such as
//! `"C:\Users"`, loses its quotes and is otherwise kept verbatim, where
//! `ini` keeps the quotes as part of the value.

/// The settings of an `.npmrc` body in file order, each key and value
/// decoded. A repeated key appears once per line, so a reader that wants
/// npm's last-assignment-wins takes the last match. `${VAR}` references are
/// left for the caller, whose expansion depends on who controls the file.
pub fn entries(content: &str) -> impl Iterator<Item = (String, String)> + '_ {
    lines(content).filter_map(setting)
}

/// The physical lines of an `.npmrc` body, split where `ini` splits them: at
/// `\n`, `\r\n` and a lone `\r`. A leading byte-order mark is dropped. An
/// editor that rewrites the file walks these, so it sees the settings the
/// readers see.
pub fn lines(content: &str) -> impl Iterator<Item = &str> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let content = content.strip_suffix('\r').unwrap_or(content);
    content.lines().flat_map(|line| line.split('\r'))
}

/// The setting one line holds, or `None` for a blank line, a comment, or a
/// `[section]` header.
pub fn setting(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with([';', '#']) || is_section(line) {
        return None;
    }
    let (key, value) = match line.split_once('=') {
        Some(("", _)) => return None,
        Some((key, value)) => (decode(key), decode(value)),
        None => (decode(line), "true".to_string()),
    };
    (!key.is_empty()).then_some((key, value))
}

/// One key or value as `ini` reads it: trimmed, then either unquoted or cut
/// at its first unescaped `;` or `#` with `\;`, `\#` and `\\` unescaped. A
/// backslash before any other character stays.
pub fn decode(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(inner) = unquote(raw) {
        // `ini` hands a double-quoted value to `JSON.parse` whole, and a
        // single-quoted one after taking its quotes off.
        let json = if raw.starts_with('"') { raw } else { inner };
        return serde_json::from_str::<String>(json).unwrap_or_else(|_| inner.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            ';' | '#' => break,
            '\\' => match chars.next() {
                Some(next @ ('\\' | ';' | '#')) => out.push(next),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            },
            _ => out.push(c),
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// `value` written as `ini` writes it, so [`decode`] and npm both read it
/// back unchanged: JSON-quoted when it holds `=` or a line break, starts with
/// `[`, looks quoted, or has surrounding whitespace, and otherwise with `;`
/// and `#` escaped. A backslash before one of `\;#` is escaped too, which
/// `ini`'s writer forgets.
pub fn encode(value: &str) -> String {
    if value.contains(['=', '\r', '\n'])
        || value.starts_with('[')
        || unquote(value).is_some()
        || value.trim() != value
    {
        return serde_json::to_string(value).expect("a string serializes");
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ';' | '#' => {
                out.push('\\');
                out.push(c);
            }
            '\\' if matches!(chars.peek(), Some('\\' | ';' | '#')) => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out
}

/// The inside of one matching pair of `"` or `'` around `value`.
fn unquote(value: &str) -> Option<&str> {
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    (value.len() >= 2 && value.ends_with(quote)).then(|| &value[1..value.len() - 1])
}

/// `ini`'s section header: `[` at the very start, `]` at the end, and no
/// other `]` between them.
fn is_section(line: &str) -> bool {
    line.strip_prefix('[')
        .and_then(|rest| rest.trim_end().strip_suffix(']'))
        .is_some_and(|name| !name.contains(']'))
}

#[cfg(test)]
mod tests;
