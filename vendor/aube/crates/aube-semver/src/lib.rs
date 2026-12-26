// Ported from npm's `semver` 7.8.6 (https://github.com/npm/node-semver),
// whose notice follows. A copy is in vendor/aube/licenses/npm-semver-LICENSE.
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

//! Version ranges read and matched exactly as npm's `semver` package (7.x)
//! reads and matches them, strict or `loose`. npm and pnpm pick dependency
//! versions in loose mode, which also reads `1.02.3` and `1.2.3beta`; strict
//! mode is `semver.validRange`'s default. Prereleases follow npm's default
//! (`includePrerelease: false`) except in [`Range::parse_for_engines`].
//!
//! The `node-semver` crate disagrees with npm on ranges real manifests use:
//! it reads `<=11` as `<=11.0.0-0` where npm reads `<12.0.0-0`, it treats two
//! comparators that cannot both hold (`>=2 <1`) as alternatives rather than
//! an empty set, it drops the comparator before a comma, and it accepts
//! leading zeros (`1.02.3`) strict npm rejects. Each of those picks a
//! version npm, pnpm and yarn would not, with no error.
//!
//! So this is a port of npm's own algorithm rather than a grammar of its
//! own: the same tokens, scanned as npm's regular expressions match them
//! (`scan`), the same rewrite passes in the same order, and comparators kept
//! as a list per `||` set, every one of which must hold. Arithmetic that npm
//! does in floating point is checked here; a result past
//! `Number.MAX_SAFE_INTEGER` is a range npm rejects, so it is rejected, never
//! wrapped.

use std::cmp::Ordering;
use std::fmt;

mod scan;

use scan::{Parts, Scan, is_js_space, words};

const MAX_LENGTH: usize = 256;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// JavaScript's `s.trim()`, which is how npm trims a range before reading
/// it. Trim a spec with this, never `str::trim`, before handing it here.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// npm's `loose` option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Strict,
    Loose,
}

/// One dot-separated prerelease identifier. A numeric one keeps its digits
/// without leading zeros (loose mode reads `01` as `1`, as npm does), so any
/// length compares exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Identifier {
    Numeric(String),
    Alphanumeric(String),
}

impl Identifier {
    fn parse(id: &str) -> Self {
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
            let digits = id.trim_start_matches('0');
            Identifier::Numeric(if digits.is_empty() { "0" } else { digits }.to_string())
        } else {
            Identifier::Alphanumeric(id.to_string())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Identifier::Numeric(s) | Identifier::Alphanumeric(s) => s,
        }
    }
}

impl Ord for Identifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Identifier::Numeric(a), Identifier::Numeric(b)) => {
                a.len().cmp(&b.len()).then_with(|| a.cmp(b))
            }
            (Identifier::Numeric(_), Identifier::Alphanumeric(_)) => Ordering::Less,
            (Identifier::Alphanumeric(_), Identifier::Numeric(_)) => Ordering::Greater,
            (Identifier::Alphanumeric(a), Identifier::Alphanumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Identifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A version as npm's `new SemVer(v)` reads it. Build metadata is dropped,
/// since nothing compares it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    prerelease: Vec<Identifier>,
}

impl Version {
    /// `None` wherever npm's `semver.valid` returns `null`: leading zeros,
    /// a part past `Number.MAX_SAFE_INTEGER`, more than 256 characters.
    pub fn parse(version: &str) -> Option<Self> {
        Self::parse_in(version, Mode::Strict)
    }

    /// `semver.valid(version, { loose: true })`.
    pub fn parse_loose(version: &str) -> Option<Self> {
        Self::parse_in(version, Mode::Loose)
    }

    fn parse_in(version: &str, mode: Mode) -> Option<Self> {
        // npm measures the text before it trims it.
        Self::from_scan(version, Scan::new(js_trim(version), mode).version()?)
    }

    /// The version `text` was scanned as, unless npm then throws on it.
    fn from_scan(text: &str, parts: Parts) -> Option<Self> {
        if text.encode_utf16().count() > MAX_LENGTH {
            return None;
        }
        let part = |n: &str| n.parse().ok().filter(|n| *n <= MAX_SAFE_INTEGER);
        Some(Version::from_parts(
            part(parts.major)?,
            part(parts.minor)?,
            part(parts.patch)?,
            parts.prerelease,
        ))
    }

    /// A version some other parser already read: its numbers, and the dotted
    /// text after its `-` (empty for a release).
    pub fn from_parts(major: u64, minor: u64, patch: u64, prerelease: &str) -> Self {
        Version {
            major,
            minor,
            patch,
            prerelease: prerelease
                .split('.')
                .filter(|id| !id.is_empty())
                .map(Identifier::parse)
                .collect(),
        }
    }

    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }

    fn same_release(&self, other: &Self) -> bool {
        (self.major, self.minor, self.patch) == (other.major, other.minor, other.patch)
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => self.prerelease.cmp(&other.prerelease),
                },
            )
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (i, id) in self.prerelease.iter().enumerate() {
            f.write_str(if i == 0 { "-" } else { "." })?;
            f.write_str(id.as_str())?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

impl Op {
    fn as_str(self) -> &'static str {
        match self {
            Op::Eq => "",
            Op::Gt => ">",
            Op::Gte => ">=",
            Op::Lt => "<",
            Op::Lte => "<=",
        }
    }
}

struct NotAComparator;

/// One comparator; `None` is npm's `ANY`, the empty comparator.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Comparator(Option<(Op, Version)>);

impl Comparator {
    /// `Err` for text that is no comparator, and `Ok(None)` for one holding a
    /// version npm throws on: loose mode drops the first and rejects the range
    /// over the second.
    fn parse(comp: &str, mode: Mode) -> Result<Option<Self>, NotAComparator> {
        if comp.is_empty() {
            return Ok(Some(Comparator(None)));
        }
        let (op, version) = operator(comp);
        let parts = Scan::new(version, mode).version().ok_or(NotAComparator)?;
        let op = match op {
            "" | "=" => Op::Eq,
            ">" => Op::Gt,
            ">=" => Op::Gte,
            "<" => Op::Lt,
            _ => Op::Lte,
        };
        Ok(Version::from_scan(version, parts).map(|version| Comparator(Some((op, version)))))
    }

    fn test(&self, version: &Version) -> bool {
        let Some((op, bound)) = &self.0 else {
            return true;
        };
        let ord = version.cmp(bound);
        match op {
            Op::Eq => ord == Ordering::Equal,
            Op::Gt => ord == Ordering::Greater,
            Op::Gte => ord != Ordering::Less,
            Op::Lt => ord == Ordering::Less,
            Op::Lte => ord != Ordering::Greater,
        }
    }

    fn is_null_set(&self) -> bool {
        self.to_string() == "<0.0.0-0"
    }
}

impl fmt::Display for Comparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            None => Ok(()),
            Some((op, version)) => write!(f, "{}{version}", op.as_str()),
        }
    }
}

/// A range as npm's `new Range(r)` reads it: `||`-separated sets, each a
/// list of comparators that must all hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range {
    sets: Vec<Vec<Comparator>>,
    mode: Mode,
    include_prerelease: bool,
}

impl Range {
    /// `None` wherever npm's `semver.validRange` returns `null`.
    pub fn parse(range: &str) -> Option<Self> {
        Self::parse_in(range, Mode::Strict, false)
    }

    /// `new Range(range, { includePrerelease: true })`, the reading npm and
    /// pnpm check a running tool against `engines` with: `>=20` admits
    /// `27.0.0-nightly`, which [`Range::parse`] leaves out.
    pub fn parse_for_engines(range: &str) -> Option<Self> {
        Self::parse_in(range, Mode::Strict, true)
    }

    /// `semver.validRange(range, { loose: true })`, the reading npm and pnpm
    /// pick dependency versions with. A comparator loose mode cannot read is
    /// dropped rather than rejected, as npm drops it.
    pub fn parse_loose(range: &str) -> Option<Self> {
        Self::parse_in(range, Mode::Loose, false)
    }

    fn parse_in(range: &str, mode: Mode, include_prerelease: bool) -> Option<Self> {
        // npm collapses whitespace first, so from here on a space is ' '.
        let raw = js_trim(range)
            .split(is_js_space)
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut sets = raw
            .split("||")
            .map(|set| parse_set(js_trim(set), mode, include_prerelease))
            .collect::<Option<Vec<_>>>()?;
        sets.retain(|set| !set.is_empty());
        if sets.is_empty() {
            return None;
        }
        if sets.len() > 1 {
            let first = sets[0].clone();
            sets.retain(|set| !set[0].is_null_set());
            if sets.is_empty() {
                sets = vec![first];
            } else if let Some(any) = sets
                .iter()
                .find(|set| set.len() == 1 && set[0].0.is_none())
                .cloned()
            {
                sets = vec![any];
            }
        }
        Some(Range {
            sets,
            mode,
            include_prerelease,
        })
    }

    /// npm's `range.test(version)`.
    pub fn satisfies(&self, version: &Version) -> bool {
        self.sets.iter().any(|set| {
            if self.include_prerelease {
                set.iter().all(|c| c.test(version))
            } else {
                test_set(set, version)
            }
        })
    }

    /// npm's `semver.satisfies(version, range)` for a range already parsed,
    /// reading the version in the range's own mode: a version npm cannot
    /// parse satisfies nothing.
    pub fn satisfies_str(&self, version: &str) -> bool {
        Version::parse_in(version, self.mode).is_some_and(|v| self.satisfies(&v))
    }
}

impl fmt::Display for Range {
    /// What `semver.validRange` returns: npm's `range.range`, or `*` for
    /// the range that admits every release.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sets: Vec<String> = self.sets.iter().map(|set| format_set(set)).collect();
        match sets.join("||") {
            any if any.is_empty() => f.write_str("*"),
            range => f.write_str(&range),
        }
    }
}

/// npm's `semver.satisfies(version, range)`: false when either fails to parse.
pub fn satisfies(version: &str, range: &str) -> bool {
    Range::parse(range).is_some_and(|r| r.satisfies_str(version))
}

/// Whether a tool at `version` meets an `engines` range, as npm and pnpm check
/// it: prereleases count (`>=20` admits `27.0.0-nightly`), an empty range asks
/// for nothing, and a range npm rejects is met by no version.
///
/// A `version` npm can't read passes. pnpm stops the install there instead, but
/// it is the running binary's own report (a custom Node build), which says
/// nothing about the package.
pub fn meets_engine(version: &str, range: &str) -> bool {
    let Some(version) = Version::parse(version) else {
        return true;
    };
    range.is_empty() || Range::parse_for_engines(range).is_some_and(|r| r.satisfies(&version))
}

/// Rewrites the alternatives of `spec` that join their comparators with commas,
/// which only Cargo's grammar does, into npm's grammar. The comma becomes a
/// space, and a version with no operator gains the caret Cargo gives it, since
/// npm would read `24.0.0` as exactly that version. `None` for an alternative
/// that is neither grammar.
pub fn commas_to_spaces(spec: &str) -> Option<String> {
    if !spec.contains(',') {
        return Some(spec.to_string());
    }
    let alternatives: Option<Vec<String>> = spec
        .split("||")
        .map(|alternative| {
            let words: Vec<&str> = alternative.split_whitespace().collect();
            if !alternative.contains(',') {
                return Some(words.join(" "));
            }
            words
                .concat()
                .split(',')
                .map(|comparator| {
                    let version = comparator.trim_start_matches(['>', '<', '=', '^', '~']);
                    let numbers = version.split(['-', '+']).next().unwrap_or(version);
                    if numbers.is_empty() {
                        return None;
                    }
                    // A wildcard (`24.22.x`, `*`) means the same bare in both.
                    let wildcard = numbers.split('.').any(|n| matches!(n, "*" | "x" | "X"));
                    let caret = if version.len() == comparator.len() && !wildcard {
                        "^"
                    } else {
                        ""
                    };
                    Some(format!("{caret}{comparator}"))
                })
                .collect::<Option<Vec<_>>>()
                .map(|comparators| comparators.join(" "))
        })
        .collect();
    Some(alternatives?.join(" || "))
}

fn format_set(set: &[Comparator]) -> String {
    set.iter()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// npm's `testSet`: every comparator holds, and a prerelease only matches a
/// set that names a prerelease of the same `major.minor.patch`.
fn test_set(set: &[Comparator], version: &Version) -> bool {
    if !set.iter().all(|c| c.test(version)) {
        return false;
    }
    if !version.is_prerelease() {
        return true;
    }
    set.iter().any(|c| {
        c.0.as_ref()
            .is_some_and(|(_, bound)| bound.is_prerelease() && bound.same_release(version))
    })
}

/// npm's `parseRange`: the rewrite passes, in npm's order, over one set.
fn parse_set(set: &str, mode: Mode, include_prerelease: bool) -> Option<Vec<Comparator>> {
    // npm's `z` and `pr`: with prereleases included, a bound npm fills in with
    // zeros starts at the lowest prerelease of that version.
    let z = if include_prerelease { "-0" } else { "" };
    let set = scan::strip_builds(set);
    let set = match hyphen_range(&set, mode) {
        Some((from, to)) => hyphen_replace(from, to, z)?,
        None => set,
    };
    let set = scan::trim_after_operators(&set, mode);
    let set = scan::trim_after_tildes(&set).replace("^ ", "^");
    let rewritten = set
        .split(' ')
        .map(|comp| parse_comparator(comp, mode, z))
        .collect::<Option<Vec<_>>>()?
        .join(" ");
    let everything = format!(">=0.0.0{z}");
    let mut comparators = Vec::new();
    for comp in words(&rewritten) {
        let comp = if comp == everything { "" } else { comp };
        match Comparator::parse(comp, mode) {
            Ok(comparator) => comparators.push(comparator?),
            Err(NotAComparator) if mode == Mode::Loose => {}
            Err(NotAComparator) => return None,
        }
    }
    if let Some(null) = comparators.iter().find(|c| c.is_null_set()) {
        return Some(vec![null.clone()]);
    }
    let mut unique: Vec<Comparator> = Vec::new();
    for comp in comparators {
        if !unique.contains(&comp) {
            unique.push(comp);
        }
    }
    if unique.len() > 1 {
        unique.retain(|c| c.0.is_some());
    }
    Some(unique)
}

/// npm's `parseComparator`: a caret, a tilde, an x-range, then stars. What the
/// first two rewrite holds nothing for the passes after them. `None` where
/// npm's floating-point arithmetic would leave a part past
/// `Number.MAX_SAFE_INTEGER`, which npm then rejects.
fn parse_comparator(comp: &str, mode: Mode, z: &str) -> Option<String> {
    if let Some(rest) = comp.strip_prefix('^')
        && let Some(range) = Scan::new(rest, mode).xrange()
    {
        return replace_caret(range, z);
    }
    if let Some(rest) = comp.strip_prefix('~')
        && let Some(range) = Scan::new(rest.strip_prefix('>').unwrap_or(rest), mode).xrange()
    {
        return replace_tilde(range, z);
    }
    let (op, rest) = operator(comp);
    let comp = match Scan::new(rest, mode).xrange() {
        Some(parts) => replace_xrange(comp, op, parts, z)?,
        None => comp.to_string(),
    };
    Some(scan::strip_star(&comp))
}

/// The operator npm's `GTLT` reads off the front of `comp`, and what is left.
fn operator(comp: &str) -> (&str, &str) {
    let rest = comp.strip_prefix(['<', '>']).unwrap_or(comp);
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    comp.split_at(comp.len() - rest.len())
}

fn is_x(id: &str) -> bool {
    id.is_empty() || id.eq_ignore_ascii_case("x") || id == "*"
}

/// `+n + 1`, checked: `None` past what npm can represent.
fn inc(n: &str) -> Option<String> {
    n.parse::<u64>()
        .ok()?
        .checked_add(1)
        .filter(|n| *n <= MAX_SAFE_INTEGER)
        .map(|n| n.to_string())
}

fn replace_tilde(range: Parts, z: &str) -> Option<String> {
    let Parts {
        major,
        minor,
        patch,
        prerelease: pr,
    } = range;
    Some(if is_x(major) {
        String::new()
    } else if is_x(minor) {
        format!(">={major}.0.0{z} <{}.0.0-0", inc(major)?)
    } else if is_x(patch) {
        format!(">={major}.{minor}.0{z} <{major}.{}.0-0", inc(minor)?)
    } else if !pr.is_empty() {
        format!(
            ">={major}.{minor}.{patch}-{pr} <{major}.{}.0-0",
            inc(minor)?
        )
    } else {
        format!(">={major}.{minor}.{patch} <{major}.{}.0-0", inc(minor)?)
    })
}

fn replace_caret(range: Parts, z: &str) -> Option<String> {
    let Parts {
        major,
        minor,
        patch,
        prerelease: pr,
    } = range;
    let pr = if pr.is_empty() {
        String::new()
    } else {
        format!("-{pr}")
    };
    Some(if is_x(major) {
        String::new()
    } else if is_x(minor) {
        format!(">={major}.0.0{z} <{}.0.0-0", inc(major)?)
    } else if is_x(patch) {
        if major == "0" {
            format!(">={major}.{minor}.0{z} <{major}.{}.0-0", inc(minor)?)
        } else {
            format!(">={major}.{minor}.0{z} <{}.0.0-0", inc(major)?)
        }
    } else if major == "0" {
        if minor == "0" {
            format!(
                ">={major}.{minor}.{patch}{pr} <{major}.{minor}.{}-0",
                inc(patch)?
            )
        } else {
            format!(">={major}.{minor}.{patch}{pr} <{major}.{}.0-0", inc(minor)?)
        }
    } else {
        format!(">={major}.{minor}.{patch}{pr} <{}.0.0-0", inc(major)?)
    })
}

fn replace_xrange(comp: &str, gtlt: &str, range: Parts, z: &str) -> Option<String> {
    let Parts {
        major,
        minor,
        patch,
        ..
    } = range;
    if (is_x(major) && !is_x(minor)) || (is_x(minor) && !patch.is_empty() && !is_x(patch)) {
        return Some(comp.to_string());
    }
    let xm = is_x(major) || is_x(minor);
    let any_x = xm || is_x(patch);
    let gtlt = if gtlt == "=" && any_x { "" } else { gtlt };
    Some(if is_x(major) {
        if gtlt == ">" || gtlt == "<" {
            "<0.0.0-0"
        } else {
            "*"
        }
        .to_string()
    } else if !gtlt.is_empty() && any_x {
        let minor = if xm { "0" } else { minor };
        let (gtlt, major, minor) = match gtlt {
            ">" if xm => (">=", inc(major)?, "0".to_string()),
            ">" => (">=", major.to_string(), inc(minor)?),
            "<=" if xm => ("<", inc(major)?, minor.to_string()),
            "<=" => ("<", major.to_string(), inc(minor)?),
            _ => (gtlt, major.to_string(), minor.to_string()),
        };
        let pr = if gtlt == "<" { "-0" } else { z };
        format!("{gtlt}{major}.{minor}.0{pr}")
    } else if xm {
        format!(">={major}.0.0{z} <{}.0.0-0", inc(major)?)
    } else if any_x {
        format!(">={major}.{minor}.0{z} <{major}.{}.0-0", inc(minor)?)
    } else {
        comp.to_string()
    })
}

/// The two sides of `1.2 - 3`, each as written and as read.
type HyphenSide<'a> = (&'a str, Parts<'a>);

/// npm's `HYPHENRANGE`. Neither side can hold a ` - ` of its own.
fn hyphen_range(set: &str, mode: Mode) -> Option<(HyphenSide<'_>, HyphenSide<'_>)> {
    let set = set.strip_prefix(' ').unwrap_or(set);
    let (from, to) = set.strip_suffix(' ').unwrap_or(set).split_once(" - ")?;
    let side = |text| Some((text, Scan::new(text, mode).xrange()?));
    Some((side(from)?, side(to)?))
}

/// npm's `hyphenReplace`: `1.2 - 3` → `>=1.2.0 <4.0.0-0`.
fn hyphen_replace((from, low): HyphenSide, (to, high): HyphenSide, z: &str) -> Option<String> {
    let from = if is_x(low.major) {
        String::new()
    } else if is_x(low.minor) {
        format!(">={}.0.0{z}", low.major)
    } else if is_x(low.patch) {
        format!(">={}.{}.0{z}", low.major, low.minor)
    } else if !low.prerelease.is_empty() {
        format!(">={from}")
    } else {
        format!(">={from}{z}")
    };
    let to = if is_x(high.major) {
        String::new()
    } else if is_x(high.minor) {
        format!("<{}.0.0-0", inc(high.major)?)
    } else if is_x(high.patch) {
        format!("<{}.{}.0-0", high.major, inc(high.minor)?)
    } else if !high.prerelease.is_empty() {
        format!(
            "<={}.{}.{}-{}",
            high.major, high.minor, high.patch, high.prerelease
        )
    } else if !z.is_empty() {
        format!("<{}.{}.{}-0", high.major, high.minor, inc(high.patch)?)
    } else {
        format!("<={to}")
    };
    Some(js_trim(&format!("{from} {to}")).to_string())
}

#[cfg(test)]
mod tests;

/// A spec npm reads as no range at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidRange(pub String);

impl fmt::Display for InvalidRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid semver range `{}`", self.0)
    }
}

impl std::error::Error for InvalidRange {}

/// npm's loose reading of `spec`: how npm and pnpm pick dependency versions,
/// and the one way the engine reads a dependency range.
///
/// An empty spec is refused, though npm reads it as `*`: the engine's
/// callers that mean `*` by it say so first (`normalize_range`), while the
/// rest rely on the refusal, which they had from `node-semver`.
pub fn parse_range(spec: &str) -> Result<Range, InvalidRange> {
    if js_trim(spec).is_empty() {
        return Err(InvalidRange(spec.to_string()));
    }
    Range::parse_loose(spec).ok_or_else(|| InvalidRange(spec.to_string()))
}

impl Range {
    /// Whether some set of each leaves a version between the bounds both
    /// sets' comparators put on it, ignoring npm's prerelease rule.
    ///
    /// A conservative overlap, wider than npm's `intersects`: it answers
    /// "could a version here also be there", never "does one exist", which
    /// is what a caller that refetches or keeps a fallback when unsure asks.
    pub fn overlaps(&self, other: &Range) -> bool {
        self.sets.iter().any(|ours| {
            other
                .sets
                .iter()
                .any(|theirs| bounds_leave_room(ours.iter().chain(theirs)))
        })
    }

    /// npm's `range.intersects(other)`: some set of each could share a
    /// version, judged comparator by comparator as npm judges it.
    pub fn intersects(&self, other: &Range) -> bool {
        self.sets.iter().any(|ours| {
            set_is_satisfiable(ours)
                && other.sets.iter().any(|theirs| {
                    set_is_satisfiable(theirs)
                        && ours.iter().all(|a| theirs.iter().all(|b| a.intersects(b)))
                })
        })
    }

    /// Whether this range admits every version `other` does, by npm's
    /// `satisfies`, prerelease rule included.
    ///
    /// Each range is a union of intervals, so what it admits changes only at
    /// a comparator's version: asking about each one, and about the versions
    /// that begin the intervals after it, decides every version there is.
    pub fn covers(&self, other: &Range) -> bool {
        let release = |v: &Version, patch: u64| Version {
            patch,
            prerelease: Vec::new(),
            ..v.clone()
        };
        let zero = || vec![Identifier::Numeric("0".into())];
        let bounds = self.sets.iter().chain(&other.sets).flatten();
        let probes = bounds.filter_map(|c| c.0.as_ref()).flat_map(|(_, v)| {
            let first_prerelease = Version {
                prerelease: zero(),
                ..v.clone()
            };
            let next_prerelease = Version {
                prerelease: [v.prerelease.clone(), zero()].concat(),
                ..v.clone()
            };
            [
                v.clone(),
                release(v, v.patch),
                release(v, v.patch + 1),
                first_prerelease,
                next_prerelease,
            ]
        });
        let lowest = Version {
            major: 0,
            minor: 0,
            patch: 0,
            prerelease: Vec::new(),
        };
        std::iter::once(lowest)
            .chain(probes)
            .all(|v| !other.satisfies(&v) || self.satisfies(&v))
    }

    /// The range both admit: every set of one joined with every set of the
    /// other, each joined set needing all comparators of both.
    pub fn intersect(&self, other: &Range) -> Range {
        let mut sets = Vec::new();
        for ours in &self.sets {
            for theirs in &other.sets {
                let mut joined: Vec<Comparator> = ours
                    .iter()
                    .chain(theirs)
                    .filter(|c| c.0.is_some())
                    .cloned()
                    .collect();
                if joined.is_empty() {
                    joined.push(Comparator(None));
                }
                sets.push(joined);
            }
        }
        Range {
            sets,
            mode: self.mode,
            include_prerelease: self.include_prerelease,
        }
    }

    /// The range that all of `ranges` admit, or `None` where that is no version. As
    /// [`Self::intersect`], without the sets that no version meets, so that it stays short
    /// however many there are.
    pub fn common(ranges: impl IntoIterator<Item = Range>) -> Option<Range> {
        let mut ranges = ranges.into_iter();
        let mut common = ranges.next()?;
        let any = Range {
            sets: vec![vec![Comparator(None)]],
            ..common.clone()
        };
        for range in ranges.chain([any]) {
            let mut sets: Vec<Vec<Comparator>> = Vec::new();
            for joined in common.intersect(&range).sets {
                let mut set: Vec<Comparator> = Vec::new();
                for comparator in joined {
                    if !set.contains(&comparator) {
                        set.push(comparator);
                    }
                }
                if bounds_leave_room(set.iter()) && !sets.contains(&set) {
                    sets.push(set);
                }
            }
            common.sets = sets;
        }
        (!common.sets.is_empty()).then_some(common)
    }

    /// npm's `semver.minVersion(range)`: the lowest version the range admits,
    /// or `None` when it admits none.
    pub fn min_version(&self) -> Option<Version> {
        let zero = |pre: bool| Version {
            major: 0,
            minor: 0,
            patch: 0,
            prerelease: if pre {
                vec![Identifier::Numeric("0".into())]
            } else {
                vec![]
            },
        };
        for candidate in [zero(false), zero(true)] {
            if self.satisfies(&candidate) {
                return Some(candidate);
            }
        }
        let mut min: Option<Version> = None;
        for set in &self.sets {
            let mut set_min: Option<Version> = None;
            for (op, bound) in set.iter().filter_map(|c| c.0.as_ref()) {
                let mut v = bound.clone();
                match op {
                    Op::Gt if v.prerelease.is_empty() => v.patch += 1,
                    Op::Gt => v.prerelease.push(Identifier::Numeric("0".into())),
                    Op::Eq | Op::Gte => {}
                    Op::Lt | Op::Lte => continue,
                }
                if set_min.as_ref().is_none_or(|m| v > *m) {
                    set_min = Some(v);
                }
            }
            if let Some(v) = set_min
                && min.as_ref().is_none_or(|m| *m > v)
            {
                min = Some(v);
            }
        }
        min.filter(|v| self.satisfies(v))
    }
}

impl Comparator {
    /// npm's `Comparator#intersects` with `includePrerelease: false`, its
    /// branches in npm's order. That order is not symmetric: this side is
    /// read first, so `1.2.3-beta` is tested against `*` as a range and
    /// fails the prerelease rule, while `*` meets `1.2.3-beta` outright.
    fn intersects(&self, other: &Comparator) -> bool {
        let (a_op, a) = match &self.0 {
            None => return true,
            Some((Op::Eq, a)) => return other.test_alone(a),
            Some((op, a)) => (op, a),
        };
        let (b_op, b) = match &other.0 {
            None => return true,
            Some((Op::Eq, b)) => return self.test_alone(b),
            Some((op, b)) => (op, b),
        };
        // `value.startsWith('<0.0.0')`: below every release.
        let below_zero =
            |op: Op, v: &Version| op == Op::Lt && (v.major, v.minor, v.patch) == (0, 0, 0);
        if below_zero(*a_op, a) || below_zero(*b_op, b) {
            return false;
        }
        let gt = |op: Op| matches!(op, Op::Gt | Op::Gte);
        let inclusive = |op: Op| matches!(op, Op::Gte | Op::Lte);
        (gt(*a_op) && gt(*b_op))
            || (!gt(*a_op) && !gt(*b_op))
            || (a == b && inclusive(*a_op) && inclusive(*b_op))
            || (a < b && gt(*a_op) && !gt(*b_op))
            || (a > b && !gt(*a_op) && gt(*b_op))
    }

    /// `new Range(this.value).test(version)`: the comparator as a one-set
    /// range, prerelease rule included.
    fn test_alone(&self, version: &Version) -> bool {
        test_set(std::slice::from_ref(self), version)
    }
}

/// npm's `isSatisfiable`: every comparator intersects every other.
fn set_is_satisfiable(set: &[Comparator]) -> bool {
    set.iter()
        .enumerate()
        .all(|(i, a)| set[i + 1..].iter().all(|b| a.intersects(b)))
}

/// Whether the lower bounds (`>`, `>=`, `=`) and upper bounds (`<`, `<=`,
/// `=`) of `comparators` leave any room between them.
fn bounds_leave_room<'a>(comparators: impl Iterator<Item = &'a Comparator>) -> bool {
    let mut lower: Option<(&Version, bool)> = None;
    let mut upper: Option<(&Version, bool)> = None;
    for (op, v) in comparators.filter_map(|c| c.0.as_ref()) {
        let (is_lower, is_upper, inclusive) = match op {
            Op::Eq => (true, true, true),
            Op::Gt => (true, false, false),
            Op::Gte => (true, false, true),
            Op::Lt => (false, true, false),
            Op::Lte => (false, true, true),
        };
        if is_lower && lower.is_none_or(|(l, inc)| v > l || (v == l && inc && !inclusive)) {
            lower = Some((v, inclusive));
        }
        if is_upper && upper.is_none_or(|(u, inc)| v < u || (v == u && inc && !inclusive)) {
            upper = Some((v, inclusive));
        }
    }
    match (lower, upper) {
        (Some((l, l_inc)), Some((u, u_inc))) => l < u || (l == u && l_inc && u_inc),
        _ => true,
    }
}

#[cfg(feature = "node-semver")]
impl From<&node_semver::Version> for Version {
    fn from(v: &node_semver::Version) -> Self {
        Version {
            major: v.major,
            minor: v.minor,
            patch: v.patch,
            prerelease: v
                .pre_release
                .iter()
                .map(|id| match id {
                    node_semver::Identifier::Numeric(n) => Identifier::Numeric(n.to_string()),
                    node_semver::Identifier::AlphaNumeric(s) => Identifier::parse(s),
                })
                .collect(),
        }
    }
}

#[cfg(feature = "node-semver")]
impl Range {
    /// [`Range::satisfies`] for a version the engine parsed with `node-semver`,
    /// which still reads published versions; ranges are read only here.
    pub fn satisfies_node(&self, version: &node_semver::Version) -> bool {
        self.satisfies(&Version::from(version))
    }
}
