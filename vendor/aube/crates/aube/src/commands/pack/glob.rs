//! The patterns of the `files` field and of ignore files. npm and pnpm read
//! them with `minimatch`, so this has the same syntax: braces, `**`, classes
//! and extended globs such as `!(*.test).js`, with a dot at the start of a name
//! matched like any other character. No pattern is an error. What doesn't parse
//! stands for itself.
//!
//! A git dependency brings its own patterns, so none of them may take forever
//! or run out of memory, which is what the limits below are for.

use std::borrow::Cow;

/// `minimatch` doesn't read a longer pattern either.
const MAX_PATTERN: usize = 64 * 1024;

/// The characters braces can expand to: `{1..1000000000}` is a short pattern.
const MAX_EXPANSION: usize = 1_000_000;

/// How deep groups can be nested, as in `minimatch`.
const MAX_DEPTH: usize = 3;

/// Whether file names differ only by case on the usual file system here.
/// npm's globs use the same default.
const CASE_INSENSITIVE: bool = cfg!(any(target_os = "macos", windows));

/// An entry of the `files` field.
pub(super) struct Glob {
    /// What the braces of the pattern expand to.
    alternatives: Vec<PathPattern>,
}

/// A pattern without braces, split at its slashes.
pub(super) struct PathPattern(Vec<Segment>);

enum Segment {
    /// `**`, any number of names.
    Globstar,
    Literal(String),
    /// Any name with this start and this end, such as `*.js`.
    Affixes(String, String),
    /// Any other name with this start.
    Pattern(String, Vec<Token>),
}

enum Token {
    Char(char),
    /// `?`
    Any,
    /// `*`
    Star,
    /// `[a-z]`
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
    /// `@(a|b)` and the like, by the character before the parenthesis.
    Group {
        kind: char,
        alternatives: Vec<Vec<Token>>,
    },
}

impl Glob {
    pub(super) fn new(pattern: &str) -> Self {
        let expanded = expand_braces(&fold_case(pattern));
        let alternatives = expanded.iter();
        Self {
            alternatives: alternatives
                .filter(|alternative| !alternative.is_empty() || pattern.is_empty())
                .map(|alternative| alternative.split('/').filter(|name| *name != "."))
                .map(PathPattern::new)
                .collect(),
        }
    }

    /// Whether the pattern matches all of `path`, which has forward slashes.
    pub(super) fn is_match(&self, path: &str) -> bool {
        let path = fold_case(path);
        let names: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
        let mut alternatives = self.alternatives.iter();
        alternatives.any(|pattern| pattern.is_match(&names, true))
    }

    /// Whether the directory `path` can hold a match or is in one. If it is a
    /// symlink, no wildcard may lead to it, so a link back up the tree can't
    /// loop.
    pub(super) fn reaches(&self, path: &str, is_symlink: bool) -> bool {
        let path = fold_case(path);
        self.alternatives.iter().any(|PathPattern(segments)| {
            let mut segments = segments.iter();
            for name in path.split('/') {
                let segment = match segments.next() {
                    None | Some(Segment::Globstar) => return !is_symlink,
                    Some(segment) => segment,
                };
                let is_literal = matches!(segment, Segment::Literal(_));
                if !segment.matches(name) || is_symlink && !is_literal {
                    return false;
                }
            }
            true
        })
    }
}

fn fold_case(text: &str) -> Cow<'_, str> {
    if CASE_INSENSITIVE {
        text.to_lowercase().into()
    } else {
        text.into()
    }
}

impl PathPattern {
    pub(super) fn new<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let names = names.filter(|name| !name.is_empty());
        Self(names.map(Segment::parse).collect())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether this matches all of the names in a path. `dir/**` matches `dir`
    /// too if that is a directory.
    pub(super) fn is_match(&self, names: &[&str], is_dir: bool) -> bool {
        let fits = |segments: &[Segment], names: &[&str]| {
            let mut pairs = segments.iter().zip(names);
            segments.len() == names.len() && pairs.all(|(segment, name)| segment.matches(name))
        };
        let mut runs = self.0.split(|segment| matches!(segment, Segment::Globstar));
        let (Some(first), Some(last)) = (runs.next(), runs.next_back()) else {
            return fits(&self.0, names);
        };
        // What is before the first `**` matches the first names, and what is
        // after the last one the last names. Each run in between is found from
        // left to right, as early as possible.
        let Some((start, rest)) = names.split_at_checked(first.len()) else {
            return false;
        };
        let contents = usize::from(last.is_empty() && !is_dir);
        let Some(end) = rest.len().checked_sub(last.len() + contents) else {
            return false;
        };
        let (mut rest, end) = rest.split_at(end);
        if !fits(first, start) || !fits(last, &end[contents..]) {
            return false;
        }
        for run in runs.filter(|run| !run.is_empty()) {
            let mut places = rest.windows(run.len());
            let Some(at) = places.position(|names| fits(run, names)) else {
                return false;
            };
            rest = &rest[at + run.len()..];
        }
        true
    }

    /// Whether this can match something in the directory with these names.
    pub(super) fn leads_into(&self, names: &[&str]) -> bool {
        let mut segments = self.0.iter();
        for name in names {
            match segments.next() {
                Some(Segment::Globstar) => return true,
                Some(segment) if segment.matches(name) => {}
                _ => return false,
            }
        }
        segments.next().is_some()
    }
}

impl Segment {
    fn parse(text: &str) -> Self {
        if text == "**" {
            return Self::Globstar;
        }
        let text: Vec<char> = text.chars().collect();
        let (mut tokens, _) = parse_tokens(&text, 0, 0).unwrap_or_default();
        let chars = |tokens: &[Token]| {
            let chars = tokens.iter().map_while(|token| match token {
                Token::Char(c) => Some(*c),
                _ => None,
            });
            chars.collect::<Vec<_>>()
        };
        let start = chars(&tokens);
        let tokens = tokens.split_off(start.len());
        let start = String::from_iter(start);
        match &tokens[..] {
            [] => Self::Literal(start),
            [Token::Star, end @ ..] if chars(end).len() == end.len() => {
                Self::Affixes(start, String::from_iter(chars(end)))
            }
            _ => Self::Pattern(start, tokens),
        }
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Globstar => true,
            Self::Literal(literal) => literal == name,
            Self::Affixes(start, end) => name
                .strip_prefix(start.as_str())
                .is_some_and(|rest| rest.ends_with(end.as_str())),
            Self::Pattern(start, tokens) => name.strip_prefix(start.as_str()).is_some_and(|rest| {
                let rest: Vec<char> = rest.chars().collect();
                starts(tokens, &rest, Starts::at_end(rest.len())).0[0]
            }),
        }
    }
}

/// Reads tokens up to the end or, in a group, up to the `|` or `)` it returns
/// the position of. `None` when the group never ends.
fn parse_tokens(text: &[char], mut at: usize, depth: usize) -> Option<(Vec<Token>, usize)> {
    let mut tokens = Vec::new();
    let mut has_groups = depth < MAX_DEPTH;
    while let Some(&c) = text.get(at) {
        if depth > 0 && matches!(c, '|' | ')') {
            return Some((tokens, at));
        }
        at += 1;
        if has_groups && matches!(c, '!' | '?' | '+' | '*' | '@') && text.get(at) == Some(&'(') {
            match parse_group(text, at + 1, depth + 1) {
                Some((alternatives, end)) => {
                    tokens.push(Token::Group {
                        kind: c,
                        alternatives,
                    });
                    at = end;
                    continue;
                }
                None if depth > 0 => return None,
                // The text ends in a group that never does, so there is no
                // group from here on.
                None => has_groups = false,
            }
        }
        tokens.push(match c {
            '?' => Token::Any,
            '*' => Token::Star,
            '[' => match parse_class(text, at) {
                Some((class, end)) => {
                    at = end;
                    class
                }
                // Without an end, the class takes that of its group along.
                None if depth > 0 => return None,
                None => {
                    has_groups = false;
                    Token::Char(c)
                }
            },
            '\\' if at < text.len() => {
                at += 1;
                Token::Char(text[at - 1])
            }
            c => Token::Char(c),
        });
    }
    (depth == 0).then_some((tokens, at))
}

/// The alternatives of the group whose content starts at `at`, and where it
/// ends.
fn parse_group(text: &[char], mut at: usize, depth: usize) -> Option<(Vec<Vec<Token>>, usize)> {
    let mut alternatives = Vec::new();
    loop {
        let (tokens, end) = parse_tokens(text, at, depth)?;
        alternatives.push(tokens);
        at = end + 1;
        if text[end] == ')' {
            return Some((alternatives, at));
        }
    }
}

/// The class whose content starts at `at`, and where it ends. `None` when it
/// has no closing bracket.
fn parse_class(text: &[char], mut at: usize) -> Option<(Token, usize)> {
    let read = |at: &mut usize| {
        *at += usize::from(text.get(*at) == Some(&'\\'));
        *at += 1;
        text.get(*at - 1).copied()
    };
    let negated = matches!(text.get(at)?, '!' | '^');
    at += usize::from(negated);
    let start = at;
    let mut ranges = Vec::new();
    // A bracket right at the start is one of the class.
    while at == start || *text.get(at)? != ']' {
        let from = read(&mut at)?;
        let is_range = text.get(at) == Some(&'-') && text.get(at + 1) != Some(&']');
        let to = if is_range {
            at += 1;
            read(&mut at)?
        } else {
            from
        };
        ranges.push((from, to));
    }
    Some((Token::Class { negated, ranges }, at + 1))
}

/// The positions in a text from which the end of a pattern matches the rest of
/// it. Going from the last token to the first with all of them, instead of
/// trying one way to match after another, keeps `*a*a*a*b` cheap.
#[derive(Clone, PartialEq)]
struct Starts(Vec<bool>);

impl Starts {
    fn at_end(len: usize) -> Self {
        let mut starts = vec![false; len + 1];
        starts[len] = true;
        Self(starts)
    }

    /// Moves every start over one item that `matches` accepts.
    fn one_before(&self, matches: impl Fn(usize) -> bool) -> Self {
        let next = self.0.iter().skip(1).enumerate();
        let moved = next.map(|(at, &is_start)| is_start && matches(at));
        Self(moved.chain([false]).collect())
    }

    fn or_any_before(mut self) -> Self {
        let mut reached = false;
        for start in self.0.iter_mut().rev() {
            reached |= *start;
            *start = reached;
        }
        self
    }

    fn or(mut self, other: &Self) -> Self {
        for (start, other) in self.0.iter_mut().zip(&other.0) {
            *start |= other;
        }
        self
    }

    fn except(mut self, other: &Self) -> Self {
        for (start, other) in self.0.iter_mut().zip(&other.0) {
            *start &= !other;
        }
        self
    }
}

/// The positions in `name` from which `tokens` lead to one of `rest`.
fn starts(tokens: &[Token], name: &[char], rest: Starts) -> Starts {
    tokens.iter().rev().fold(rest, |rest, token| match token {
        Token::Char(c) => rest.one_before(|at| name[at] == *c),
        Token::Any => rest.one_before(|_| true),
        Token::Star => rest.or_any_before(),
        Token::Class { negated, ranges } => rest.one_before(|at| {
            let mut ranges = ranges.iter();
            ranges.any(|(from, to)| (*from..=*to).contains(&name[at])) != *negated
        }),
        Token::Group { kind, alternatives } => {
            let once = |rest: &Starts| {
                alternatives
                    .iter()
                    .map(|tokens| starts(tokens, name, rest.clone()))
                    .fold(Starts(vec![false; name.len() + 1]), |all, one| all.or(&one))
            };
            let repeated = |mut rest: Starts| loop {
                let more = rest.clone().or(&once(&rest));
                if more == rest {
                    break rest;
                }
                rest = more;
            };
            match kind {
                '?' => once(&rest).or(&rest),
                '*' => repeated(rest),
                '+' => once(&repeated(rest)),
                '!' if matches!(&alternatives[..], [only] if only.is_empty()) => {
                    rest.one_before(|_| true).or_any_before()
                }
                // What follows the group counts too: `!(a).js` is any name with
                // that end, except for `a.js`.
                '!' => {
                    let excluded = once(&rest);
                    rest.or_any_before().except(&excluded)
                }
                _ => once(&rest),
            }
        }
    })
}

/// Every pattern that `pattern` stands for: `a{b,c}` is `ab` and `ac`, and
/// `{1..3}` counts. Braces that do neither stay as they are.
pub(super) fn expand_braces(pattern: &str) -> Vec<String> {
    let mut expanded = Vec::new();
    if pattern.len() > MAX_PATTERN {
        return expanded;
    }
    let mut pending = vec![pattern.to_string()];
    let mut left = MAX_EXPANSION;
    while let Some(pattern) = pending.pop() {
        let Some((before, alternatives, after)) = first_braces(&pattern) else {
            expanded.push(pattern);
            continue;
        };
        let start = pending.len();
        for alternative in alternatives {
            let next = [before, &alternative, after].concat();
            let Some(rest) = left.checked_sub(next.len() + 1) else {
                break;
            };
            left = rest;
            pending.push(next);
        }
        pending[start..].reverse();
    }
    expanded
}

type Alternatives<'a> = Box<dyn Iterator<Item = Cow<'a, str>> + 'a>;

/// The first and outermost braces to expand, with what is around them.
fn first_braces(pattern: &str) -> Option<(&str, Alternatives<'_>, &str)> {
    let mut first: Option<(usize, Vec<usize>, usize)> = None;
    let mut open: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut previous = ' ';
    let mut is_escaped = false;
    for (at, c) in pattern.char_indices() {
        match c {
            _ if is_escaped => {}
            '{' if previous != '$' => open.push((at, Vec::new())),
            ',' => {
                if let Some((_, commas)) = open.last_mut() {
                    commas.push(at);
                }
            }
            '}' => {
                let is_closed = open.last().is_some_and(|(start, commas)| {
                    !commas.is_empty() || sequence(&pattern[start + 1..at]).is_some()
                });
                if is_closed
                    && let Some((start, commas)) = open.pop()
                    && first.as_ref().is_none_or(|first| start < first.0)
                {
                    first = Some((start, commas, at));
                }
            }
            _ => {}
        }
        is_escaped = c == '\\' && !is_escaped;
        previous = c;
    }
    let (start, commas, end) = first?;
    let alternatives: Alternatives = if commas.is_empty() {
        Box::new(sequence(&pattern[start + 1..end])?.map(Cow::Owned))
    } else {
        let starts = std::iter::once(start).chain(commas.clone());
        let ends = commas.into_iter().chain([end]);
        Box::new(starts.zip(ends).map(|(a, b)| pattern[a + 1..b].into()))
    };
    Some((&pattern[..start], alternatives, &pattern[end + 1..]))
}

/// What `1..3`, `01..10..3` or `a..e` counts.
fn sequence(text: &str) -> Option<impl Iterator<Item = String> + use<>> {
    let parts: Vec<&str> = text.split("..").collect();
    let (first, last, step) = match parts[..] {
        [first, last] => (first, last, 1),
        [first, last, step] => (first, last, step.parse::<i64>().ok()?.unsigned_abs().max(1)),
        _ => return None,
    };
    let letter = |part: &str| match part.as_bytes() {
        [letter] if letter.is_ascii_alphabetic() => Some(i64::from(*letter)),
        _ => None,
    };
    let letters = letter(first).zip(letter(last));
    let (from, to) = match letters {
        Some(letters) => letters,
        None => (first.parse().ok()?, last.parse().ok()?),
    };
    let is_padded = parts.iter().any(|part| {
        let digits = part.trim_start_matches('-');
        digits.len() > 1 && digits.starts_with('0')
    });
    let width = if is_padded {
        first.len().max(last.len())
    } else {
        0
    };
    let numbers = (0..=i64::abs_diff(from, to) / step).map(move |index| {
        let offset = (index * step).cast_signed();
        if from <= to {
            from.wrapping_add(offset)
        } else {
            from.wrapping_sub(offset)
        }
    });
    Some(numbers.map(move |number| match u8::try_from(number) {
        Ok(letter) if letters.is_some() => char::from(letter).to_string(),
        _ => format!("{number:0width$}"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row is what `minimatch` 10 says with `dot: true`.
    #[test]
    fn a_pattern_matches_what_minimatch_matches() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("lib", &["lib"], &["lib/a", "libs"]),
            ("*", &["a", ".a"], &["a/b"]),
            ("a?c", &["abc", "a.c"], &["ac", "abbc"]),
            ("a**b", &["ab", "axb"], &["a/b"]),
            ("a/**/b", &["a/b", "a/x/b", "a/x/.y/b"], &["ab", "a/x/c"]),
            ("**/*.js", &["a.js", "x/y/.a.js"], &["a.jsx"]),
            // Classes.
            ("[a-c]", &["a", "c"], &["d", "-"]),
            ("[!a-c]", &["d"], &["a"]),
            ("[]a-]", &["]", "a", "-"], &["b"]),
            ("[\\]x]", &["]", "x"], &["\\"]),
            ("[c-a]", &[], &["a", "b", "c", "-"]),
            // Extended globs.
            ("!(*.test).js", &["a.js", ".js"], &["a.test.js", "a.ts"]),
            ("!(a|b)", &["c", "ab"], &["a", "b"]),
            ("a!(b)c", &["ac", "abbc"], &["abc"]),
            ("!(a)!(b)", &["b", "ab"], &["a", "a/b"]),
            ("@(!(a)b|c)d", &["bd", "abbd", "cd"], &["abd", "d"]),
            ("a!()c", &["abc", "aac"], &["ac"]),
            ("@(a|b*)", &["a", "b", "bc"], &["ab"]),
            ("a?(b)", &["a", "ab"], &["abb"]),
            ("a*(b|cd)", &["a", "abcdb"], &["abc"]),
            ("a+(b|cd)", &["ab", "acdcd"], &["a"]),
            (
                "*.@(test|spec).?(c|m)js",
                &["a.test.js", "b.spec.mjs"],
                &["a.js"],
            ),
            // Braces.
            ("{a,b/c}.js", &["a.js", "b/c.js"], &["b.js"]),
            ("a{,.min}.js", &["a.js", "a.min.js"], &["a..js"]),
            ("{a,b{c,d}}", &["a", "bc", "bd"], &["b"]),
            ("f{1..3}", &["f1", "f3"], &["f0", "f4", "f1..3"]),
            ("f{08..12..2}", &["f08", "f12"], &["f8", "f09"]),
            ("{c..a}", &["a", "c"], &["d"]),
            // What doesn't parse.
            ("{a}", &["{a}"], &["a"]),
            ("{a{b,c}", &["{ab", "{ac"], &["ab"]),
            ("a}", &["a}"], &["a"]),
            ("[a", &["[a"], &["a"]),
            ("[@(a|b)", &["[@(a|b)"], &["[a"]),
            ("@(a|[b)", &["@(a|[b)"], &["a", "[b"]),
            ("*(a", &["(a", "x(a"], &["a"]),
            ("@(a)*(b", &["a(b", "ax(b"], &["b", "@(a)(b"]),
            ("\\*\\{a,b}", &["*{a,b}"], &["x{a,b}", "*a"]),
        ];
        for (pattern, matched, others) in cases {
            let glob = Glob::new(pattern);
            for name in *matched {
                assert!(glob.is_match(name), "{pattern} has to match {name}");
            }
            for name in *others {
                assert!(!glob.is_match(name), "{pattern} can't match {name}");
            }
        }
    }

    #[test]
    fn only_a_directory_that_can_hold_a_match_is_read() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("lib/*.js", &["lib"], &["lib/assets", "src"]),
            ("lib/*", &["lib/assets", "lib/assets/img"], &["src"]),
            ("*/a/*.js", &["lib", "lib/a"], &["lib/b", "lib/a/b"]),
            ("a/**/*.js", &["a", "a/b/c"], &["b"]),
            ("{lib,src/a}", &["lib/b", "src", "src/a/b"], &["src/b"]),
        ];
        for (pattern, read, others) in cases {
            let glob = Glob::new(pattern);
            for dir in *read {
                assert!(glob.reaches(dir, false), "{pattern} has to read {dir}");
            }
            for dir in *others {
                assert!(!glob.reaches(dir, false), "{pattern} can't read {dir}");
            }
        }
    }

    #[test]
    fn no_pattern_takes_forever() {
        let name = "a".repeat(200);
        for part in ["*a", "*(a|aa)", "!(b)", "+(a|+(a|+(a)))", "**/"] {
            assert!(!Glob::new(&format!("{}b", part.repeat(50))).is_match(&name));
        }
        for part in ["{", "{a,", "{a,b}", "[", "@(", "*(a|", "\\"] {
            assert!(!Glob::new(&part.repeat(5000)).is_match(&name));
        }
        assert!(Glob::new("{1..9999999999}").is_match("7"));
        assert!(Glob::new(&"{a,b}".repeat(60)).is_match(&"a".repeat(60)));
    }
}
