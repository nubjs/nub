//! Ported from pnpm 12's `workspace-projects-filter` crate (`glob.rs`)
//! with its tests, plus the extended globs npm and pnpm 11 read.
//!
//! The one path glob of a workspace: a `--filter` directory selector
//! ([`DirGlob`], upstream's `micromatch.isMatch(dir, pattern)`) and the
//! patterns that name its members ([`PathGlob`]).
//!
//! Four wildcards are supported: `*` matches any run of characters within
//! a single path segment, `**` matches any number of whole segments
//! (including zero), `?` matches exactly one character, and `[abc]` /
//! `[a-c]` matches one character from a set. `@(a|b)`, `?(a|b)`, `*(a|b)`,
//! `+(a|b)` and `!(a|b)` match one, at most one, any number, at least one
//! and anything but one of their alternatives, within a segment.
//!
//! A leading `^` negates a set; a leading `!` does not, because micromatch's
//! picomatch backend reads it as an ordinary member. A candidate equal to the
//! pattern always matches, which is how picomatch keeps a directory whose name
//! contains `[`, `{` or another metacharacter selectable by its own path.
//!
//! `{a,b}` selects either alternative. Alternatives nest, may span `/`,
//! and combine with the wildcards above. Braces holding no top-level comma
//! are literal, except `{x..y}`, which picomatch turns into the character
//! class `[x-y]` rather than expanding a range. A `..` anywhere in a group
//! makes the whole of it one class: every endpoint joins, and so does each
//! comma, as a member of its own. Only single characters are read that way,
//! so `{foo..bar}` stays text where upstream reads `{ab..cd}` as a class, and
//! `{../a,b}` holds two alternatives. An alternative opening with `**` is
//! matched as an ordinary globstar segment; picomatch drops its leading-dot
//! guard and its match-nothing case in that one position.
//!
//! What matches a segment's leading `.` is the caller's to say ([`Dots`]); no
//! wildcard ever stands for `.` or `..`. A directory selector follows
//! micromatch's default `dot: false`, which exempts a character class:
//! `[.]hidden` and `[a-z.]hidden` select `.hidden`, `?hidden` does not.
//! Upstream drops that guard for a wildcard written inside a brace
//! alternative, so `{*,x}` selects `.hidden` there and not here.
//!
//! Both the pattern and the candidate are normalized the same way before
//! matching: backslashes become `/` and a trailing `/` is stripped. This
//! mirrors upstream's pattern `replace(/\\/g, '/')` together with
//! micromatch's separator handling, which treats `\` in the candidate as a
//! path separator too — so a Windows `ProjectRootDir` rendered with
//! backslashes by [`PathBuf::to_string_lossy`](std::path::PathBuf) still
//! matches.

use std::collections::BTreeSet;

/// What in a pattern matches a name's leading `.`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dots {
    /// A `.` and nothing else, as in npm and pnpm 12.
    Spelled,
    /// A character class too, as in micromatch.
    SpelledOrClass,
    /// Any wildcard.
    Match,
}

/// A path pattern with no braces left in it.
pub(crate) struct PathGlob {
    pub(crate) segments: Vec<Segment>,
}

impl PathGlob {
    /// One glob per brace alternative of `pattern`, and none when a `{` is
    /// left open, which picomatch compiles to a pattern matching nothing.
    pub(crate) fn alternatives(pattern: &str) -> Vec<PathGlob> {
        if has_unmatched_open_brace(pattern) {
            return Vec::new();
        }
        expand_braces(pattern)
            .iter()
            .map(|alternative| PathGlob::new(alternative))
            .collect()
    }

    /// `pattern` read with its braces already expanded. A `/` inside a
    /// character class, as in `[^/]*`, separates nothing.
    pub(crate) fn new(pattern: &str) -> PathGlob {
        let names = match pattern {
            "" => Vec::new(),
            pattern => split_top_level(pattern, &['/']),
        };
        PathGlob {
            segments: names.iter().map(|name| Segment::parse(name)).collect(),
        }
    }

    pub(crate) fn is_match(&self, candidate: &str, dots: Dots) -> bool {
        match_segments(&self.segments, &parts(candidate), dots)
    }
}

/// The names in a path, none for the empty one.
fn parts(path: &str) -> Vec<&str> {
    if path.is_empty() {
        return Vec::new();
    }
    path.split('/').collect()
}

/// A directory glob parsed once and matched against many candidate paths.
/// The [module documentation](self) describes the syntax it accepts.
pub(crate) struct DirGlob {
    normalized: String,
    alternatives: Vec<PathGlob>,
}

impl DirGlob {
    pub(crate) fn new(pattern: &str) -> Self {
        let normalized = normalize(pattern);
        DirGlob {
            alternatives: PathGlob::alternatives(&normalized),
            normalized,
        }
    }

    /// Whether `candidate` matches this glob.
    pub(crate) fn is_match(&self, candidate: &str) -> bool {
        let candidate = normalize(candidate);
        candidate == self.normalized
            || self
                .alternatives
                .iter()
                .any(|glob| glob.is_match(&candidate, Dots::SpelledOrClass))
    }
}

/// Normalize a glob pattern or candidate path: backslashes to `/`, then
/// a single trailing `/` stripped.
fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    match path.strip_suffix('/') {
        Some(stripped) => stripped.to_string(),
        None => path,
    }
}

/// Whether a `{` in `pattern` is left open. picomatch compiles such a
/// pattern to a regex that matches nothing, so the exact-text shortcut in
/// [`DirGlob::is_match`] is all that is left of it: no alternative it could
/// expand to says the same thing.
fn has_unmatched_open_brace(pattern: &str) -> bool {
    pattern.contains('{') && brace_spans(&pattern.chars().collect::<Vec<_>>()).unmatched_open
}

/// The most alternatives a pattern may expand to. Past this cap the braces
/// stay literal, which bounds both the patterns held at once and the work a
/// selector such as `{a,b}{a,b}{a,b}...` can ask for.
const MAX_ALTERNATIVES: usize = 1024;

/// The deepest brace nesting a pattern may use before its braces are taken
/// as literal text. Real selectors nest a level or two; the limit keeps
/// [`expand_braces`] from recursing arbitrarily deep on a malformed one.
const MAX_BRACE_DEPTH: usize = 32;

/// Expand `{a,b}` alternatives into the patterns they stand for. A pattern
/// without an expandable group, or one whose expansion is refused by
/// [`expand_alternatives`], yields itself.
pub(crate) fn expand_braces(pattern: &str) -> Vec<String> {
    expand_alternatives(pattern).unwrap_or_else(|| vec![pattern.to_string()])
}

/// The patterns `pattern` stands for, or `None` when expanding it would
/// pass [`MAX_ALTERNATIVES`] or [`MAX_BRACE_DEPTH`]. Refusal propagates out
/// of a nested group, so an alternative too wide to expand takes the whole
/// pattern with it rather than leaving its siblings selectable.
///
/// One left-to-right pass carries a growing set of prefixes, so the pattern
/// is scanned once however many groups it holds. Rescanning it per group
/// would be quadratic, and a single-branch group such as `{a..c}` would
/// never reach the cap that otherwise bounds the work.
fn expand_alternatives(pattern: &str) -> Option<Vec<String>> {
    if !pattern.contains('{') {
        return Some(vec![pattern.to_string()]);
    }
    let chars: Vec<char> = pattern.chars().collect();
    let spans = brace_spans(&chars);
    if spans.max_depth > MAX_BRACE_DEPTH {
        return None;
    }

    let mut expanded = vec![String::new()];
    let mut literal_start = 0;
    while let Some(group) = next_brace_group(&chars, &spans, literal_start) {
        let mut branches = Vec::new();
        for alternative in &group.alternatives {
            // An alternative may hold groups of its own. Nesting is capped
            // above, so this recursion is bounded.
            branches.extend(expand_alternatives(alternative)?);
            // Applying the cap as the branches accumulate refuses a group of
            // many wide alternatives before it holds every one of them.
            if expanded.len() * branches.len() > MAX_ALTERNATIVES {
                return None;
            }
        }
        let literal: String = chars[literal_start..group.start].iter().collect();
        expanded = join_branches(&expanded, &literal, &branches);
        literal_start = group.close + 1;
    }

    let tail: String = chars[literal_start..].iter().collect();
    for alternative in &mut expanded {
        alternative.push_str(&tail);
    }
    Some(expanded)
}

/// A brace group that stands for something other than its own text.
struct BraceGroup {
    start: usize,
    close: usize,
    alternatives: Vec<String>,
}

/// The first expandable group at or after `from`. Braces inside a bracket
/// expression, braces left open, and braces holding no top-level comma are
/// all ordinary text, so the scan continues past them.
fn next_brace_group(chars: &[char], spans: &BraceSpans, from: usize) -> Option<BraceGroup> {
    let mut index = from;
    while index < chars.len() {
        if chars[index] == '[' {
            index = bracket_end(chars, &spans.next_close_bracket, index + 1).unwrap_or(index + 1);
            continue;
        }
        let Some(close) = (chars[index] == '{').then(|| spans.closes[index]).flatten() else {
            index += 1;
            continue;
        };
        let content: String = chars[index + 1..close].iter().collect();
        if let Some(alternatives) = brace_alternatives(&content) {
            return Some(BraceGroup {
                start: index,
                close,
                alternatives,
            });
        }
        // The braces are literal, but a group nested inside them still
        // expands: picomatch reads `{{a,b}}` as a literal `{`, the group,
        // and a literal `}`.
        index += 1;
    }
    None
}

/// Every prefix, followed by `literal` and one of `branches`.
fn join_branches(prefixes: &[String], literal: &str, branches: &[String]) -> Vec<String> {
    let mut joined = Vec::with_capacity(prefixes.len() * branches.len());
    for prefix in prefixes {
        for branch in branches {
            joined.push(format!("{prefix}{literal}{branch}"));
        }
    }
    joined
}

/// What a brace group's `content` stands for, or `None` when it is
/// ordinary text.
fn brace_alternatives(content: &str) -> Option<Vec<String>> {
    let alternatives = split_top_level(content, &[',']);
    if !content.contains("..") || split_top_level(content, &['.', '.']).len() < 2 {
        return (alternatives.len() > 1).then_some(alternatives);
    }
    // A `..` anywhere makes the whole group one character class, and each
    // comma joins it as a member of its own rather than separating
    // alternatives.
    let mut members = vec![",".to_string(); alternatives.len() - 1];
    for alternative in &alternatives {
        let endpoints = split_top_level(alternative, &['.', '.']);
        members.extend(
            endpoints
                .into_iter()
                .filter(|endpoint| !endpoint.is_empty()),
        );
    }
    // picomatch builds the class only from members it can order. One of
    // several characters would leave the rest as stray members of a class
    // that selects them one at a time, so it is no range: the group splits at
    // its commas, as npm reads `{../a,b}`, and without one it stays text.
    if members.is_empty() || members.iter().any(|member| member.chars().count() != 1) {
        return (alternatives.len() > 1).then_some(alternatives);
    }
    members.sort();
    // A `^` first in the class would negate it and a `]` would close it
    // early. picomatch escapes both and keeps them members; this syntax has
    // no escape, so leave the group as text rather than misread it.
    if members[0] == "^" || members.iter().any(|member| member == "]") {
        return None;
    }
    Some(vec![format!("[{}]", members.join("-"))])
}

/// Split `content` on every `separator` outside a nested brace group or a
/// bracket expression. A separator within a nested group belongs to that
/// group, so `{{a,b}}` holds one alternative rather than two.
fn split_top_level(content: &str, separator: &[char]) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    let spans = brace_spans(&chars);
    let brackets = &spans.next_close_bracket;
    let mut parts = Vec::new();
    let mut part_start = 0;
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '[' => index = bracket_end(&chars, brackets, index + 1).unwrap_or(index + 1),
            '{' => index = spans.closes[index].map_or(index + 1, |close| close + 1),
            _ if chars[index..].starts_with(separator) => {
                parts.push(chars[part_start..index].iter().collect());
                index += separator.len();
                part_start = index;
            }
            _ => index += 1,
        }
    }
    parts.push(chars[part_start..].iter().collect());
    parts
}

/// Where a pattern's brace groups begin and end.
struct BraceSpans {
    /// For each `{`, the index of the `}` that closes it.
    closes: Vec<Option<usize>>,
    /// The [`next_close_brackets`] table for the whole pattern.
    next_close_bracket: Vec<Option<usize>>,
    /// Whether any `{` is left open.
    unmatched_open: bool,
    /// The deepest nesting any group reaches.
    max_depth: usize,
}

/// Locate every brace group in one pass. Scanning once keeps a pattern of
/// many unterminated `{` or `[` linear rather than rescanning the tail for
/// each of them, and leaves no recursion for a deeply nested selector to
/// overflow.
fn brace_spans(chars: &[char]) -> BraceSpans {
    let next_close_bracket = next_close_brackets(chars);
    let mut closes = vec![None; chars.len()];
    let mut open = Vec::new();
    let mut max_depth = 0;
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '[' => {
                index = bracket_end(chars, &next_close_bracket, index + 1).unwrap_or(index + 1);
                continue;
            }
            '{' => {
                open.push(index);
                max_depth = max_depth.max(open.len());
            }
            '}' => {
                if let Some(start) = open.pop() {
                    closes[start] = Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    BraceSpans {
        closes,
        next_close_bracket,
        unmatched_open: !open.is_empty(),
        max_depth,
    }
}

/// One `/`-delimited part of a pattern.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Segment {
    /// `**`, which spans whole segments rather than characters.
    Globstar,
    /// A name with no wildcard in it, `.` and `..` included.
    Literal(String),
    Tokens(Vec<Token>),
}

impl Segment {
    fn parse(segment: &str) -> Self {
        if segment == "**" {
            return Segment::Globstar;
        }
        let chars: Vec<char> = segment.chars().collect();
        let tokens = parse_tokens(&chars);
        if tokens
            .iter()
            .all(|token| matches!(token, Token::Char(CharPattern::Literal(_))))
        {
            return Segment::Literal(segment.to_string());
        }
        Segment::Tokens(tokens)
    }

    /// Whether this segment, `**` aside, matches the one name `name`.
    pub(crate) fn matches(&self, name: &str, dots: Dots) -> bool {
        match self {
            Segment::Globstar => false,
            Segment::Literal(literal) => literal == name,
            Segment::Tokens(tokens) => tokens_match(tokens, name, dots),
        }
    }
}

fn parse_tokens(chars: &[char]) -> Vec<Token> {
    let brackets = next_close_brackets(chars);
    let mut tokens = Vec::with_capacity(chars.len());
    let mut index = 0;
    while let Some(&character) = chars.get(index) {
        if let Some((group, next)) = Token::parse_group(chars, &brackets, index) {
            tokens.push(group);
            index = next;
            continue;
        }
        index += 1;
        tokens.push(match character {
            '*' => Token::Star,
            '?' => Token::Char(CharPattern::Any),
            '[' => match CharClass::parse(chars, &brackets, index) {
                Some((class, next)) => {
                    index = next;
                    Token::Char(CharPattern::Class(class))
                }
                None => Token::Char(CharPattern::Literal('[')),
            },
            literal => Token::Char(CharPattern::Literal(literal)),
        });
    }
    tokens
}

/// One element of a parsed pattern segment.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Token {
    /// `*`: any (possibly empty) run of characters.
    Star,
    Char(CharPattern),
    /// An extended glob, `@(a|b)` and its kin.
    Group(GroupKind, Vec<Vec<Token>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupKind {
    One,
    AtMostOne,
    AnyNumber,
    AtLeastOne,
    AnythingBut,
}

impl Token {
    /// The extended glob opening at `start` and the index past its `)`.
    /// `None` when there is none, or its `)` is missing and the text stands
    /// for itself.
    fn parse_group(
        chars: &[char],
        brackets: &[Option<usize>],
        start: usize,
    ) -> Option<(Token, usize)> {
        let kind = match chars[start] {
            '@' => GroupKind::One,
            '?' => GroupKind::AtMostOne,
            '*' => GroupKind::AnyNumber,
            '+' => GroupKind::AtLeastOne,
            '!' => GroupKind::AnythingBut,
            _ => return None,
        };
        if chars.get(start + 1) != Some(&'(') {
            return None;
        }
        let mut depth = 0;
        let mut alternatives = Vec::new();
        let mut from = start + 2;
        let mut index = from;
        while let Some(&character) = chars.get(index) {
            match character {
                '[' => {
                    index = bracket_end(chars, brackets, index + 1).unwrap_or(index + 1);
                    continue;
                }
                '(' => depth += 1,
                ')' if depth == 0 => {
                    alternatives.push(parse_tokens(&chars[from..index]));
                    return Some((Token::Group(kind, alternatives), index + 1));
                }
                ')' => depth -= 1,
                '|' if depth == 0 => {
                    alternatives.push(parse_tokens(&chars[from..index]));
                    from = index + 1;
                }
                _ => {}
            }
            index += 1;
        }
        None
    }
}

/// A pattern element that consumes exactly one character.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CharPattern {
    /// `?`
    Any,
    Literal(char),
    Class(CharClass),
}

impl CharPattern {
    fn matches(&self, character: char) -> bool {
        match self {
            CharPattern::Any => true,
            CharPattern::Literal(literal) => *literal == character,
            CharPattern::Class(class) => class.matches(character),
        }
    }
}

/// A `[...]` bracket expression.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CharClass {
    negated: bool,
    members: Vec<ClassMember>,
}

#[derive(Debug, PartialEq, Eq)]
enum ClassMember {
    Char(char),
    Range(char, char),
}

impl CharClass {
    /// Parse the bracket expression whose `[` sits just before `start`,
    /// returning it with the index past its `]`. An unterminated `[` has no
    /// class, and picomatch then treats the `[` as a literal character.
    fn parse(
        chars: &[char],
        next_close_bracket: &[Option<usize>],
        start: usize,
    ) -> Option<(Self, usize)> {
        let past_close = bracket_end(chars, next_close_bracket, start)?;
        let close = past_close - 1;
        let mut index = start;
        let negated = chars[index] == '^';
        if negated {
            index += 1;
        }
        let mut members = Vec::new();
        // A `]` in the first position is a member, not the terminator.
        if chars[index] == ']' {
            members.push(ClassMember::Char(']'));
            index += 1;
        }
        while index < close {
            // `a-c` is a range; a `-` that ends the expression is a member.
            match chars.get(index + 1) {
                Some('-') if index + 2 < close => {
                    members.push(ClassMember::Range(chars[index], chars[index + 2]));
                    index += 3;
                }
                _ => {
                    members.push(ClassMember::Char(chars[index]));
                    index += 1;
                }
            }
        }
        Some((CharClass { negated, members }, past_close))
    }

    fn matches(&self, character: char) -> bool {
        let contains = self.members.iter().any(|member| match *member {
            ClassMember::Char(member) => member == character,
            ClassMember::Range(start, end) => (start..=end).contains(&character),
        });
        contains != self.negated
    }
}

/// For each index, the next `]` at or after it, so the end of a bracket
/// expression is a lookup rather than a scan of the tail.
fn next_close_brackets(chars: &[char]) -> Vec<Option<usize>> {
    let mut table = vec![None; chars.len()];
    let mut next = None;
    for index in (0..chars.len()).rev() {
        if chars[index] == ']' {
            next = Some(index);
        }
        table[index] = next;
    }
    table
}

/// The index just past the `]` closing the bracket expression opened just
/// before `start`, or `None` when it is unterminated. A `^` and then a `]`
/// right after the `[` are part of the expression rather than its end.
/// `next_close_bracket` is a [`next_close_brackets`] table, which makes this
/// a lookup rather than a scan.
fn bracket_end(
    chars: &[char],
    next_close_bracket: &[Option<usize>],
    start: usize,
) -> Option<usize> {
    let mut index = start;
    if chars.get(index) == Some(&'^') {
        index += 1;
    }
    if chars.get(index) == Some(&']') {
        index += 1;
    }
    next_close_bracket
        .get(index)
        .copied()
        .flatten()
        .map(|close| close + 1)
}

/// Whether a `**` may stand for a directory called `name`.
pub(crate) fn globstar_spans(name: &str, dots: Dots) -> bool {
    match dots {
        Dots::Spelled | Dots::SpelledOrClass => !name.starts_with('.'),
        Dots::Match => !matches!(name, "." | ".."),
    }
}

fn match_segments(pattern: &[Segment], candidate: &[&str], dots: Dots) -> bool {
    match pattern.split_first() {
        None => candidate.is_empty(),
        Some((Segment::Globstar, rest)) => (0..=candidate.len())
            .take_while(|&skip| skip == 0 || globstar_spans(candidate[skip - 1], dots))
            .any(|skip| match_segments(rest, &candidate[skip..], dots)),
        Some((segment, rest)) => candidate.split_first().is_some_and(|(head, tail)| {
            segment.matches(head, dots) && match_segments(rest, tail, dots)
        }),
    }
}

/// Match a single pattern segment against a single name, by the set of
/// positions each token can end at: one pass however many `*` and nested
/// groups the segment holds, with nothing to backtrack over.
fn tokens_match(pattern: &[Token], name: &str, dots: Dots) -> bool {
    let name = Name {
        chars: name.chars().collect(),
        hidden: !globstar_spans(name, dots),
        class_opens: dots == Dots::SpelledOrClass,
    };
    name.ends(pattern, &BTreeSet::from([0]))
        .contains(&name.chars.len())
}

struct Name {
    chars: Vec<char>,
    /// The name's leading `.` must be spelled out.
    hidden: bool,
    /// A character class may stand for that `.` as well.
    class_opens: bool,
}

impl Name {
    /// Where `tokens` can end, started from any of `starts`.
    fn ends(&self, tokens: &[Token], starts: &BTreeSet<usize>) -> BTreeSet<usize> {
        tokens.iter().fold(starts.clone(), |starts, token| {
            self.token_ends(token, &starts)
        })
    }

    fn token_ends(&self, token: &Token, starts: &BTreeSet<usize>) -> BTreeSet<usize> {
        let len = self.chars.len();
        // A wildcard cannot even stand beside a dot it may not match.
        let open = |at: &usize| *at > 0 || !self.hidden;
        match token {
            Token::Star => match starts.iter().find(|at| open(at)) {
                Some(&first) => (first..=len).collect(),
                None => BTreeSet::new(),
            },
            Token::Char(pattern) => starts
                .iter()
                .filter(|&&at| at < len && pattern.matches(self.chars[at]))
                .filter(|&at| match pattern {
                    CharPattern::Literal(_) => true,
                    CharPattern::Class(_) => self.class_opens || open(at),
                    CharPattern::Any => open(at),
                })
                .map(|at| at + 1)
                .collect(),
            Token::Group(GroupKind::AnythingBut, alternatives) => starts
                .iter()
                .filter(|&at| open(at))
                .flat_map(|&at| {
                    let refused = self.any_ends(alternatives, &BTreeSet::from([at]));
                    (at..=len).filter(move |end| !refused.contains(end))
                })
                .collect(),
            Token::Group(kind, alternatives) => {
                let mut ends = self.any_ends(alternatives, starts);
                if matches!(kind, GroupKind::AnyNumber | GroupKind::AtLeastOne) {
                    loop {
                        let more = self.any_ends(alternatives, &ends);
                        if more.is_subset(&ends) {
                            break;
                        }
                        ends.extend(more);
                    }
                }
                if matches!(kind, GroupKind::AnyNumber | GroupKind::AtMostOne) {
                    ends.extend(starts);
                }
                ends
            }
        }
    }

    fn any_ends(&self, alternatives: &[Vec<Token>], starts: &BTreeSet<usize>) -> BTreeSet<usize> {
        alternatives
            .iter()
            .flat_map(|tokens| self.ends(tokens, starts))
            .collect()
    }
}

#[cfg(test)]
mod tests;
