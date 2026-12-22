//! Parsing and matching for pnpm/yarn override selector keys.
//!
//! The manifest layer hands us an [`OverrideMap`] whose keys may be any of:
//!
//! - bare name: `lodash`, `@babel/core`
//! - version-pinned target: `lodash@<4.17.21`, `@scope/pkg@^1`
//! - pnpm parent chain: `foo>bar`, `foo@1>bar@<2`, `a>b>c`
//! - yarn wildcard / ancestor: `**/foo`, `parent/foo`, `@scope/parent/foo`
//!
//! Invalid or unparseable keys are silently dropped at parse time so
//! the resolver hot loop never has to deal with them.
//!
//! The resolver applies overrides through this module, and the
//! frozen-lockfile drift check in aube-lockfile, which the resolver
//! depends on, asks it which override resolution applied. One module
//! means one answer to which key claims a dependency and which wins.

use indexmap::IndexMap;

/// Raw selector key → replacement spec, in declaration order: pnpm breaks a
/// tie between overlapping selectors by it. Comparing two maps ignores the
/// order, as pnpm's own lockfile check does. A key a later source declares
/// again keeps its first position and takes the later value.
pub type OverrideMap = IndexMap<String, String>;

/// A compiled override rule: zero or more ancestor segments, one target
/// segment, and the replacement spec (version, alias, etc.) taken from
/// the map value. Ancestor segments are stored outermost-first so
/// matching can walk them against a task's parent chain in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideRule {
    pub parents: Vec<Segment>,
    pub target: Segment,
    pub replacement: String,
    /// The raw selector key, preserved for debug tracing / error
    /// messages. Never used for matching.
    pub raw_key: String,
}

/// One parsed segment of a selector — a package name plus an optional
/// semver range. The `**` wildcard is represented by an empty `name`;
/// matching treats it as "absorb any number of ancestors" (including
/// zero) during parent-chain evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub version_req: Option<String>,
}

impl Segment {
    fn wildcard() -> Self {
        Segment {
            name: String::new(),
            version_req: None,
        }
    }

    pub fn is_wildcard(&self) -> bool {
        self.name.is_empty()
    }

    /// Whether `broad` claims every version this segment does. A range npm
    /// cannot parse covers only the same text.
    fn covered_by(&self, broad: &Segment) -> bool {
        self.name == broad.name
            && match (&self.version_req, &broad.version_req) {
                (_, None) => true,
                (None, Some(_)) => false,
                (Some(narrow), Some(broad)) => {
                    narrow == broad
                        || aube_semver::Range::parse(narrow)
                            .zip(aube_semver::Range::parse(broad))
                            .is_some_and(|(narrow, broad)| broad.covers(&narrow))
                }
            }
    }

    /// pnpm's `isIntersectingRange`: whether the selector claims a dependency
    /// declared as `declared`. What npm cannot parse as a range, such as a tag,
    /// an alias or a `catalog:` reference, meets only the same text.
    fn claims_range(&self, declared: &str) -> bool {
        self.version_req.as_deref().is_none_or(|req| {
            req == declared
                || aube_semver::Range::parse(declared)
                    .zip(aube_semver::Range::parse(req))
                    .is_some_and(|(declared, req)| declared.intersects(&req))
        })
    }
}

impl OverrideRule {
    fn named_parents(&self) -> impl Iterator<Item = &Segment> {
        self.parents.iter().filter(|p| !p.is_wildcard())
    }

    /// Whether `broad`, which names as many parents, claims every dependency
    /// this rule does.
    fn covered_by(&self, broad: &OverrideRule) -> bool {
        self.named_parents()
            .zip(broad.named_parents())
            .all(|(narrow, broad)| narrow.covered_by(broad))
            && self.target.covered_by(&broad.target)
    }
}

/// Compile a map of raw selector keys → replacement specs into a list
/// of `OverrideRule`s, in declaration order. Keys that don't parse are
/// logged at trace level and dropped.
pub fn compile(raw: &OverrideMap) -> Vec<OverrideRule> {
    let mut out = Vec::with_capacity(raw.len());
    for (k, v) in raw {
        match parse_key(k) {
            Some((parents, target)) => out.push(OverrideRule {
                parents,
                target,
                replacement: v.clone(),
                raw_key: k.clone(),
            }),
            None => {
                tracing::trace!("ignoring unparseable override selector {k:?}");
            }
        }
    }
    out
}

/// Parse one selector key into (parents, target).
fn parse_key(key: &str) -> Option<(Vec<Segment>, Segment)> {
    if key.is_empty() {
        return None;
    }
    let raw_segments = split_segments(key)?;
    if raw_segments.is_empty() {
        return None;
    }
    let mut segments = Vec::with_capacity(raw_segments.len());
    for seg in &raw_segments {
        segments.push(parse_segment(seg)?);
    }
    // The target must be a real package name; `**` as the target is
    // nonsense and yarn doesn't allow it.
    let target = segments.pop().unwrap();
    if target.is_wildcard() {
        return None;
    }
    Some((segments, target))
}

/// Split a selector key into its segment strings. pnpm uses `>` as a
/// hard separator between `name[@versionreq]` segments; yarn uses `/`
/// and expects scoped names to count as a single segment. Both passes
/// are applied because a yarn-style selector may contain `>` inside a
/// version comparator.
///
/// The `>` split isn't a blind `str::split('>')` because a `>` is also
/// legal inside a version req (`>=2`, `>1.0.0`). pnpm recognizes a
/// parent delimiter with `/[^ |@]>/`: a `>` preceded by a space, `|`,
/// or `@` remains part of the range, and every other `>` is a boundary.
fn split_segments(key: &str) -> Option<Vec<&str>> {
    let mut pnpm_parts: Vec<&str> = Vec::new();
    let bytes = key.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'>' && i == 0 {
            return None;
        }
        if bytes[i] == b'>' && !matches!(bytes[i - 1], b' ' | b'|' | b'@') {
            // Segment boundary.
            if start == i {
                return None; // empty segment, e.g. `>foo` or `foo>>bar`
            }
            pnpm_parts.push(&key[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    if start >= bytes.len() {
        return None; // key ended on `>`
    }
    pnpm_parts.push(&key[start..]);

    let mut out: Vec<&str> = Vec::new();
    for part in pnpm_parts {
        split_slash_segments(part, &mut out)?;
    }
    Some(out)
}

fn split_slash_segments<'a>(part: &'a str, out: &mut Vec<&'a str>) -> Option<()> {
    // Yarn slash form. Walk byte-by-byte so we can tell scope `/` from
    // ancestor `/`: a `/` inside a segment that started with `@` and
    // hasn't seen a `/` yet is a scope separator.
    let bytes = part.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' {
            let current = &part[start..i];
            let looks_like_scope = current.starts_with('@') && !current[1..].contains('/');
            if !looks_like_scope {
                if current.is_empty() {
                    return None;
                }
                out.push(current);
                start = i + 1;
            }
        }
        i += 1;
    }
    let tail = &part[start..];
    if tail.is_empty() {
        return None;
    }
    out.push(tail);
    Some(())
}

/// Parse one segment string into a `Segment`. Handles `**` (wildcard),
/// scoped and unscoped names, and an optional `@version-req` suffix.
fn parse_segment(seg: &str) -> Option<Segment> {
    if seg == "**" {
        return Some(Segment::wildcard());
    }
    // Scoped: `@scope/name` or `@scope/name@<req>`
    if let Some(after_at) = seg.strip_prefix('@') {
        let slash = after_at.find('/')?;
        let rest = &after_at[slash + 1..];
        if rest.is_empty() {
            return None;
        }
        // Is there a version req? The first `@` in `rest` (if any) marks it.
        if let Some(at) = rest.find('@') {
            let pkg_tail = &rest[..at];
            let req = &rest[at + 1..];
            if pkg_tail.is_empty() || req.is_empty() {
                return None;
            }
            Some(Segment {
                name: format!("@{}/{}", &after_at[..slash], pkg_tail),
                version_req: Some(req.to_string()),
            })
        } else {
            Some(Segment {
                name: format!("@{after_at}"),
                version_req: None,
            })
        }
    } else if let Some(at) = seg.find('@') {
        let name = &seg[..at];
        let req = &seg[at + 1..];
        if name.is_empty() || req.is_empty() {
            return None;
        }
        Some(Segment {
            name: name.to_string(),
            version_req: Some(req.to_string()),
        })
    } else {
        Some(Segment {
            name: seg.to_string(),
            version_req: None,
        })
    }
}

/// An ancestor frame recorded while the resolver walks back from a
/// task through its parent dep_paths. Outermost-first order mirrors
/// how selectors are written (`root>mid>leaf`).
#[derive(Debug, Clone)]
pub struct AncestorFrame<'a> {
    pub name: &'a str,
    pub version: &'a str,
}

/// Test a rule against a target task plus its ancestor chain. The
/// target's version constraint (if any) is matched against
/// `task_range` by [`crate::pkg::override_version_applies`], the
/// check the frozen-lockfile drift test runs too.
pub fn matches(
    rule: &OverrideRule,
    task_name: &str,
    task_range: &str,
    ancestors: &[AncestorFrame<'_>],
) -> bool {
    if rule.target.name != task_name {
        return false;
    }
    if !crate::pkg::override_version_applies(rule.target.version_req.as_deref(), task_range) {
        return false;
    }
    match_parent_chain(&rule.parents, ancestors)
}

/// [`matches`] for a dependency declared as a `catalog:` reference; see
/// [`crate::pkg::override_version_applies_to_catalog_reference`].
pub fn matches_catalog_reference(
    rule: &OverrideRule,
    task_name: &str,
    catalog_spec: &str,
    ancestors: &[AncestorFrame<'_>],
) -> bool {
    rule.target.name == task_name
        && crate::pkg::override_version_applies_to_catalog_reference(
            rule.target.version_req.as_deref(),
            catalog_spec,
        )
        && match_parent_chain(&rule.parents, ancestors)
}

fn match_parent_chain(parents: &[Segment], ancestors: &[AncestorFrame<'_>]) -> bool {
    if parents.is_empty() {
        return true;
    }
    // pnpm's `>` is the *direct dependency of* relationship — `a>b>c`
    // means c's immediate parent is b, and b's immediate parent is a.
    // Anchor the match at the innermost ancestor (`ancestors.last()`,
    // which is the target's direct parent) and walk the selector's
    // segments from the right. `**` wildcards absorb any number of
    // ancestors further up the chain toward the root.
    match_from_right(parents, ancestors)
}

fn match_from_right(parents: &[Segment], anc: &[AncestorFrame<'_>]) -> bool {
    let Some((last, rest)) = parents.split_last() else {
        // All selector segments consumed. Any remaining ancestors
        // above are free — the selector doesn't pin the root.
        return true;
    };
    if last.is_wildcard() {
        // Absorb 0..=anc.len() innermost ancestors so the next (more
        // outer) selector segment is free to anchor anywhere above.
        for take in 0..=anc.len() {
            let head = &anc[..anc.len() - take];
            if match_from_right(rest, head) {
                return true;
            }
        }
        return false;
    }
    let Some((frame, head)) = anc.split_last() else {
        return false;
    };
    if last.name != frame.name {
        return false;
    }
    if let Some(ref req) = last.version_req
        && !version_in_req(frame.version, req)
    {
        return false;
    }
    match_from_right(rest, head)
}

fn version_in_req(version: &str, req: &str) -> bool {
    let Ok(v) = node_semver::Version::parse(version) else {
        return false;
    };
    let Ok(r) = aube_semver::parse_range(req) else {
        return false;
    };
    r.satisfies_node(&v)
}

/// Find the best-matching override rule for a task and return its
/// replacement spec (cloned). "Best" means most specific: we score
/// each matching rule by `non_wildcard_parents * 2 +
/// (target_version_req ? 1 : 0)` and take the max, so `a>b>c` beats
/// `b>c` beats `c`, and a version-qualified `c@<2` beats a bare `c`.
/// Wildcard `**` parent segments don't inflate the score — `**/foo`
/// is semantically equivalent to a bare `foo` and shouldn't
/// out-rank a more specific `foo@<2`. Among equally specific rules the
/// greatest key wins.
pub fn pick_override_spec(
    rules: &[OverrideRule],
    task_name: &str,
    task_range: &str,
    ancestors: &[(String, String)],
) -> Option<String> {
    pick_best(rules, ancestors, |r, frames| {
        matches(r, task_name, task_range, frames)
    })
}

/// [`pick_override_spec`] for a dependency declared as `catalog_spec`
/// (`catalog:` / `catalog:<name>`), matched the way pnpm matches it: against
/// the reference text, before the catalog is consulted. See
/// [`matches_catalog_reference`].
pub fn pick_catalog_override_spec(
    rules: &[OverrideRule],
    task_name: &str,
    catalog_spec: &str,
    ancestors: &[(String, String)],
) -> Option<String> {
    pick_best(rules, ancestors, |r, frames| {
        matches_catalog_reference(r, task_name, catalog_spec, frames)
    })
}

fn pick_best(
    rules: &[OverrideRule],
    ancestors: &[(String, String)],
    is_match: impl Fn(&OverrideRule, &[AncestorFrame<'_>]) -> bool,
) -> Option<String> {
    let frames = ancestor_frames(ancestors);
    rules
        .iter()
        .filter(|r| is_match(r, &frames))
        .max_by_key(|r| {
            let specificity =
                r.named_parents().count() * 2 + usize::from(r.target.version_req.is_some());
            (specificity, r.raw_key.as_str())
        })
        .map(|r| r.replacement.clone())
}

fn ancestor_frames(ancestors: &[(String, String)]) -> Vec<AncestorFrame<'_>> {
    ancestors
        .iter()
        .map(|(n, v)| AncestorFrame {
            name: n,
            version: v,
        })
        .collect()
}

/// Which override pnpm applies when several match one dependency. Under every
/// order a rule that names parents outranks one that does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionOrder {
    /// The first declared that no other match is strictly narrower than.
    Narrowest,
    /// The first declared, with those that name a target range ahead of the
    /// rest.
    FirstDeclared,
    /// The head of a sort whose comparator puts the later of two intersecting
    /// target ranges first, and the earlier of two disjoint ones. That is no
    /// ordering, so past two matches the head depends on the sort, which
    /// Node 26 changed.
    LastDeclared { node_26: bool },
}

/// How a pnpm release selects a dependency's override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverrideSelection {
    pub order: SelectionOrder,
    /// Match a `catalog:` dependency by the catalog's range, rather than by
    /// the reference text, which only a bare selector or that same text claims.
    pub catalog_ranges: bool,
}

impl OverrideSelection {
    /// Every selection a pnpm still in use makes, the current one first.
    pub const ALL: [Self; 7] = [
        Self {
            order: SelectionOrder::Narrowest,
            catalog_ranges: true,
        },
        Self {
            order: SelectionOrder::FirstDeclared,
            catalog_ranges: true,
        },
        Self {
            order: SelectionOrder::FirstDeclared,
            catalog_ranges: false,
        },
        Self {
            order: SelectionOrder::LastDeclared { node_26: false },
            catalog_ranges: false,
        },
        Self {
            order: SelectionOrder::LastDeclared { node_26: true },
            catalog_ranges: false,
        },
        Self {
            order: SelectionOrder::LastDeclared { node_26: false },
            catalog_ranges: true,
        },
        Self {
            order: SelectionOrder::LastDeclared { node_26: true },
            catalog_ranges: true,
        },
    ];

    /// The selections the pnpm release `(major, minor, patch)` makes, by the
    /// Node that runs it.
    pub fn of_pnpm(release: (u64, u64, u64)) -> &'static [Self] {
        let all: &'static [Self] = &Self::ALL;
        match release {
            (..=10, ..) | (11, ..=27, _) | (11, 28, ..=11) => &all[3..5],
            (11, 28, 12) => &all[5..],
            (12, ..=19, _) => &all[2..3],
            (12, 20..=21, _) => &all[1..2],
            _ => &all[..1],
        }
    }

    /// The replacement for a dependency `name` declared as `spec`, whose
    /// `catalog:` reference, if it is one, names `range`. A direct dependency's
    /// one ancestor is its importer.
    fn pick<'a>(
        self,
        rules: &'a [OverrideRule],
        name: &str,
        spec: &str,
        range: &str,
        ancestors: &[(String, String)],
    ) -> Option<&'a str> {
        let declared = if self.catalog_ranges { range } else { spec };
        let matching = most_named_parents(rules, ancestors, |r, frames| {
            r.target.name == name
                && r.target.claims_range(declared)
                && match_parent_chain(&r.parents, frames)
        });
        self.order.pick(&matching).map(|r| r.replacement.as_str())
    }
}

impl SelectionOrder {
    fn pick<'a>(self, matching: &[&'a OverrideRule]) -> Option<&'a OverrideRule> {
        let mut candidates = matching.iter().copied();
        match self {
            Self::Narrowest => candidates.find(|rule| {
                !matching
                    .iter()
                    .any(|other| other.covered_by(rule) && !rule.covered_by(other))
            }),
            Self::FirstDeclared => candidates
                .clone()
                .find(|rule| rule.target.version_req.is_some())
                .or_else(|| candidates.next()),
            // Through 24, Node keeps the run the list opens with, reversed if
            // each rule goes before the last. Binary search places the rest.
            Self::LastDeclared { node_26 } => {
                let mut sorted = matching.to_vec();
                let goes_before = |a: &OverrideRule, b: &OverrideRule| {
                    let a = a.target.version_req.as_deref().unwrap_or_default();
                    b.target.claims_range(a)
                };
                let reversed = matches!(sorted[..], [a, b, ..] if goes_before(b, a));
                let run = 1 + sorted
                    .windows(2)
                    .take_while(|pair| !node_26 && goes_before(pair[1], pair[0]) == reversed)
                    .count();
                if reversed {
                    sorted[..run].reverse();
                }
                for i in run..sorted.len() {
                    let (mut low, mut high) = (0, i);
                    while low < high {
                        let mid = (low + high) / 2;
                        if goes_before(sorted[i], sorted[mid]) {
                            high = mid;
                        } else {
                            low = mid + 1;
                        }
                    }
                    sorted[low..=i].rotate_right(1);
                }
                sorted.first().copied()
            }
        }
    }
}

/// The matching rules that name the most parents, in declaration order.
fn most_named_parents<'a>(
    rules: &'a [OverrideRule],
    ancestors: &[(String, String)],
    is_match: impl Fn(&OverrideRule, &[AncestorFrame<'_>]) -> bool,
) -> Vec<&'a OverrideRule> {
    let frames = ancestor_frames(ancestors);
    let matching: Vec<&OverrideRule> = rules.iter().filter(|r| is_match(r, &frames)).collect();
    let most = matching.iter().map(|r| r.named_parents().count()).max();
    matching
        .into_iter()
        .filter(|r| Some(r.named_parents().count()) == most)
        .collect()
}

/// The specifiers a lockfile may record for a root importer's direct
/// dependency declared as `spec`, which an override rewrote. `range` is
/// what resolution starts from: `spec`, or for a `catalog:` reference the
/// catalog's range. `by_pnpm` is every way the project's pnpm may have
/// selected the override, for the importer `importer` names with its version.
pub fn root_override_specs(
    rules: &[OverrideRule],
    name: &str,
    spec: &str,
    range: &str,
    importer: &[(String, String)],
    by_pnpm: &[OverrideSelection],
) -> Vec<String> {
    let first = if crate::pkg::is_catalog_spec(spec) {
        pick_catalog_override_spec(rules, name, spec, &[])
    } else {
        pick_override_spec(rules, name, spec, &[])
    };
    // When its first pick changes the range, resolution matches the overrides
    // once more against the new value and records what that gives.
    let resolved = match first {
        Some(first) if first != "-" && first != range => {
            pick_override_spec(rules, name, &first, &[]).or(Some(first))
        }
        first => first,
    };
    by_pnpm
        .iter()
        .filter_map(|selection| selection.pick(rules, name, spec, range, importer))
        .map(str::to_string)
        .chain(resolved)
        .collect()
}

/// Whether the specifier `recorded` for a dependency of the importer at
/// `importer_path` is the override value `value`. An override takes a relative
/// `file:` or `link:` path from the project root, and pnpm records it from the
/// importer, normalized.
pub fn records_override(recorded: &str, value: &str, importer_path: &str) -> bool {
    let same_path = |protocol: &str| {
        let (recorded, value) = recorded
            .strip_prefix(protocol)
            .zip(value.strip_prefix(protocol))?;
        let recorded = std::path::Path::new(importer_path).join(recorded);
        let normalize = crate::path::normalize_dep_path;
        Some(normalize(&recorded.to_string_lossy()) == normalize(value))
    };
    recorded == value
        || same_path("file:")
            .or_else(|| same_path("link:"))
            .unwrap_or_default()
}

/// The package an override key targets, ancestor chains included
/// (`parent>foo`, `**/foo` and `parent/foo@^1` all target `foo`).
pub fn target_name(key: &str) -> Option<String> {
    parse_key(key).map(|(_, target)| target.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(key: &str, value: &str) -> OverrideRule {
        let mut m = OverrideMap::new();
        m.insert(key.to_string(), value.to_string());
        compile(&m).into_iter().next().unwrap()
    }

    fn anc(name: &str, version: &str) -> AncestorFrame<'static> {
        // Leak for test convenience — these live for the whole test binary.
        let name: &'static str = Box::leak(name.to_string().into_boxed_str());
        let version: &'static str = Box::leak(version.to_string().into_boxed_str());
        AncestorFrame { name, version }
    }

    #[test]
    fn parses_bare_name() {
        let r = rule("lodash", "4.17.21");
        assert_eq!(r.target.name, "lodash");
        assert_eq!(r.target.version_req, None);
        assert!(r.parents.is_empty());
    }

    #[test]
    fn parses_scoped_name() {
        let r = rule("@babel/core", "7.20.0");
        assert_eq!(r.target.name, "@babel/core");
    }

    #[test]
    fn parses_target_version_req() {
        let r = rule("lodash@<4.17.21", "4.17.21");
        assert_eq!(r.target.name, "lodash");
        assert_eq!(r.target.version_req.as_deref(), Some("<4.17.21"));
    }

    #[test]
    fn parses_pnpm_parent_chain() {
        let r = rule("foo>bar", "1.0.0");
        assert_eq!(r.parents.len(), 1);
        assert_eq!(r.parents[0].name, "foo");
        assert_eq!(r.target.name, "bar");
    }

    #[test]
    fn parses_pnpm_parent_chain_with_versions() {
        let r = rule("foo@^1>bar@<2", "1.5.0");
        assert_eq!(r.parents[0].name, "foo");
        assert_eq!(r.parents[0].version_req.as_deref(), Some("^1"));
        assert_eq!(r.target.name, "bar");
        assert_eq!(r.target.version_req.as_deref(), Some("<2"));
    }

    #[test]
    fn parses_yarn_wildcard() {
        let r = rule("**/foo", "1.0.0");
        assert_eq!(r.parents.len(), 1);
        assert!(r.parents[0].is_wildcard());
        assert_eq!(r.target.name, "foo");
    }

    #[test]
    fn parses_yarn_ancestor() {
        let r = rule("parent/foo", "1.0.0");
        assert_eq!(r.parents.len(), 1);
        assert_eq!(r.parents[0].name, "parent");
        assert_eq!(r.target.name, "foo");
    }

    #[test]
    fn parses_yarn_scoped_ancestor() {
        let r = rule("@scope/parent/foo", "1.0.0");
        assert_eq!(r.parents.len(), 1);
        assert_eq!(r.parents[0].name, "@scope/parent");
        assert_eq!(r.target.name, "foo");
    }

    #[test]
    fn parses_yarn_ancestor_targets_with_comparators() {
        let unscoped = rule("parent/lodash@>=4.0.0", "catalog:");
        assert_eq!(unscoped.parents[0].name, "parent");
        assert_eq!(unscoped.target.name, "lodash");
        assert_eq!(unscoped.target.version_req.as_deref(), Some(">=4.0.0"));

        let scoped = rule("parent/@scope/pkg@>1.0.0", "catalog:");
        assert_eq!(scoped.parents[0].name, "parent");
        assert_eq!(scoped.target.name, "@scope/pkg");
        assert_eq!(scoped.target.version_req.as_deref(), Some(">1.0.0"));
    }

    #[test]
    fn parses_numeric_pnpm_chain_target() {
        let rule = rule("parent@^1>123numeric", "catalog:");
        assert_eq!(rule.parents[0].name, "parent");
        assert_eq!(rule.parents[0].version_req.as_deref(), Some("^1"));
        assert_eq!(rule.target.name, "123numeric");
    }

    #[test]
    fn parses_target_with_gte_comparator() {
        // `>=` must NOT be treated as a chain separator.
        let r = rule("is-number@>=8", "7.0.0");
        assert!(r.parents.is_empty());
        assert_eq!(r.target.name, "is-number");
        assert_eq!(r.target.version_req.as_deref(), Some(">=8"));
    }

    #[test]
    fn parses_target_with_gt_digit_comparator() {
        // `>1` looks like a comparator (`>` + digit), not a chain.
        let r = rule("lodash@>1.0.0", "1.5.0");
        assert!(r.parents.is_empty());
        assert_eq!(r.target.name, "lodash");
        assert_eq!(r.target.version_req.as_deref(), Some(">1.0.0"));
    }

    #[test]
    fn parses_parent_chain_with_comparator_in_target() {
        // Mixed case: parent chain followed by a target with a `>=`
        // comparator. The parent `>` still splits, but the `>=` on
        // the target stays attached.
        let r = rule("foo>bar@>=2", "2.5.0");
        assert_eq!(r.parents.len(), 1);
        assert_eq!(r.parents[0].name, "foo");
        assert_eq!(r.target.name, "bar");
        assert_eq!(r.target.version_req.as_deref(), Some(">=2"));
    }

    #[test]
    fn parses_parent_with_comparator_then_child() {
        // Parent version req also uses `>=`; chain `>` still splits.
        let r = rule("foo@>=1>bar", "1.0.0");
        assert_eq!(r.parents.len(), 1);
        assert_eq!(r.parents[0].name, "foo");
        assert_eq!(r.parents[0].version_req.as_deref(), Some(">=1"));
        assert_eq!(r.target.name, "bar");
    }

    #[test]
    fn rejects_empty_segments() {
        let mut m = OverrideMap::new();
        m.insert("foo>".to_string(), "1".to_string());
        m.insert(">foo".to_string(), "1".to_string());
        m.insert("".to_string(), "1".to_string());
        assert!(compile(&m).is_empty());
    }

    /// What each pnpm installs, measured with 10.34.10, 11.28.10 to 11.28.13,
    /// 11.29.1, 12.17.0 to 12.22.0 and 12.30.1.
    #[test]
    fn each_pnpm_selects_its_own_way_among_overlapping_overrides() {
        const WIDE: (&str, &str) = ("semver@>=7.0.0 <8", "wide");
        const NARROW: (&str, &str) = ("semver@>=7.5.0 <8", "narrow");
        const LOW: (&str, &str) = ("semver@>=7.0.0 <7.7.0", "low");
        const DISJOINT: (&str, &str) = ("semver@>=7.0.0 <7.2.0", "disjoint");
        const BARE: (&str, &str) = ("semver", "bare");
        const TAG: (&str, &str) = ("semver@latest", "tag");
        const REFERENCE: (&str, &str) = ("semver@catalog:", "reference");
        const ANY: (&str, &str) = ("semver@*", "any");
        const EXACT: (&str, &str) = ("semver@7.6.0-rc.1", "exact");
        const PARENT: (&str, &str) = ("make-dir>semver", "parent");
        const PARENT_RANGE: (&str, &str) = ("make-dir@^4>semver", "parent range");
        const CHILD_RANGE: (&str, &str) = ("make-dir>semver@^7.5.0", "child range");
        type Row<'a> = (&'a str, &'a [(&'a str, &'a str)], [Option<&'a str>; 5]);
        // Columns: through 11.28.11, 11.28.12, 12.0 to 12.19, 12.20 to 12.21,
        // 11.28.13 and 12.22 on.
        let all = |last, first, narrowest| [last, last, first, first, narrowest].map(Some);
        let rows: &[Row] = &[
            ("^7", &[BARE, NARROW], all("narrow", "narrow", "narrow")),
            ("^7", &[NARROW, BARE], all("bare", "narrow", "narrow")),
            ("^7", &[WIDE, NARROW], all("narrow", "wide", "narrow")),
            ("^7", &[NARROW, WIDE], all("wide", "narrow", "narrow")),
            ("^7", &[LOW, NARROW], all("narrow", "low", "low")),
            ("^7", &[NARROW, LOW], all("low", "narrow", "narrow")),
            (
                "^7",
                &[DISJOINT, NARROW],
                all("disjoint", "disjoint", "disjoint"),
            ),
            ("^7", &[NARROW, DISJOINT], all("narrow", "narrow", "narrow")),
            (
                "^7",
                &[DISJOINT, BARE, NARROW],
                all("narrow", "disjoint", "disjoint"),
            ),
            (
                "^7",
                &[BARE, DISJOINT, NARROW],
                all("disjoint", "disjoint", "disjoint"),
            ),
            ("^7", &[PARENT, NARROW], all("parent", "parent", "parent")),
            ("^7", &[NARROW, PARENT], all("parent", "parent", "parent")),
            (
                "^7",
                &[PARENT_RANGE, PARENT],
                all("parent", "parent range", "parent range"),
            ),
            (
                "^7",
                &[PARENT, PARENT_RANGE],
                all("parent range", "parent", "parent range"),
            ),
            (
                "^7.5.3",
                &[PARENT_RANGE, CHILD_RANGE],
                all("child range", "child range", "parent range"),
            ),
            (
                "^7.5.3",
                &[CHILD_RANGE, PARENT_RANGE],
                all("parent range", "child range", "child range"),
            ),
            (
                "catalog:",
                &[WIDE],
                [None, Some("wide"), None, Some("wide"), Some("wide")],
            ),
            (
                "catalog:",
                &[BARE, WIDE],
                ["bare", "wide", "bare", "wide", "wide"].map(Some),
            ),
            (
                "catalog:",
                &[WIDE, BARE],
                ["bare", "bare", "bare", "wide", "wide"].map(Some),
            ),
            // npm's `intersects` reads the declared range first.
            ("*", &[EXACT], [Some("exact"); 5]),
            ("7.6.0-rc.1", &[ANY], [None; 5]),
            ("catalog:alias", &[WIDE], [None; 5]),
            ("catalog:alias", &[WIDE, BARE], [Some("bare"); 5]),
            (
                "catalog:",
                &[REFERENCE, BARE],
                ["reference", "bare", "reference", "bare", "bare"].map(Some),
            ),
            ("^7", &[TAG, WIDE], [Some("wide"); 5]),
            ("latest", &[WIDE, TAG], [Some("tag"); 5]),
            ("npm:other@7.6.0", &[WIDE], [None; 5]),
        ];
        let parent = [("make-dir".to_string(), "4.0.0".to_string())];
        for (spec, overrides, want) in rows {
            let overrides: OverrideMap = overrides
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let rules = compile(&overrides);
            let range = match *spec {
                "catalog:" => "^7",
                "catalog:alias" => "npm:other@7.6.0",
                spec => spec,
            };
            for (column, release) in [
                (0, (10, 34, 4)),
                (0, (11, 28, 11)),
                (1, (11, 28, 12)),
                (2, (12, 19, 0)),
                (3, (12, 20, 0)),
                (3, (12, 21, 0)),
                (4, (11, 28, 13)),
                (4, (11, 29, 1)),
                (4, (12, 22, 0)),
            ] {
                assert_eq!(
                    OverrideSelection::of_pnpm(release)[0]
                        .pick(&rules, "semver", spec, range, &parent),
                    want[column],
                    "pnpm {release:?}, {spec}, {overrides:?}"
                );
            }
        }
        // Past two matches, the Node running the older pnpm has a say.
        let rules = compile(
            &[DISJOINT, BARE, NARROW]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
        );
        let picks: Vec<_> = OverrideSelection::of_pnpm((10, 34, 4))
            .iter()
            .map(|selection| selection.pick(&rules, "semver", "^7", "^7", &[]))
            .collect();
        assert_eq!(picks, [Some("narrow"), Some("bare")]);
    }

    #[test]
    fn a_recorded_local_path_starts_from_its_importer() {
        let records = |recorded, value, importer| records_override(recorded, value, importer);
        assert!(records("file:bare", "file:./bare", "."));
        assert!(records("link:../../libs/x", "link:./libs/x", "packages/a"));
        assert!(records("link:../../../x", "link:../x", "packages/a"));
        assert!(!records("link:libs/x", "link:./libs/y", "packages/a"));
        assert!(!records("link:bare", "file:./bare", "."));
        assert!(records("7.6.0", "7.6.0", "packages/a"));
    }

    #[test]
    fn target_name_reads_through_ancestor_chains() {
        assert_eq!(target_name("parent>foo").as_deref(), Some("foo"));
        assert_eq!(target_name("**/foo").as_deref(), Some("foo"));
        assert_eq!(
            target_name("parent/@scope/foo@>1.0.0").as_deref(),
            Some("@scope/foo")
        );
        assert_eq!(target_name("foo>**"), None);
    }

    #[test]
    fn bare_name_rule_matches_anywhere() {
        let r = rule("foo", "1.0.0");
        assert!(matches(&r, "foo", "^1", &[]));
        assert!(matches(&r, "foo", "^1", &[anc("bar", "2.0.0")]));
        assert!(!matches(&r, "other", "^1", &[]));
    }

    #[test]
    fn parent_chain_requires_matching_ancestor() {
        let r = rule("parent>foo", "1.0.0");
        assert!(matches(&r, "foo", "^1", &[anc("parent", "1.0.0")]));
        assert!(!matches(&r, "foo", "^1", &[anc("other", "1.0.0")]));
        assert!(!matches(&r, "foo", "^1", &[]));
    }

    #[test]
    fn wildcard_absorbs_any_ancestor_depth() {
        let r = rule("**/foo", "1.0.0");
        assert!(matches(&r, "foo", "^1", &[]));
        assert!(matches(
            &r,
            "foo",
            "^1",
            &[anc("a", "1.0.0"), anc("b", "1.0.0")]
        ));
    }

    #[test]
    fn target_version_req_filters_by_range() {
        let r = rule("foo@<2", "1.9.0");
        // Range whose lower bound is 1.x matches <2.
        assert!(matches(&r, "foo", "^1.0.0", &[]));
        // Range whose lower bound is 3.x does not.
        assert!(!matches(&r, "foo", "^3.0.0", &[]));
    }

    #[test]
    fn target_version_req_matches_when_range_overlaps_above_lower_bound() {
        // A range-selector override whose lower bound is *above* the
        // declared range's lower bound, but whose range still overlaps
        // it, must apply — matching pnpm's `semver.intersects`. Declared
        // `^7.0.0` (>=7.0.0 <8.0.0) overlaps selector `>=7.5.0` (a real
        // version like 7.8.4 satisfies both), so a security/compat
        // downgrade keyed on the range fires instead of silently
        // dropping. Regression for the lower-bound-probe limitation.
        let r = rule("semver@>=7.5.0", "7.3.8");
        assert!(matches(&r, "semver", "^7.0.0", &[]));
    }

    #[test]
    fn target_version_req_does_not_match_disjoint_range() {
        // Guardrail: a selector that genuinely cannot share any version
        // with the declared range must still be skipped. `^6.0.0`
        // (>=6.0.0 <7.0.0) does not intersect `>=8`.
        let r = rule("is-number@>=8", "7.0.0");
        assert!(!matches(&r, "is-number", "^6.0.0", &[]));
    }

    #[test]
    fn parent_version_req_filters_ancestors() {
        let r = rule("parent@^1>foo", "1.0.0");
        assert!(matches(&r, "foo", "^1", &[anc("parent", "1.5.0")]));
        assert!(!matches(&r, "foo", "^1", &[anc("parent", "2.0.0")]));
    }

    #[test]
    fn parent_chain_anchors_at_direct_parent() {
        // `b>c` matches when c's *direct* parent is b, regardless of
        // what's above b. Ancestors are outermost-first, so `a` is
        // further from c (root side) and `b` is the innermost frame
        // (c's immediate parent).
        let r = rule("b>c", "1.0.0");
        let ancestors = [anc("a", "1.0.0"), anc("b", "1.0.0")];
        assert!(matches(&r, "c", "^1", &ancestors));
    }

    #[test]
    fn parent_chain_rejects_skipped_ancestor() {
        // pnpm's `>` is a direct-dep relation. `a>c` must NOT match
        // when c's direct parent is b, even if `a` is higher up.
        let r = rule("a>c", "1.0.0");
        let ancestors = [anc("a", "1.0.0"), anc("b", "1.0.0")];
        assert!(!matches(&r, "c", "^1", &ancestors));
    }

    #[test]
    fn wildcard_in_parent_chain_absorbs_skipped_ancestors() {
        // `a>**>c` matches when a is somewhere above c, regardless
        // of what sits between them.
        let r = rule("a>**>c", "1.0.0");
        let ancestors = [anc("a", "1.0.0"), anc("x", "1.0.0"), anc("b", "1.0.0")];
        assert!(matches(&r, "c", "^1", &ancestors));
    }
}
