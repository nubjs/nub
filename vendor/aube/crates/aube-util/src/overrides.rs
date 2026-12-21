//! Parsing and matching for pnpm/yarn override selector keys.
//!
//! The manifest layer hands us a `BTreeMap<String, String>` where keys
//! may be any of:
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

use std::collections::BTreeMap;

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
}

/// Compile a map of raw selector keys → replacement specs into a list
/// of `OverrideRule`s. Keys that don't parse are logged at trace level
/// and dropped. The input map's BTreeMap ordering is preserved, which
/// happens to give scope-then-name lexicographic ordering — fine for
/// deterministic rule application since our matcher picks the first
/// hit and the manifest already merged the precedence tiers.
pub fn compile(raw: &BTreeMap<String, String>) -> Vec<OverrideRule> {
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
/// last in [`compile`]'s order (the manifest's key order) wins.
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
    most_specific(rules, ancestors, is_match)
        .last()
        .map(|r| r.replacement.clone())
}

/// The matching rules that tie on specificity, in [`compile`]'s order.
fn most_specific<'a>(
    rules: &'a [OverrideRule],
    ancestors: &[(String, String)],
    is_match: impl Fn(&OverrideRule, &[AncestorFrame<'_>]) -> bool,
) -> Vec<&'a OverrideRule> {
    let frames: Vec<AncestorFrame<'_>> = ancestors
        .iter()
        .map(|(n, v)| AncestorFrame {
            name: n,
            version: v,
        })
        .collect();
    let specificity = |r: &OverrideRule| {
        let named_parents = r.parents.iter().filter(|p| !p.is_wildcard()).count();
        named_parents * 2 + usize::from(r.target.version_req.is_some())
    };
    let matching: Vec<&OverrideRule> = rules.iter().filter(|r| is_match(r, &frames)).collect();
    let top = matching.iter().map(|r| specificity(r)).max();
    matching
        .into_iter()
        .filter(|r| Some(specificity(r)) == top)
        .collect()
}

/// The specifiers a lockfile may record for a root importer's direct
/// dependency declared as `spec`, which an override rewrote. `range` is
/// what resolution starts from: `spec`, or for a `catalog:` reference the
/// catalog's range.
///
/// Resolution takes the last of the most specific rules that apply, in key
/// order, and pnpm one of them by declaration order, which a sorted map
/// cannot see, so each of their replacements is one. When that pick changes
/// the range, resolution matches the overrides once more against the new
/// value and records what that second pass gives.
pub fn root_override_specs(
    rules: &[OverrideRule],
    name: &str,
    spec: &str,
    range: &str,
) -> Vec<String> {
    let catalog_reference = crate::pkg::is_catalog_spec(spec);
    let tied = most_specific(rules, &[], |r, frames| {
        if catalog_reference {
            matches_catalog_reference(r, name, spec, frames)
        } else {
            matches(r, name, spec, frames)
        }
    });
    let mut specs: Vec<String> = tied.iter().map(|r| r.replacement.clone()).collect();
    if let Some(first) = tied
        .last()
        .map(|r| r.replacement.as_str())
        .filter(|first| *first != "-" && *first != range)
    {
        specs.extend(pick_override_spec(rules, name, first, &[]));
    }
    specs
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
        let mut m = BTreeMap::new();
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
        let mut m = BTreeMap::new();
        m.insert("foo>".to_string(), "1".to_string());
        m.insert(">foo".to_string(), "1".to_string());
        m.insert("".to_string(), "1".to_string());
        assert!(compile(&m).is_empty());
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
