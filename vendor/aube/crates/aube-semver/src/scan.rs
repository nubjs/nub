//! What npm's `semver` reads with regular expressions (`internal/re.js`), read
//! by hand: compiling those expressions took longer than the rest of a `nub`
//! start.
//!
//! npm runs the forms that bound every repetition: 256 digits, an identifier of
//! 250 characters. Loose mode keeps those bounds, because it drops a comparator
//! it cannot read rather than rejecting the range, so a bound decides what
//! survives. Strict mode repeats freely: whatever only a bound refuses there is
//! refused anyway, by `MAX_SAFE_INTEGER` or by the 256-character limit on a
//! version.

use super::Mode;
use std::borrow::Cow;

/// ECMAScript's `\s`, which is also the set `String.prototype.trim` strips:
/// `char::is_whitespace` adds U+0085 and leaves out U+FEFF.
pub(crate) fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\x0B' | '\x0C' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The capture groups of a version or an x-range, empty where a group took no
/// part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Parts<'a> {
    pub(crate) major: &'a str,
    pub(crate) minor: &'a str,
    pub(crate) patch: &'a str,
    pub(crate) prerelease: &'a str,
}

/// How often the pieces of a version may repeat.
#[derive(Clone, Copy)]
struct Bounds {
    digits: usize,
    identifier: usize,
}

pub(crate) struct Scan<'a> {
    text: &'a str,
    /// Which spellings are read: `01`, `1.2.3beta`.
    mode: Mode,
    bounds: Bounds,
}

impl<'a> Scan<'a> {
    pub(crate) fn new(text: &'a str, mode: Mode) -> Self {
        let bounds = match mode {
            Mode::Strict => Bounds {
                digits: usize::MAX,
                identifier: usize::MAX,
            },
            Mode::Loose => Bounds {
                digits: 256,
                identifier: 250,
            },
        };
        Scan { text, mode, bounds }
    }

    fn at(&self, at: usize) -> Option<u8> {
        self.text.as_bytes().get(at).copied()
    }

    /// Past up to `most` bytes that `is` holds for.
    fn run(&self, at: usize, most: usize, is: impl Fn(u8) -> bool) -> usize {
        let run = self.text.as_bytes()[at..].iter().take(most);
        at + run.take_while(|&&byte| is(byte)).count()
    }

    /// Past npm's `[v=\s]*`.
    fn past_prefix(&self, at: usize) -> usize {
        let rest = &self.text[at..];
        let prefix = |c| matches!(c, 'v' | '=') || is_js_space(c);
        self.text.len() - rest.trim_start_matches(prefix).len()
    }

    /// `NUMERICIDENTIFIER`, in strict mode without leading zeros.
    fn number(&self, at: usize) -> Option<usize> {
        match (self.mode, self.at(at)?) {
            (Mode::Strict, b'0') => Some(at + 1),
            (Mode::Strict, b'1'..=b'9') => {
                Some(self.run(at + 1, self.bounds.digits, |b| b.is_ascii_digit()))
            }
            (Mode::Loose, b'0'..=b'9') => {
                Some(self.run(at, self.bounds.digits, |b| b.is_ascii_digit()))
            }
            _ => None,
        }
    }

    /// `XRANGEIDENTIFIER`.
    fn number_or_x(&self, at: usize) -> Option<usize> {
        match self.at(at)? {
            b'x' | b'X' | b'*' => Some(at + 1),
            _ => self.number(at),
        }
    }

    /// `PRERELEASEIDENTIFIER`.
    fn identifier(&self, at: usize) -> Option<usize> {
        let letter = self.run(at, self.bounds.digits, |b| b.is_ascii_digit());
        match self.at(letter) {
            Some(b) if b == b'-' || b.is_ascii_alphabetic() => {
                Some(self.run(letter + 1, self.bounds.identifier, is_identifier))
            }
            _ => self.number(at),
        }
    }

    /// `one`, then any number of `.` and another.
    fn dotted(&self, at: usize, one: impl Fn(usize) -> Option<usize>) -> Option<usize> {
        let mut end = one(at)?;
        while self.at(end) == Some(b'.')
            && let Some(next) = one(end + 1)
        {
            end = next;
        }
        Some(end)
    }

    /// `PRERELEASE`: its identifiers' text and where it ends. Loose mode takes
    /// one without its `-`, and a lone `-` as an identifier.
    fn prerelease(&self, at: usize) -> Option<(&'a str, usize)> {
        let identifiers = |at| {
            let end = self.dotted(at, |at| self.identifier(at))?;
            Some((&self.text[at..end], end))
        };
        if self.at(at) == Some(b'-')
            && let Some(found) = identifiers(at + 1)
        {
            return Some(found);
        }
        (self.mode == Mode::Loose).then(|| identifiers(at))?
    }

    /// The prerelease text between `at` and the end, build metadata aside.
    /// `None` when something else is there.
    fn rest(&self, at: usize) -> Option<&'a str> {
        let (prerelease, end) = self.prerelease(at).unwrap_or(("", at));
        let end = match self.at(end) {
            Some(b'+') => self.dotted(end + 1, |at| {
                Some(self.run(at, self.bounds.identifier, is_identifier)).filter(|&end| end > at)
            })?,
            _ => end,
        };
        (end == self.text.len()).then_some(prerelease)
    }

    /// What follows the minor version's `.`: the patch, and the prerelease.
    fn patch(&self, at: usize, end: usize) -> Option<(&'a str, &'a str)> {
        let split = |end| Some((&self.text[at..end], self.rest(end)?));
        // `1.2.34.5` is `1.2.3-4.5` in loose mode, by backtracking.
        split(end).or_else(|| {
            (self.mode == Mode::Loose && end - at > 1)
                .then(|| split(end - 1))
                .flatten()
        })
    }

    /// The whole text as `FULLPLAIN`, or `LOOSEPLAIN` in loose mode.
    pub(crate) fn version(&self) -> Option<Parts<'a>> {
        let start = match self.mode {
            Mode::Strict => usize::from(self.at(0) == Some(b'v')),
            Mode::Loose => self.past_prefix(0),
        };
        let major = self.number(start)?;
        let minor = self.number(self.dot(major)?)?;
        let from = self.dot(minor)?;
        let (patch, prerelease) = self.patch(from, self.number(from)?)?;
        Some(Parts {
            major: &self.text[start..major],
            minor: &self.text[major + 1..minor],
            patch,
            prerelease,
        })
    }

    /// The whole text as `XRANGEPLAIN`.
    pub(crate) fn xrange(&self) -> Option<Parts<'a>> {
        let start = self.past_prefix(0);
        let major = self.number_or_x(start)?;
        let mut parts = Parts {
            major: &self.text[start..major],
            minor: "",
            patch: "",
            prerelease: "",
        };
        if major == self.text.len() {
            return Some(parts);
        }
        let minor = self.number_or_x(self.dot(major)?)?;
        parts.minor = &self.text[major + 1..minor];
        if minor == self.text.len() {
            return Some(parts);
        }
        let from = self.dot(minor)?;
        (parts.patch, parts.prerelease) = self.patch(from, self.number_or_x(from)?)?;
        Some(parts)
    }

    fn dot(&self, at: usize) -> Option<usize> {
        (self.at(at) == Some(b'.')).then_some(at + 1)
    }

    /// Where a `LOOSEPLAIN` starting at `at` ends, whatever follows it.
    fn version_end(&self, at: usize) -> Option<usize> {
        let minor = self.number(self.dot(self.number(at)?)?)?;
        let patch = self.number(self.dot(minor)?)?;
        Some(self.prerelease(patch).map_or(patch, |(_, end)| end))
    }

    /// Where an `XRANGEPLAIN` starting at `at` ends, whatever follows it.
    fn xrange_end(&self, at: usize) -> Option<usize> {
        let next = |end| self.number_or_x(self.dot(end)?);
        let major = self.number_or_x(at)?;
        let Some(minor) = next(major) else {
            return Some(major);
        };
        let Some(patch) = next(minor) else {
            return Some(minor);
        };
        Some(self.prerelease(patch).map_or(patch, |(_, end)| end))
    }
}

fn is_identifier(byte: u8) -> bool {
    byte == b'-' || byte.is_ascii_alphanumeric()
}

/// npm's `BUILD`, taken out everywhere. Nothing later finds a `+` it can read.
pub(crate) fn strip_builds(set: &str) -> String {
    let mut out = String::with_capacity(set.len());
    let mut rest = set;
    while let Some(plus) = rest.find('+') {
        out.push_str(&rest[..plus]);
        let scan = Scan::new(rest, Mode::Strict);
        let end = scan.dotted(plus + 1, |at| {
            Some(scan.run(at, usize::MAX, is_identifier)).filter(|&end| end > at)
        });
        if end.is_none() {
            out.push('+');
        }
        rest = &rest[end.unwrap_or(plus + 1)..];
    }
    out + rest
}

/// npm's `COMPARATORTRIM`: the space between an operator and its version goes,
/// so `>= 1.2` reads as `>=1.2`.
pub(crate) fn trim_after_operators(set: &str, mode: Mode) -> String {
    let bounds = Scan::new(set, mode).bounds;
    let scan = |mode| Scan {
        text: set,
        mode,
        bounds,
    };
    // Whichever mode the range is read in, this one looks for either form.
    let (loose, strict) = (scan(Mode::Loose), scan(Mode::Strict));
    let skip = |at: usize, bytes: &[u8]| {
        at + usize::from(loose.at(at).is_some_and(|byte| bytes.contains(&byte)))
    };
    let mut out = String::with_capacity(set.len());
    let mut at = 0;
    while let Some(next) = set[at..].chars().next() {
        let operator = skip(skip(skip(at, b" "), b"<>"), b"=");
        let spaced = skip(operator, b" ");
        let start = loose.past_prefix(spaced);
        match loose
            .version_end(start)
            .or_else(|| strict.xrange_end(start))
        {
            Some(end) => {
                out.push_str(&set[at..operator]);
                out.push_str(&set[spaced..end]);
                at = end;
            }
            None => {
                out.push(next);
                at += next.len_utf8();
            }
        }
    }
    out
}

/// npm's `TILDETRIM`: `~ 1.2` and `~> 1.2` read as `~1.2`.
pub(crate) fn trim_after_tildes(set: &str) -> Cow<'_, str> {
    if !set.contains('~') {
        return Cow::Borrowed(set);
    }
    let mut out = String::with_capacity(set.len());
    let mut rest = set;
    while let Some(tilde) = rest.find('~') {
        out.push_str(&rest[..=tilde]);
        rest = &rest[tilde + 1..];
        let bare = rest.strip_prefix('>').unwrap_or(rest);
        rest = bare.strip_prefix(' ').unwrap_or(rest);
    }
    Cow::Owned(out + rest)
}

/// npm's `STAR`: the first `*` goes, with the operator before it.
pub(crate) fn strip_star(comp: &str) -> String {
    let Some((before, after)) = comp.split_once('*') else {
        return comp.to_string();
    };
    let before = before.strip_suffix(' ').unwrap_or(before);
    let before = before.strip_suffix('=').unwrap_or(before);
    let before = before.strip_suffix(['<', '>']).unwrap_or(before);
    format!("{before}{after}")
}

/// JavaScript's `text.split(/\s+/)`: a run of spaces separates two words, and
/// one at either end leaves an empty word there.
pub(crate) fn words(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let (word, after) = match text.split_once(' ') {
            Some((word, after)) => (word, Some(after.trim_start_matches(' '))),
            None => (text, None),
        };
        rest = after;
        Some(word)
    })
}
