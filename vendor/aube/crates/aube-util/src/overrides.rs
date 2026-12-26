//! Parsing and matching for pnpm/yarn override selector keys.
//!
//! The manifest layer hands us an [`OverrideMap`] whose keys may be any of:
//!
//! - bare name: `lodash`, `@babel/core`
//! - version-pinned target: `lodash@<4.17.21`, `@scope/pkg@^1`
//! - pnpm parent chain: `foo>bar`, `foo@1>bar@<2`, `a>b>c`
//! - yarn wildcard / ancestor: `**/foo`, `parent/foo`, `@scope/parent/foo`
//! - npm nesting, `{"foo": {"bar": "1"}}` as the manifest layer writes it:
//!   `foo>**>bar`, whose `foo` is a *block* that holds the rule
//! - pnpm's newer ones, for which see [`KeySyntax`]: `foo@`, `@scope/*`, `foo:prod`
//!
//! Invalid or unparseable keys are silently dropped at parse time so
//! the resolver hot loop never has to deal with them.
//!
//! The resolver applies overrides through this module, and the
//! frozen-lockfile drift check in aube-lockfile, which the resolver
//! depends on, asks it which override resolution applied. One module
//! means one answer to which key claims a dependency and which wins.

use indexmap::IndexMap;
use std::borrow::Cow;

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
    /// The nested objects that hold the rule, outermost first; see [`Blocks`].
    pub block: Vec<Segment>,
    pub parents: Vec<Segment>,
    pub target: Segment,
    /// The only section it goes for, if it names one.
    pub section: Option<Section>,
    /// `None` for a package that holds an object and is itself left alone.
    pub replacement: Option<String>,
    /// The raw selector key, preserved for debug tracing / error
    /// messages. Never used for matching. Empty where [`compile`] adds a rule
    /// for the package that holds an object.
    pub raw_key: String,
}

/// The section of a manifest that declares a dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Prod,
    Dev,
    Optional,
    Peer,
}

/// A dependency that an override may go for.
#[derive(Debug, Clone, Copy)]
pub struct Declared<'a> {
    pub name: &'a str,
    pub spec: &'a str,
    /// `spec`, or for a `catalog:` reference the catalog's range.
    pub range: &'a str,
    /// `None` where that isn't known. No override for one section goes for it then.
    pub section: Option<Section>,
}

impl<'a> Declared<'a> {
    pub fn new(name: &'a str, spec: &'a str, section: Option<Section>) -> Self {
        Self {
            name,
            spec,
            range: spec,
            section,
        }
    }

    pub fn with_range(self, range: &'a str) -> Self {
        Self { range, ..self }
    }
}

/// How the project's package manager reads a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySyntax {
    pub empty_range: EmptyRange,
    /// `*` stands for any part of a name, and `:prod`, `:optional`, or `:peer` behind a
    /// target for the one section that it goes for. To the others such a key is no name.
    pub patterns: bool,
}

impl KeySyntax {
    /// The current pnpm.
    pub const CURRENT: Self = Self {
        empty_range: EmptyRange::Admitting,
        patterns: true,
    };
}

/// What `foo@` stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyRange {
    Nothing,
    /// The same as `foo`.
    Absent,
    /// Every range of `foo` that admits the replacement, unless another override applies.
    Admitting,
}

/// One parsed segment of a selector — a package name plus an optional
/// semver range. The `**` wildcard is represented by an empty `name`;
/// matching treats it as "absorb any number of ancestors" (including
/// zero) during parent-chain evaluation. A `*` in a name stands for any
/// text, and an empty range is [`EmptyRange::Admitting`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Segment {
    pub name: String,
    pub version_req: Option<String>,
    /// Every key is asked about every dependency, so this isn't looked for each time.
    is_pattern: bool,
}

impl Segment {
    /// In [`Blocks`], a package that is overridden and holds no object.
    const HOLDS_NOTHING: Self = Self {
        name: String::new(),
        version_req: None,
        is_pattern: false,
    };

    fn new(name: String, version_req: Option<&str>) -> Self {
        Self {
            is_pattern: name.contains('*'),
            version_req: version_req.map(str::to_string),
            name,
        }
    }

    /// Bun's reading of `parent` or `child` in `parent>child`. A parent is matched by
    /// its installed version, so its range names no alias or `catalog:`.
    fn read_as_bun(mut self, parent: bool) -> Option<Self> {
        if let Some(req) = &mut self.version_req {
            let plain = req.strip_prefix("npm:").unwrap_or(req);
            if aube_semver::Range::parse(plain).is_some() {
                *req = plain.to_string();
            } else if parent || !(crate::pkg::is_npm_spec(req) || crate::pkg::is_catalog_spec(req))
            {
                return None;
            }
        }
        Some(self)
    }

    fn wildcard() -> Self {
        Self::new(String::new(), None)
    }

    pub fn is_wildcard(&self) -> bool {
        self.name.is_empty()
    }

    pub fn is_pattern(&self) -> bool {
        self.is_pattern
    }

    /// Whether the key ends in an `@`; see [`OverrideRule::converges`].
    pub fn converges(&self) -> bool {
        self.version_req.as_deref() == Some("")
    }

    pub fn names(&self, package: &str) -> bool {
        if !self.is_pattern {
            return self.name == package;
        }
        let mut parts = self.name.split('*');
        let first = parts.next().unwrap_or_default();
        let last = parts.next_back().unwrap_or_default();
        let rest = package.strip_prefix(first);
        let Some(mut rest) = rest.and_then(|rest| rest.strip_suffix(last)) else {
            return false;
        };
        parts.all(|part| {
            let found = rest.split_once(part);
            found.map(|(_, after)| rest = after).is_some()
        })
    }

    /// Whether `broad`, which names the same package, claims every version this segment
    /// does. A range npm cannot parse covers only the same text.
    fn covered_by(&self, broad: &Segment) -> bool {
        (self.name == broad.name || self.is_pattern() || broad.is_pattern())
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
    pub fn claims_range(&self, declared: &str) -> bool {
        self.version_req.as_deref().is_none_or(|req| {
            req == declared
                || aube_semver::Range::parse(declared)
                    .zip(aube_semver::Range::parse(req))
                    .is_some_and(|(declared, req)| declared.intersects(&req))
        })
    }

    /// [`Self::claims_range`], with the `npm:` that Yarn 2 and later put before a range
    /// left out. To pnpm such a selector claims nothing, or is an error.
    fn claims_range_as_nub(&self, declared: &str) -> bool {
        let plain = |spec| match crate::pkg::parse_npm_spec(spec) {
            Some(crate::pkg::NpmSpec::Range(range)) => range,
            _ => spec,
        };
        let version_req = self.version_req.as_deref().map(plain);
        let segment = Segment::new(self.name.clone(), version_req);
        segment.claims_range(plain(declared))
    }

    /// Bun's `range_selects`: a selector with a range claims a range it meets,
    /// and one that names an alias or a `catalog:` only another of the same. One
    /// without claims all but an alias.
    fn claims_range_as_bun(&self, declared: &str) -> bool {
        let alias = |spec| match crate::pkg::parse_npm_spec(spec)? {
            crate::pkg::NpmSpec::Alias { name, .. } => Some(name),
            crate::pkg::NpmSpec::Range(_) => None,
        };
        let Some(req) = self.version_req.as_deref() else {
            return alias(declared).is_none();
        };
        if crate::pkg::is_catalog_spec(req) || crate::pkg::is_catalog_spec(declared) {
            let named = |spec: &str| {
                let name = spec.strip_prefix("catalog:")?;
                Some(if name.is_empty() { "default" } else { name }.to_string())
            };
            return named(req).is_some_and(|name| Some(name) == named(declared));
        }
        let range = |spec| aube_semver::Range::parse(crate::pkg::strip_alias_prefix(spec));
        alias(req) == alias(declared)
            && range(declared)
                .zip(range(req))
                .is_some_and(|(declared, req)| declared.intersects(&req))
    }

    /// npm's `getEdgeRule`: an alias is read by its own range, and a tag or a
    /// path, which holds none to compare, is claimed. A selector's `npm:` is
    /// Yarn's spelling of a plain range.
    fn claims_range_as_npm(&self, declared: &str) -> bool {
        let range = |spec| aube_semver::Range::parse(crate::pkg::strip_alias_prefix(spec));
        self.version_req.as_deref().is_none_or(|req| {
            range(declared)
                .zip(range(req))
                .is_none_or(|(declared, req)| declared.intersects(&req))
        })
    }
}

impl std::fmt::Display for Segment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.version_req {
            Some(req) => write!(f, "{}@{req}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

impl OverrideRule {
    /// Whether the selector names `name` in `section` under `ancestors` and `blocks`,
    /// whatever range the dependency declares.
    pub fn claims(
        &self,
        name: &str,
        section: Option<Section>,
        ancestors: &[AncestorFrame<'_>],
        blocks: &Blocks,
    ) -> bool {
        blocks
            .each()
            .any(|block| self.claims_in(name, section, ancestors, block))
    }

    fn claims_in(
        &self,
        name: &str,
        section: Option<Section>,
        ancestors: &[AncestorFrame<'_>],
        block: &[Segment],
    ) -> bool {
        self.names(name, section)
            && block.starts_with(&self.block)
            && match_parent_chain(&self.parents, ancestors)
    }

    /// Whether a dependency on `name` in `section` is one it can go for.
    pub fn names(&self, name: &str, section: Option<Section>) -> bool {
        self.target.names(name) && (self.section.is_none() || self.section == section)
    }

    /// Whether it gives its version only to the ranges that admit it, and only where no
    /// other override applies.
    pub fn converges(&self) -> bool {
        self.target.converges()
    }

    /// Whether it goes for every dependency on what it names.
    pub fn gives_everywhere(&self) -> bool {
        self.block.is_empty()
            && self.parents.is_empty()
            && self.section.is_none()
            && self.target.version_req.is_none()
    }

    /// Only a plain range can admit a version, and `""` admits all.
    fn converges_on(&self, spec: &str) -> bool {
        self.replacement
            .as_deref()
            .zip(aube_semver::Range::parse(spec))
            .is_some_and(|(version, range)| range.satisfies_str(version))
    }

    /// The block below a dependency this rule decides: the one its package
    /// holds, or else the one that holds the rule.
    fn block_below(&self, rules: &[OverrideRule]) -> Vec<Segment> {
        let mut below = self.block.clone();
        below.push(self.target.clone());
        if !rules.iter().any(|rule| rule.block.starts_with(&below)) {
            below.pop();
        }
        below
    }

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

/// npm's nested overrides in force on a path, as npm's `OverrideSet` tracks
/// them. In `{"a": {"b": "1"}}` the object is `a`'s *block*. A path enters it at
/// a dependency the key `a` decides, and it holds from there down, until a rule
/// outside it decides one.
///
/// Each block is given by the packages that hold it, outermost first, and the
/// blocks around it hold too. There are several where paths meet at a package:
/// that resolves its dependencies once, so it takes the overrides of each path.
/// None is what a path starts from, with the rules no object holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Blocks(Vec<Vec<Segment>>);

impl Blocks {
    pub const NONE: Self = Self(Vec::new());

    fn new(mut blocks: Vec<Vec<Segment>>) -> Self {
        blocks.sort();
        blocks.dedup();
        let all = blocks.clone();
        blocks.retain(|block| {
            let around = |other: &Vec<Segment>| other != block && other.starts_with(block);
            !block.is_empty() && !all.iter().any(around)
        });
        Self(blocks)
    }

    pub fn join(&self, other: &Self) -> Self {
        Self::new([&self.0[..], &other.0].concat())
    }

    /// Those of each path alone.
    pub fn apart(&self) -> impl Iterator<Item = Self> {
        self.each().map(|block| Self::new(vec![block.to_vec()]))
    }

    /// Without what only [`OverrideSelection::enter_as_npm`] tells apart.
    pub fn holding(&self) -> Self {
        let mut blocks = self.0.clone();
        for block in &mut blocks {
            block.retain(|holder| *holder != Segment::HOLDS_NOTHING);
        }
        Self::new(blocks)
    }

    fn each(&self) -> impl Iterator<Item = &[Segment]> {
        let outside = self.0.is_empty().then_some(&[][..]);
        self.0.iter().map(Vec::as_slice).chain(outside)
    }
}

/// What an override's selector is matched against above a dependency.
#[derive(Debug, Clone, Copy)]
pub struct Above<'a> {
    /// Names and versions, outermost first. A direct dependency has its importer.
    pub parents: &'a [(String, String)],
    pub blocks: &'a Blocks,
}

/// Compile a map of raw selector keys → replacement specs into a list
/// of `OverrideRule`s, in declaration order. Keys that don't parse are
/// logged at trace level and dropped.
pub fn compile(raw: &OverrideMap) -> Vec<OverrideRule> {
    compile_as(raw, crate::engine_context().override_keys())
}

fn compile_as(raw: &OverrideMap, syntax: KeySyntax) -> Vec<OverrideRule> {
    let mut out: Vec<OverrideRule> = Vec::with_capacity(raw.len());
    for (k, v) in raw {
        let Some(Key {
            block,
            parents,
            target,
            section,
        }) = Key::parse(k, syntax)
        else {
            tracing::trace!("ignoring unparseable override selector {k:?}");
            continue;
        };
        // `{"a@1": {"b": "2"}}` overrides `a` as well, to the range its key gives.
        for depth in 0..block.len() {
            let holder = &block[depth];
            let known = |rule: &OverrideRule| {
                rule.block == block[..depth] && rule.parents.is_empty() && rule.target == *holder
            };
            if !out.iter().any(known) {
                let range = holder.version_req.as_ref().filter(|req| {
                    req.as_str() != "*" && aube_semver::Range::parse(req.as_str()).is_some()
                });
                out.push(OverrideRule {
                    block: block[..depth].to_vec(),
                    parents: Vec::new(),
                    target: holder.clone(),
                    section: None,
                    replacement: range.cloned(),
                    raw_key: String::new(),
                });
            }
        }
        let rule = OverrideRule {
            block,
            parents,
            target,
            section,
            replacement: Some(v.clone()),
            raw_key: k.clone(),
        };
        let added = |other: &&mut OverrideRule| {
            other.raw_key.is_empty()
                && (&other.block, &other.parents, &other.target, other.section)
                    == (&rule.block, &rule.parents, &rule.target, rule.section)
        };
        match out.iter_mut().find(added) {
            Some(added) => *added = rule,
            None => out.push(rule),
        }
    }
    out
}

/// A selector key, taken apart.
struct Key {
    block: Vec<Segment>,
    parents: Vec<Segment>,
    target: Segment,
    section: Option<Section>,
}

impl Key {
    fn parse(key: &str, syntax: KeySyntax) -> Option<Self> {
        let (block, key) = match key.rsplit_once(">**>") {
            Some((holders, key)) => {
                let holder = |holder| {
                    let mut holder = parse_segment(holder)?;
                    holder.version_req.take_if(|range| range.is_empty());
                    Some(holder)
                };
                let holders = holders.split(">**>").map(holder);
                (holders.collect::<Option<_>>()?, key)
            }
            None => (Vec::new(), key),
        };
        let (key, section) = syntax.split_section(key);
        let (parents, mut target) = parse_selector(key)?;
        if target.is_wildcard() {
            target.name = "**".to_string();
        }
        let has_pattern = (block.iter().chain(&parents).chain([&target])).any(Segment::is_pattern);
        if has_pattern && !syntax.patterns {
            return None;
        }
        if target.converges() {
            match syntax.empty_range {
                EmptyRange::Absent => target.version_req = None,
                EmptyRange::Admitting
                    if !target.is_pattern()
                        && section.is_none()
                        && parents.is_empty()
                        && block.is_empty() => {}
                _ => return None,
            }
        }
        Some(Self {
            block,
            parents,
            target,
            section,
        })
    }
}

impl KeySyntax {
    /// Take the section off the end of a selector.
    fn split_section(self, key: &str) -> (&str, Option<Section>) {
        if !self.patterns {
            return (key, None);
        }
        let sections = [
            (":prod", Section::Prod),
            (":optional", Section::Optional),
            (":peer", Section::Peer),
        ];
        let mut found = (sections.into_iter())
            .filter_map(|(end, section)| Some((key.strip_suffix(end)?, Some(section))));
        found.next().unwrap_or((key, None))
    }
}

/// What is wrong with an override for `foo@`, as pnpm finds it: such a key names one package
/// alone, and its value is a version. Catalogs are already resolved. [`compile`] drops a key
/// that names more.
pub fn misused_empty_range(overrides: &OverrideMap) -> Option<String> {
    misused_empty_range_as(overrides, crate::engine_context().override_keys())
}

fn misused_empty_range_as(overrides: &OverrideMap, syntax: KeySyntax) -> Option<String> {
    let mut overrides = overrides.iter();
    overrides.find_map(|(key, value)| {
        if syntax.empty_range != EmptyRange::Admitting {
            return None;
        }
        let (selector, section) = syntax.split_section(key);
        let (parents, target) = parse_selector(selector)?;
        if !target.converges() {
            return None;
        }
        let is_pattern = syntax.patterns && target.is_pattern();
        if is_pattern || section.is_some() || !parents.is_empty() {
            return Some(format!(
                "override {key:?} can't be used: a name that ends in \"@\" takes no parent, \
                 \"*\", or section"
            ));
        }
        (aube_semver::Version::parse(value).is_none())
            .then(|| format!("override {key:?} needs an exact version, not {value:?}"))
    })
}

fn parse_selector(key: &str) -> Option<(Vec<Segment>, Segment)> {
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
    let target = segments.pop()?;
    Some((segments, target))
}

/// Split a selector key into its segment strings. pnpm uses `>` as a
/// hard separator between `name[@versionreq]` segments; yarn uses `/`
/// and expects scoped names to count as a single segment. Both passes
/// are applied because a yarn-style selector may contain `>` inside a
/// version comparator.
fn split_segments(key: &str) -> Option<Vec<&str>> {
    let mut out: Vec<&str> = Vec::new();
    for part in split_arrows(key)? {
        split_slash_segments(part, &mut out)?;
    }
    Some(out)
}

/// Split a selector key at pnpm's `>`. That isn't a blind
/// `str::split('>')` because a `>` is also legal inside a version req
/// (`>=2`, `>1.0.0`). pnpm recognizes a parent delimiter with
/// `/[^ |@]>/`: a `>` preceded by a space, `|`, or `@` remains part of
/// the range, and every other `>` is a boundary. Bun adds the `:` of
/// Yarn's `foo@npm:>=1`, which no name ends in.
fn split_arrows(key: &str) -> Option<Vec<&str>> {
    let mut parts: Vec<&str> = Vec::new();
    let bytes = key.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'>' && i == 0 {
            return None;
        }
        if bytes[i] == b'>' && !matches!(bytes[i - 1], b' ' | b'|' | b'@' | b':') {
            // Segment boundary.
            if start == i {
                return None; // empty segment, e.g. `>foo` or `foo>>bar`
            }
            parts.push(&key[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    if start >= bytes.len() {
        return None; // key ended on `>`
    }
    parts.push(&key[start..]);
    Some(parts)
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
            // Bun and Yarn name an alias's target in a range: `foo@npm:@scope/bar@^1`.
            let name = current
                .rsplit_once("npm:")
                .map_or(current, |(_, name)| name);
            let looks_like_scope = name.starts_with('@') && !name.contains('/');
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
            if pkg_tail.is_empty() {
                return None;
            }
            let name = format!("@{}/{}", &after_at[..slash], pkg_tail);
            Some(Segment::new(name, Some(req)))
        } else {
            Some(Segment::new(format!("@{after_at}"), None))
        }
    } else if let Some(at) = seg.find('@') {
        let name = &seg[..at];
        let req = &seg[at + 1..];
        if name.is_empty() {
            return None;
        }
        Some(Segment::new(name.to_string(), Some(req)))
    } else {
        Some(Segment::new(seg.to_string(), None))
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
    if !last.names(frame.name) {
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

pub fn ancestor_frames(ancestors: &[(String, String)]) -> Vec<AncestorFrame<'_>> {
    ancestors
        .iter()
        .map(|(n, v)| AncestorFrame {
            name: n,
            version: v,
        })
        .collect()
}

/// Which override applies when several match one dependency. Under every order
/// a rule in an inner block goes ahead of one further out, and then one that
/// names parents ahead of one that does not. Next, a name goes ahead of a
/// pattern, for a parent first, and a rule for one section ahead of the rest.
/// One that converges is the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionOrder {
    /// The first declared, as npm and Yarn pick.
    Declared,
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
    /// One with a range on its parent, then one with a range on the target, then
    /// the first by the text of the two.
    RangeText,
}

/// How a dependency's override is selected and read: as the project's package
/// manager does, and as the current pnpm does for a project with none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverrideSelection {
    pub order: SelectionOrder,
    /// Match a `catalog:` dependency by the catalog's range, rather than by
    /// the reference text, which only a bare selector or that same text claims.
    pub catalog_ranges: bool,
    pub ranges: RangeMatching,
    /// Measure a `workspace:` path from each project it lands in, as pnpm did
    /// until it began to measure it from the workspace root, like `link:`.
    pub workspace_paths_per_project: bool,
}

/// Which dependencies a selector's range claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeMatching {
    /// What it cannot be compared with, only by the same text.
    Pnpm,
    /// As `Pnpm`, and a range by itself where Yarn's `npm:` precedes it.
    Nub,
    /// What it cannot be compared with, always.
    Npm,
    /// Ranges and aliases apart from each other, and nothing else.
    Bun,
    /// None: a key is a package name, and so one with a range or a parent claims nothing.
    BunNames,
}

impl OverrideSelection {
    /// The current pnpm's.
    pub const CURRENT: Self = Self::ALL[0];

    /// That of a project of Nub's own: the current pnpm's, for selectors from
    /// `resolutions` too.
    pub const NUB: Self = Self {
        ranges: RangeMatching::Nub,
        ..Self::CURRENT
    };

    /// npm's, and Yarn's save that it compares ranges by their text.
    pub const NPM: Self = Self {
        order: SelectionOrder::Declared,
        catalog_ranges: false,
        ranges: RangeMatching::Npm,
        workspace_paths_per_project: false,
    };

    /// Bun's.
    pub const BUN: Self = Self {
        order: SelectionOrder::RangeText,
        ranges: RangeMatching::Bun,
        ..Self::NPM
    };

    /// Bun's before 1.4.
    pub const BUN_NAMES: Self = Self {
        ranges: RangeMatching::BunNames,
        ..Self::BUN
    };

    /// Every selection a pnpm still in use makes, the current one first.
    pub const ALL: [Self; 10] = [
        Self::pnpm(SelectionOrder::Narrowest, true),
        Self::pnpm(SelectionOrder::FirstDeclared, true),
        Self::pnpm(SelectionOrder::FirstDeclared, false),
        Self::pnpm(SelectionOrder::FirstDeclared, false).per_project(),
        Self::pnpm(SelectionOrder::LastDeclared { node_26: false }, false).per_project(),
        Self::pnpm(SelectionOrder::LastDeclared { node_26: true }, false).per_project(),
        Self::pnpm(SelectionOrder::LastDeclared { node_26: false }, false),
        Self::pnpm(SelectionOrder::LastDeclared { node_26: true }, false),
        Self::pnpm(SelectionOrder::LastDeclared { node_26: false }, true),
        Self::pnpm(SelectionOrder::LastDeclared { node_26: true }, true),
    ];

    const fn pnpm(order: SelectionOrder, catalog_ranges: bool) -> Self {
        Self {
            order,
            catalog_ranges,
            ranges: RangeMatching::Pnpm,
            workspace_paths_per_project: false,
        }
    }

    const fn per_project(self) -> Self {
        Self {
            workspace_paths_per_project: true,
            ..self
        }
    }

    /// The selections the pnpm release `(major, minor, patch)` makes, by the
    /// Node that runs it.
    pub fn of_pnpm(release: (u64, u64, u64)) -> &'static [Self] {
        let all: &'static [Self] = &Self::ALL;
        match release {
            (..=10, ..) | (11, ..=27, _) | (11, 28, ..=6) => &all[4..6],
            (11, 28, ..=11) => &all[6..8],
            (11, 28, 12) => &all[8..],
            (12, ..=14, _) => &all[3..4],
            (12, ..=19, _) => &all[2..3],
            (12, 20..=21, _) => &all[1..2],
            _ => &all[..1],
        }
    }

    /// Whether a relative path in the replacement `value` starts at the
    /// workspace root, rather than at the project whose dependency it replaces.
    pub fn starts_at_root(self, value: &str) -> bool {
        !(self.workspace_paths_per_project
            && matches!(
                crate::pkg::parse_workspace_spec(value),
                Some(crate::pkg::WorkspaceSpec::Path(_))
            ))
    }

    /// Whether the replacement `value` is the workspace project the dependency is
    /// named after, if there is one. To Bun that goes for a `workspace:` path too.
    pub fn names_the_member(self, value: &str) -> bool {
        matches!(self.ranges, RangeMatching::Bun | RangeMatching::BunNames)
            && matches!(
                crate::pkg::parse_workspace_spec(value),
                Some(crate::pkg::WorkspaceSpec::Path(_))
            )
    }

    /// Whether the specifier `recorded` for a dependency of the importer at
    /// `importer_path` is the replacement `value`. A relative path that starts at
    /// the root is recorded from the importer, normalized. A lockfile may hold a
    /// `file:` or `link:` path as the override writes it, but not a `workspace:`
    /// path: that names another folder to the pnpm that starts it at the importer.
    pub fn records(self, recorded: &str, value: &str, importer_path: &str) -> bool {
        let same_path = |protocol: &str| {
            let (recorded, value) = recorded
                .strip_prefix(protocol)
                .zip(value.strip_prefix(protocol))?;
            let recorded = std::path::Path::new(importer_path).join(recorded);
            let normalize = crate::path::normalize_dep_path;
            Some(normalize(&recorded.to_string_lossy()) == normalize(value))
        };
        if let Some(crate::pkg::WorkspaceSpec::Path(_)) = crate::pkg::parse_workspace_spec(value)
            && self.starts_at_root(value)
        {
            return same_path("workspace:").unwrap_or_default();
        }
        recorded == value
            || same_path("file:")
                .or_else(|| same_path("link:"))
                .unwrap_or_default()
    }

    /// `parents` as a selector names them. The last one, which declares the dependency,
    /// goes by the name in its own manifest, `real_name` when it is installed under
    /// another. For npm it goes by the installed one.
    pub fn named_parents<'a>(
        self,
        parents: &'a [(String, String)],
        real_name: Option<&str>,
    ) -> Cow<'a, [(String, String)]> {
        match (real_name, parents.split_last()) {
            (Some(name), Some(((_, version), above))) if self.ranges != RangeMatching::Npm => {
                let mut named = above.to_vec();
                named.push((name.to_string(), version.clone()));
                Cow::Owned(named)
            }
            _ => Cow::Borrowed(parents),
        }
    }

    /// Whether `rule`, which names the dependency, claims the range that is declared for it.
    pub fn claims(self, rule: &OverrideRule, declared: Declared<'_>) -> bool {
        if rule.converges() {
            return rule.converges_on(declared.spec);
        }
        let declared = match self.catalog_ranges {
            true => declared.range,
            false => declared.spec,
        };
        match self.ranges {
            RangeMatching::Npm if !crate::pkg::is_catalog_spec(declared) => {
                rule.target.claims_range_as_npm(declared)
            }
            RangeMatching::Npm | RangeMatching::Pnpm => rule.target.claims_range(declared),
            RangeMatching::Nub => rule.target.claims_range_as_nub(declared),
            RangeMatching::Bun => rule.target.claims_range_as_bun(declared),
            RangeMatching::BunNames => {
                rule.raw_key == rule.target.name && rule.target.claims_range_as_bun(declared)
            }
        }
    }

    /// The replacement for a dependency.
    pub fn pick<'a>(
        self,
        rules: &'a [OverrideRule],
        declared: Declared<'_>,
        above: Above<'_>,
    ) -> Option<&'a str> {
        self.enter(rules, declared, above).0
    }

    /// What [`Self::pick`] gives, with the blocks in force below the dependency.
    /// A key's range replaces no directory, such as a linked workspace project.
    pub fn enter<'a>(
        self,
        rules: &'a [OverrideRule],
        declared: Declared<'_>,
        above: Above<'_>,
    ) -> (Option<&'a str>, Blocks) {
        let (rule, below) = self.enter_rule(rules, declared, above);
        (rule.and_then(|rule| rule.replacement.as_deref()), below)
    }

    /// [`Self::enter`], with the rule in place of what it gives.
    pub fn enter_rule<'a>(
        self,
        rules: &'a [OverrideRule],
        declared: Declared<'_>,
        above: Above<'_>,
    ) -> (Option<&'a OverrideRule>, Blocks) {
        let below = |rule: &OverrideRule| rule.block_below(rules);
        let (rule, below) = self.decide(rules, declared, above, below);
        let spec = declared.spec;
        let directory = crate::pkg::is_link_spec(spec)
            || crate::pkg::is_file_spec(spec)
            || crate::pkg::is_workspace_spec(spec);
        let rule = rule.filter(|rule| !directory || !rule.raw_key.is_empty());
        (rule, below)
    }

    /// The blocks below a dependency as npm tells them apart, for [`Blocks::apart`]. To npm, a
    /// package that is overridden is one even if it holds nothing. Where different ones meet
    /// at a package, npm goes by what is around them all.
    pub fn enter_as_npm(
        self,
        rules: &[OverrideRule],
        name: &str,
        range: &str,
        above: Above<'_>,
    ) -> Blocks {
        if rules.iter().all(|rule| rule.block.is_empty()) {
            return Blocks::NONE;
        }
        let below = |rule: &OverrideRule| {
            let mut below = rule.block_below(rules);
            if below == rule.block {
                below.push(Segment::HOLDS_NOTHING);
            }
            below
        };
        let declared = Declared::new(name, range, None);
        self.decide(rules, declared, above, below).1
    }

    /// The blocks in force below a package of which a lockfile holds only the
    /// version. `None` where they hang on the range that was declared for it:
    /// `{"a@1": {".": "2.0.0", "b": "1"}}` moves an `a` declared as `^1` to a
    /// version another dependent may have declared.
    pub fn enter_installed(
        self,
        rules: &[OverrideRule],
        (name, section): (&str, Option<Section>),
        installed: &str,
        above: Above<'_>,
    ) -> Option<Blocks> {
        let version = installed.rsplit('@').next().unwrap_or(installed);
        let frames = ancestor_frames(above.parents);
        let always = |rule: &OverrideRule| rule.target.version_req.is_none();
        let gives = |rule: &OverrideRule| {
            let value = rule.replacement.as_deref();
            value.is_none_or(|value| {
                let value = crate::pkg::strip_alias_prefix(value);
                aube_semver::parse_range(value).is_err() || version_in_req(version, value)
            })
        };
        // The empty range of one that converges holds no version.
        let in_key = |rule: &OverrideRule| {
            let key = rule.target.version_req.as_deref();
            key.is_none_or(|key| version_in_req(version, key))
        };
        let mut below = Vec::new();
        for block in above.blocks.each() {
            let decides = |claims: &dyn Fn(&OverrideRule) -> bool| {
                self.deciding(rules, (name, section), &frames, block, claims)
            };
            // Either the declared range holds the version, and so meets every key
            // that does, or a rule that gives this version claimed another range.
            let declared = decides(&in_key);
            let named = rules.iter().filter(|rule| rule.target.names(name));
            let moved = named.filter(|rule| {
                let claims = |other: &OverrideRule| std::ptr::eq(other, *rule) || always(other);
                let decided = decides(&claims);
                decided.is_some_and(|decided| std::ptr::eq(decided, *rule)) && gives(rule)
            });
            let mut reached = std::iter::once(declared)
                .filter(|rule| rule.is_none_or(gives))
                .chain(moved.map(Some))
                .map(|rule| rule.map_or_else(|| block.to_vec(), |rule| rule.block_below(rules)));
            let first = reached.next()?;
            if reached.any(|other| other != first) {
                return None;
            }
            below.push(first);
        }
        Some(Blocks::new(below))
    }

    fn decide<'a>(
        self,
        rules: &'a [OverrideRule],
        declared: Declared<'_>,
        above: Above<'_>,
        block_below: impl Fn(&OverrideRule) -> Vec<Segment>,
    ) -> (Option<&'a OverrideRule>, Blocks) {
        if !rules.iter().any(|rule| rule.target.names(declared.name)) {
            return (None, above.blocks.clone());
        }
        let named = (declared.name, declared.section);
        let claims = |rule: &OverrideRule| self.claims(rule, declared);
        let frames = ancestor_frames(above.parents);
        let mut decided: Vec<&OverrideRule> = Vec::new();
        let mut below = Vec::new();
        for block in above.blocks.each() {
            let rule = self.deciding(rules, named, &frames, block, &claims);
            below.push(rule.map_or_else(|| block.to_vec(), &block_below));
            decided.extend(rule);
        }
        // Paths that meet here and disagree take the first declared.
        let first = rules.iter().find(|rule| {
            rule.replacement.is_some() && decided.iter().any(|one| std::ptr::eq(*one, *rule))
        });
        (first, Blocks::new(below))
    }

    /// The rule that decides `name` of `section` in `block`, of those that claim its range.
    fn deciding<'a>(
        self,
        rules: &'a [OverrideRule],
        (name, section): (&str, Option<Section>),
        frames: &[AncestorFrame<'_>],
        block: &[Segment],
        claims: &dyn Fn(&OverrideRule) -> bool,
    ) -> Option<&'a OverrideRule> {
        let rank = |rule: &OverrideRule| {
            (
                rule.block.len(),
                !rule.converges(),
                rule.named_parents().count(),
                !rule.parents.iter().any(Segment::is_pattern),
                !rule.target.is_pattern(),
                rule.section.is_some(),
            )
        };
        let claiming =
            |rule: &&OverrideRule| rule.claims_in(name, section, frames, block) && claims(rule);
        let mut matching: Vec<_> = rules.iter().filter(claiming).collect();
        let first = matching.iter().map(|rule| rank(rule)).max();
        matching.retain(|rule| Some(rank(rule)) == first);
        self.order.pick(&matching)
    }
}

impl SelectionOrder {
    fn pick<'a>(self, matching: &[&'a OverrideRule]) -> Option<&'a OverrideRule> {
        let mut candidates = matching.iter().copied();
        match self {
            Self::Declared => candidates.next(),
            Self::Narrowest => candidates.find(|rule| {
                !matching
                    .iter()
                    .any(|other| other.covered_by(rule) && !rule.covered_by(other))
            }),
            Self::FirstDeclared => candidates
                .clone()
                .find(|rule| rule.target.version_req.is_some())
                .or_else(|| candidates.next()),
            Self::RangeText => candidates.min_by_key(|rule| {
                let parent = rule.parents.last().and_then(|p| p.version_req.as_deref());
                let target = rule.target.version_req.as_deref();
                (parent.is_none(), target.is_none(), parent, target)
            }),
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

/// The parent and the target of a key in Bun's `overrides` or `resolutions`, which
/// takes pnpm's `parent>child` and Yarn's `parent/child`. `None` for a key Bun
/// skips, such as one with two parents, or gives to no package, as it does with
/// Yarn's `**` in a key with pnpm's `>`.
pub fn bun_selector(key: &str) -> Option<(Option<Segment>, Segment)> {
    let (mut parents, target) = parse_selector(key)?;
    if target.is_wildcard() || parents.iter().chain([&target]).any(Segment::converges) {
        return None;
    }
    if split_arrows(key)?.len() == 1 {
        parents.retain(|parent| !parent.is_wildcard());
    }
    let parent = match (parents.pop(), &parents[..]) {
        (Some(parent), []) if !parent.is_wildcard() => Some(parent.read_as_bun(true)?),
        (None, _) => None,
        _ => return None,
    };
    Some((parent, target.read_as_bun(false)?))
}

/// `key` as pnpm writes it, which takes one parent at most and stops on a key with a
/// second `>` or a `/`. Says too whether it means less there: pnpm has no form for the
/// packages further below a parent. `None` for a key it can't write at all.
pub fn pnpm_selector(key: &str) -> Option<(String, bool)> {
    // The `/` in the address of a `file:` isn't Yarn's. No key of Yarn's has one.
    if key.replace("npm:", "").contains(':') {
        return Some((key.to_string(), false));
    }
    let syntax = crate::engine_context().override_keys();
    let Key {
        block,
        parents,
        target,
        ..
    } = Key::parse(key, syntax)?;
    let holders = (block.into_iter()).flat_map(|holder| [holder, Segment::wildcard()]);
    let above = holders.chain(parents).skip_while(Segment::is_wildcard);
    let (further, named): (Vec<_>, Vec<_>) = above.partition(Segment::is_wildcard);
    match &named[..] {
        [] => Some((target.to_string(), false)),
        [parent] => Some((format!("{parent}>{target}"), !further.is_empty())),
        _ => None,
    }
}

/// The package an override key targets, ancestor chains included
/// (`parent>foo`, `**/foo` and `parent/foo@^1` all target `foo`).
pub fn target(key: &str) -> Option<Segment> {
    let syntax = crate::engine_context().override_keys();
    Key::parse(key, syntax).map(|key| key.target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(key: &str, value: &str) -> OverrideRule {
        let mut m = OverrideMap::new();
        m.insert(key.to_string(), value.to_string());
        compile(&m).into_iter().next().unwrap()
    }

    fn matches(
        rule: &OverrideRule,
        name: &str,
        declared: &str,
        ancestors: &[AncestorFrame<'_>],
    ) -> bool {
        rule.claims(name, None, ancestors, &Blocks::default()) && rule.target.claims_range(declared)
    }

    fn asked<'a>(name: &'a str, spec: &'a str) -> Declared<'a> {
        Declared::new(name, spec, None)
    }

    fn below(parents: &[(String, String)]) -> Above<'_> {
        const OUTSIDE: &Blocks = &Blocks(Vec::new());
        Above {
            parents,
            blocks: OUTSIDE,
        }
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
                    OverrideSelection::of_pnpm(release)[0].pick(
                        &rules,
                        asked("semver", spec).with_range(range),
                        below(&parent)
                    ),
                    want[column],
                    "pnpm {release:?}, {spec}, {overrides:?}"
                );
            }
        }
        for (release, from_root) in [
            ((10, 34, 10), false),
            ((11, 28, 6), false),
            ((11, 28, 7), true),
            ((12, 14, 0), false),
            ((12, 15, 0), true),
            ((12, 30, 1), true),
        ] {
            let selection = OverrideSelection::of_pnpm(release)[0];
            assert_eq!(
                selection.starts_at_root("workspace:../ui"),
                from_root,
                "pnpm {release:?}"
            );
            assert!(selection.starts_at_root("link:../ui"));
        }
        // Past two matches, the Node running the older pnpm has a say.
        let rules = compile(
            &[DISJOINT, BARE, NARROW]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
        );
        let picks: Vec<_> = OverrideSelection::of_pnpm((10, 34, 4))
            .iter()
            .map(|selection| selection.pick(&rules, asked("semver", "^7"), below(&[])))
            .collect();
        assert_eq!(picks, [Some("narrow"), Some("bare")]);
    }

    #[test]
    fn a_name_that_ends_in_an_at_sign_takes_a_version_and_nothing_else() {
        let misuse = |key: &str, value: &str, syntax| {
            misused_empty_range_as(&[(key.to_string(), value.to_string())].into(), syntax)
        };
        let before_patterns = KeySyntax {
            patterns: false,
            ..KeySyntax::CURRENT
        };
        for (key, value) in [
            ("leaf@", "1.1.0"),
            ("leaf@", "v1.1.0"),
            ("leaf@", "1.1.0+x"),
            ("@acme/leaf@", "1.1.0"),
            ("leaf", "^1.1.0"),
            ("leaf@^1.0.0:prod", "^1.1.0"),
            ("mid@>leaf", "^1.1.0"),
        ] {
            assert_eq!(
                misuse(key, value, KeySyntax::CURRENT),
                None,
                "{key}: {value}"
            );
        }
        for value in [
            "=1.1.0",
            "^1.1.0",
            "1.1",
            "latest",
            "-",
            "npm:leap@1.1.0",
            "",
        ] {
            for syntax in [KeySyntax::CURRENT, before_patterns] {
                let message = misuse("leaf@", value, syntax).unwrap();
                assert!(message.ends_with(&format!("not {value:?}")), "{message}");
            }
        }
        for (key, before) in [("mid>leaf@", true), ("lea*@", false)] {
            let is_refused = misuse(key, "1.1.0", before_patterns).is_some();
            assert_eq!(is_refused, before, "{key} up to pnpm 12.16");
        }
        for key in ["mid>leaf@", "mid>**>leaf@", "lea*@", "leaf@:prod"] {
            assert!(misuse(key, "1.1.0", KeySyntax::CURRENT).is_some(), "{key}");
            let raw = OverrideMap::from([(key.to_string(), "1.1.0".to_string())]);
            let mut rules = compile_as(&raw, KeySyntax::CURRENT).into_iter();
            assert!(rules.all(|rule| rule.raw_key.is_empty()), "{key}");
        }
        for empty_range in [EmptyRange::Absent, EmptyRange::Nothing] {
            let syntax = KeySyntax {
                empty_range,
                patterns: false,
            };
            assert_eq!(misuse("mid>leaf@", "^1.1.0", syntax), None);
        }
    }

    /// What each package manager installs for a dependency of `mid`, measured with pnpm
    /// 10.34.10, 11.12.0, 11.13.0, 11.29.1, 12.0.0, 12.16.1, 12.17.0, and 12.28.0 to 12.30.1,
    /// npm 10.9.4 and 11.21.3, and Bun 1.4.2.
    #[test]
    fn each_package_manager_reads_the_keys_it_knows() {
        use Section::{Dev, Optional, Peer, Prod};
        const NAME: (&str, &str) = ("leaf", "name");
        const RANGE: (&str, &str) = ("leaf@^1.0.0", "range");
        const SAME: (&str, &str) = ("leaf@", "1.1.0");
        const PATTERN: (&str, &str) = ("lea*", "pattern");
        const ALL: (&str, &str) = ("*", "all");
        const PROD: (&str, &str) = ("leaf:prod", "prod");
        const PROD_RANGE: (&str, &str) = ("leaf@^1.0.0:prod", "prod range");
        const PROD_PATTERN: (&str, &str) = ("lea*:prod", "prod pattern");
        const OPTIONAL: (&str, &str) = ("leaf:optional", "optional");
        const PEER: (&str, &str) = ("leaf:peer", "peer");
        const PARENT: (&str, &str) = ("mid>leaf", "parent");
        const OF_PATTERN: (&str, &str) = ("mi*>leaf", "of pattern");
        const PARENT_PATTERN: (&str, &str) = ("mid>lea*", "parent, pattern");
        const PATTERNS: (&str, &str) = ("*>*", "patterns");
        const SAME_1: Option<&str> = Some("1.1.0");
        type Row<'a> = (
            (&'a str, Section),
            &'a [(&'a str, &'a str)],
            [Option<&'a str>; 5],
        );
        // Columns: pnpm to 11.12, 11.13 on and 12.0 to 12.16, 12.17 on, npm, and Bun. To npm, what
        // follows an `@` and is no range is a tag, and a key with a tag claims every range.
        let known = |value| [None, None, Some(value), None, None];
        let rows: &[Row] = &[
            (
                ("^1.0.0", Prod),
                &[SAME],
                [SAME_1, SAME_1, SAME_1, SAME_1, None],
            ),
            (
                ("1.1.0", Dev),
                &[SAME],
                [SAME_1, SAME_1, SAME_1, SAME_1, None],
            ),
            (("", Prod), &[SAME], [SAME_1, SAME_1, SAME_1, SAME_1, None]),
            (("*", Peer), &[SAME], [SAME_1, SAME_1, SAME_1, SAME_1, None]),
            (
                ("^2.0.0", Prod),
                &[SAME],
                [SAME_1, None, None, SAME_1, None],
            ),
            (
                ("latest", Prod),
                &[SAME],
                [SAME_1, None, None, SAME_1, None],
            ),
            (
                ("npm:leaf@^1.0.0", Prod),
                &[SAME],
                [SAME_1, None, None, SAME_1, None],
            ),
            (
                ("catalog:", Prod),
                &[SAME],
                [SAME_1, None, None, SAME_1, None],
            ),
            (
                ("^1.0.0", Prod),
                &[SAME, NAME],
                [
                    Some("name"),
                    Some("name"),
                    Some("name"),
                    SAME_1,
                    Some("name"),
                ],
            ),
            (
                ("^1.0.0", Prod),
                &[SAME, RANGE],
                [
                    Some("range"),
                    Some("range"),
                    Some("range"),
                    SAME_1,
                    Some("range"),
                ],
            ),
            (
                ("^1.0.0", Prod),
                &[SAME, PATTERN],
                [SAME_1, SAME_1, Some("pattern"), SAME_1, None],
            ),
            (
                ("^1.0.0", Prod),
                &[SAME, PROD],
                [SAME_1, SAME_1, Some("prod"), SAME_1, None],
            ),
            (
                ("^1.0.0", Prod),
                &[("mid>leaf@", "1.1.0")],
                [SAME_1, None, None, SAME_1, None],
            ),
            (("^1.0.0", Prod), &[("lea*@", "1.1.0")], [None; 5]),
            (
                ("^1.0.0", Prod),
                &[("leaf@:prod", "1.1.0")],
                [None, None, None, SAME_1, None],
            ),
            (("^1.0.0", Prod), &[PATTERN], known("pattern")),
            (("workspace:*", Dev), &[ALL], known("all")),
            (("^1.0.0", Prod), &[("*eaf", "end")], known("end")),
            (("^1.0.0", Prod), &[("l*f", "middle")], known("middle")),
            (("^1.0.0", Prod), &[("l*e*f", "parts")], known("parts")),
            (
                ("^1.0.0", Prod),
                &[("leaf*", "nothing more")],
                known("nothing more"),
            ),
            (("^1.0.0", Prod), &[("l*p", "other")], [None; 5]),
            (("^1.0.0", Prod), &[("l*a*e*f", "order")], [None; 5]),
            (("^1.0.0", Prod), &[("!leap", "other")], [None; 5]),
            (("^1.0.0", Prod), &[("lea*@^1.0.0", "both")], known("both")),
            (("^2.0.0", Prod), &[("lea*@^1.0.0", "both")], [None; 5]),
            (("^1.0.0", Prod), &[PATTERN, NAME], [Some("name"); 5]),
            (("^1.0.0", Prod), &[PATTERN, ALL], known("pattern")),
            (("^1.0.0", Prod), &[ALL, PATTERN], known("all")),
            (
                ("^1.0.0", Prod),
                &[PATTERN, ("le*@^1.0.0", "narrower")],
                known("narrower"),
            ),
            (("^1.0.0", Prod), &[PROD], known("prod")),
            (
                ("^1.0.0", Prod),
                &[PROD_RANGE],
                [None, None, Some("prod range"), Some("prod range"), None],
            ),
            (("^1.0.0", Prod), &[OPTIONAL, PEER], [None; 5]),
            (("^1.0.0", Dev), &[PROD, OPTIONAL, PEER], [None; 5]),
            (
                ("^1.0.0", Optional),
                &[PROD, OPTIONAL, PEER],
                known("optional"),
            ),
            (("^1.0.0", Peer), &[PROD, OPTIONAL, PEER], known("peer")),
            (
                ("^1.0.0", Prod),
                &[RANGE, PROD],
                [
                    Some("range"),
                    Some("range"),
                    Some("prod"),
                    Some("range"),
                    Some("range"),
                ],
            ),
            (("^1.0.0", Prod), &[PROD_PATTERN, NAME], [Some("name"); 5]),
            (
                ("^1.0.0", Prod),
                &[PROD_PATTERN, PATTERN],
                known("prod pattern"),
            ),
            (
                ("^1.0.0", Prod),
                &[NAME, PATTERNS],
                [
                    Some("name"),
                    Some("name"),
                    Some("patterns"),
                    Some("name"),
                    Some("name"),
                ],
            ),
            (("^1.0.0", Prod), &[OF_PATTERN, PARENT], [Some("parent"); 5]),
            (
                ("^1.0.0", Prod),
                &[OF_PATTERN, PARENT_PATTERN],
                known("parent, pattern"),
            ),
            (
                ("^1.0.0", Prod),
                &[PATTERNS, OF_PATTERN],
                known("of pattern"),
            ),
        ];
        let engine = |selection, pnpm: &str| crate::EngineContext {
            override_selections: selection,
            declared_pnpm: aube_semver::Range::parse(pnpm),
            ..Default::default()
        };
        let mut engines: Vec<_> = [
            (0, "10.34.10"),
            (0, "11.12.0"),
            (1, "11.13.0"),
            (1, "11.29.1"),
            (1, "12.0.0"),
            (1, "12.16.1"),
            (2, "12.17.0"),
            (2, "12.30.1"),
        ]
        .map(|(column, pnpm)| {
            let release: Vec<u64> = pnpm.split('.').map(|it| it.parse().unwrap()).collect();
            let selection = OverrideSelection::of_pnpm((release[0], release[1], release[2]));
            (column, engine(selection, pnpm), pnpm)
        })
        .into();
        engines.push((3, engine(&[OverrideSelection::NPM], "*"), "npm"));
        engines.push((4, engine(&[OverrideSelection::BUN], "*"), "Bun"));
        let parent = [("mid".to_string(), "1.0.0".to_string())];
        for ((spec, section), overrides, want) in rows {
            let raw = overrides.iter();
            let raw = raw.map(|(key, value)| (key.to_string(), value.to_string()));
            let raw: OverrideMap = raw.collect();
            for (column, engine, name) in &engines {
                let rules = compile_as(&raw, engine.override_keys());
                let range = if *spec == "catalog:" { "^1.0.0" } else { spec };
                let declared = Declared::new("leaf", spec, Some(*section)).with_range(range);
                let picked = engine.override_selections[0].pick(&rules, declared, below(&parent));
                assert_eq!(picked, want[*column], "{name}, {section:?} {spec}, {raw:?}");
            }
        }
    }

    #[test]
    fn npm_and_bun_select_their_own_way() {
        const BARE: (&str, &str) = ("semver", "bare");
        const WIDE: (&str, &str) = ("semver@^7", "wide");
        const NARROW: (&str, &str) = ("semver@>=7.5.0 <8", "narrow");
        const YARN_6: (&str, &str) = ("semver@npm:^6.0.0", "six");
        const YARN_7: (&str, &str) = ("semver@npm:^7.0.0", "seven");
        const ALIAS: (&str, &str) = ("semver@npm:@s/other@^7", "alias");
        const CATALOG: (&str, &str) = ("semver@catalog:default", "catalog");
        for (spec, overrides, npm, bun) in [
            ("^7.5.3", [BARE, NARROW], Some("bare"), Some("narrow")),
            ("^7.5.3", [NARROW, BARE], Some("narrow"), Some("narrow")),
            // `>` sorts ahead of `^`, whichever is declared first.
            ("^7.5.3", [WIDE, NARROW], Some("wide"), Some("narrow")),
            ("^7.5.3", [YARN_6, YARN_7], Some("seven"), Some("seven")),
            ("^5.0.0", [WIDE, BARE], Some("bare"), Some("bare")),
            ("npm:@s/other@^7.5.3", [BARE, WIDE], Some("bare"), None),
            (
                "npm:@s/other@^7.5.3",
                [BARE, ALIAS],
                Some("bare"),
                Some("alias"),
            ),
            ("npm:third@^7.5.3", [BARE, ALIAS], Some("bare"), None),
            ("npm:^7.5.3", [NARROW, BARE], Some("narrow"), Some("narrow")),
            ("latest", [NARROW, BARE], Some("narrow"), Some("bare")),
            ("catalog:", [NARROW, WIDE], None, None),
            ("catalog:", [WIDE, CATALOG], None, Some("catalog")),
            ("catalog:next", [BARE, CATALOG], Some("bare"), Some("bare")),
        ] {
            let rules = compile(&overrides.map(|(k, v)| (k.into(), v.into())).into());
            let range = if spec == "catalog:" { "^7" } else { spec };
            let declared = asked("semver", spec).with_range(range);
            let pick = |by: OverrideSelection| by.pick(&rules, declared, below(&[]));
            assert_eq!(
                pick(OverrideSelection::NPM),
                npm,
                "npm, {spec}, {overrides:?}"
            );
            assert_eq!(
                pick(OverrideSelection::BUN),
                bun,
                "bun, {spec}, {overrides:?}"
            );
            let by_name = overrides.contains(&BARE)
                && !spec.starts_with("npm:@")
                && !spec.starts_with("npm:t");
            assert_eq!(
                pick(OverrideSelection::BUN_NAMES),
                by_name.then_some("bare"),
                "bun before 1.4, {spec}, {overrides:?}"
            );
        }
    }

    #[test]
    fn a_project_of_nubs_own_reads_the_selector_that_yarn_writes() {
        let rules = compile(&IndexMap::from([(
            "semver@npm:^7.5.3".into(),
            "7.5.4".into(),
        )]));
        for (selection, declared, picked) in [
            (OverrideSelection::NUB, "^7.5.3", Some("7.5.4")),
            (OverrideSelection::NUB, "npm:^7.5.3", Some("7.5.4")),
            (OverrideSelection::NUB, "^6.0.0", None),
            (OverrideSelection::NUB, "npm:other@^7.5.3", None),
            (OverrideSelection::CURRENT, "^7.5.3", None),
        ] {
            let pick = selection.pick(&rules, asked("semver", declared), below(&[]));
            assert_eq!(pick, picked, "{selection:?}, {declared}");
        }
    }

    #[test]
    fn only_npm_knows_a_parent_by_the_name_it_is_installed_under() {
        let rules = compile(&IndexMap::from([("real>child".into(), "2".into())]));
        let above = [("renamed".to_string(), "1.0.0".to_string())];
        for (selection, picked) in [
            (OverrideSelection::NPM, None),
            (OverrideSelection::CURRENT, Some("2")),
            (OverrideSelection::BUN, Some("2")),
        ] {
            let parents = selection.named_parents(&above, Some("real"));
            let pick = selection.pick(&rules, asked("child", "^1"), below(&parents));
            assert_eq!(pick, picked, "{selection:?}");
        }
        for (selection, by_name) in [
            (OverrideSelection::NPM, false),
            (OverrideSelection::BUN, true),
            (OverrideSelection::BUN_NAMES, true),
        ] {
            let named = selection.names_the_member("workspace:../ui");
            assert_eq!(named, by_name, "{selection:?}");
        }
    }

    /// A parent goes ahead of a target's range, and a parent's range ahead of both.
    #[test]
    fn bun_ranks_the_parent_before_the_target() {
        let above = [("mid".to_string(), "2.1.0".to_string())];
        let mut overrides: OverrideMap = [
            ("semver", "flat"),
            ("semver@^7", "range"),
            ("mid>semver", "parent"),
            ("mid>semver@^7", "parent and range"),
            ("mid@^2>semver", "ranged parent"),
            ("mid@2>semver@^7", "first in text"),
            ("mid@^2>semver@^7", "both ranges"),
            ("mid@^3>semver@^7", "another version"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        for expected in [
            "first in text",
            "both ranges",
            "ranged parent",
            "parent and range",
            "parent",
            "range",
            "flat",
        ] {
            let rules = compile(&overrides);
            let picked =
                OverrideSelection::BUN.pick(&rules, asked("semver", "^7.5.0"), below(&above));
            assert_eq!(picked, Some(expected));
            overrides.retain(|_, value| value != expected);
        }
    }

    #[test]
    fn bun_reads_a_target_and_at_most_one_parent() {
        for (key, read) in [
            ("foo", Some("foo")),
            ("**/foo", Some("foo")),
            ("a/**/foo", Some("a>foo")),
            ("@s/a/@s/foo", Some("@s/a>@s/foo")),
            ("a@1>foo@>=2 <3", Some("a@1>foo@>=2 <3")),
            ("a@npm:^1/foo@npm:^2", Some("a@^1>foo@^2")),
            ("foo@npm:>=1", Some("foo@>=1")),
            ("foo@npm:@s/other@^1", Some("foo@npm:@s/other@^1")),
            ("foo@catalog:next", Some("foo@catalog:next")),
            ("a>b>foo", None),
            ("a/b/foo", None),
            ("a>**>foo", None),
            ("**>foo", None),
            ("a>**/foo", None),
            ("**/a>foo", None),
            ("a@npm:other@1>foo", None),
            ("foo@latest", None),
            ("foo@", None),
            ("@s", None),
            ("**", None),
        ] {
            let selector = bun_selector(key).map(|(parent, target)| match parent {
                Some(parent) => format!("{parent}>{target}"),
                None => target.to_string(),
            });
            assert_eq!(selector.as_deref(), read, "{key}");
        }
    }

    #[test]
    fn a_recorded_local_path_starts_from_its_importer() {
        let records = |recorded, value, importer| {
            OverrideSelection::CURRENT.records(recorded, value, importer)
        };
        assert!(records("file:bare", "file:./bare", "."));
        assert!(records("link:../../libs/x", "link:./libs/x", "packages/a"));
        assert!(records("link:../../../x", "link:../x", "packages/a"));
        assert!(!records("link:libs/x", "link:./libs/y", "packages/a"));
        assert!(!records("link:bare", "file:./bare", "."));
        assert!(records("7.6.0", "7.6.0", "packages/a"));
        assert!(records("workspace:../ui", "workspace:./ui", "app"));
        assert!(!records("workspace:./ui", "workspace:./ui", "app"));
        let older = OverrideSelection::of_pnpm((11, 28, 6))[0];
        assert!(older.records("workspace:./ui", "workspace:./ui", "app"));
        assert!(!older.records("workspace:../ui", "workspace:./ui", "app"));
    }

    #[test]
    fn pnpm_writes_a_target_and_at_most_one_parent() {
        for (key, plain) in [
            ("a", "a"),
            ("@s/a@^1", "@s/a@^1"),
            ("**/a", "a"),
            ("**/@s/a", "@s/a"),
            ("a/b", "a>b"),
            ("@s/a@1.0.0/@s/b@^2", "@s/a@1.0.0>@s/b@^2"),
            ("**/a/b", "a>b"),
            ("a>b@>=1 <2", "a>b@>=1 <2"),
            ("a@npm:c@^1", "a@npm:c@^1"),
            ("a@file:./b/c", "a@file:./b/c"),
        ] {
            assert_eq!(pnpm_selector(key), Some((plain.into(), false)), "{key}");
        }
        for key in ["a/**/b", "**/a/**/b", "a>**>b"] {
            assert_eq!(pnpm_selector(key), Some(("a>b".into(), true)), "{key}");
        }
        for key in ["a/b/c", "a>b>c", "a>**>b>**>c", "a>**>b/c", "//", ""] {
            assert_eq!(pnpm_selector(key), None, "{key}");
        }
    }

    #[test]
    fn a_target_is_read_through_ancestor_chains() {
        let name = |key| target(key).map(|target| target.name);
        assert_eq!(name("parent>foo").as_deref(), Some("foo"));
        assert_eq!(name("**/foo").as_deref(), Some("foo"));
        assert_eq!(
            name("parent/@scope/foo@>1.0.0").as_deref(),
            Some("@scope/foo")
        );
        assert_eq!(name("foo>**").as_deref(), Some("**"));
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
    fn a_target_range_claims_the_ranges_it_intersects() {
        let claims = |req: &str, declared| {
            rule(&format!("foo@{req}"), "1")
                .target
                .claims_range(declared)
        };
        assert!(claims(">=7.5.0", "^7.0.0"), "7.8.x satisfies both");
        assert!(claims("<2", "^1.0.0"));
        assert!(claims(">=1.2.0", "1.2.3"));
        assert!(!claims(">=8", "^6.0.0"));
        assert!(!claims(">=7.5.0", "<7"));
        assert!(!claims(">=2.0.0", "1.2.3"));
        assert!(
            !claims("^1.2.0-beta.1", "1.2.0-rc.1"),
            "npm tests each bound alone, and `<2.0.0-0` admits no 1.2.0 prerelease"
        );
        assert!(
            claims("1.2.0-rc.1", "*"),
            "npm reads the declared range first"
        );
        assert!(!claims("*", "1.2.0-rc.1"));
        assert!(!claims("<3.0.5", ">3.0.5"));
        assert!(claims(">=3.0.5", ">3.0.5"));
        assert!(!claims("^1", "latest"));
        assert!(!claims(">=6", "npm:@scope/pkg@^6.1.0"));
        assert!(!claims("^1", "workspace:^1.0.0"));
        assert!(claims("latest", "latest"));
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
        // `a/**/c` matches when a is somewhere above c, regardless
        // of what sits between them.
        let r = rule("a/**/c", "1.0.0");
        let ancestors = [anc("a", "1.0.0"), anc("x", "1.0.0"), anc("b", "1.0.0")];
        assert!(matches(&r, "c", "^1", &ancestors));
    }

    /// Walks paths of `name@declared` through npm's nested form, to where they
    /// meet above `leaf`.
    #[test]
    fn a_block_holds_below_the_dependency_that_enters_it() {
        let walk = |overrides: &[(&str, &str)], paths: &[&[&str]]| {
            let raw = overrides
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()));
            let rules = compile(&raw.collect());
            let mut met = Blocks(Vec::new());
            for path in paths {
                let mut blocks = Blocks::default();
                for step in *path {
                    let (name, range) = step.split_once('@').unwrap();
                    let above = Above {
                        parents: &[],
                        blocks: &blocks,
                    };
                    blocks = OverrideSelection::NPM
                        .enter(&rules, asked(name, range), above)
                        .1;
                }
                met = met.join(&blocks);
            }
            let above = Above {
                parents: &[],
                blocks: &met,
            };
            OverrideSelection::NPM
                .pick(&rules, asked("leaf", "^1"), above)
                .map(str::to_string)
        };
        let both = [("a>**>b>**>leaf", "ab"), ("b>**>a>**>leaf", "ba")];
        for (overrides, paths, want) in [
            (&[("a>**>leaf", "a")][..], &[&["a@^1"][..]][..], Some("a")),
            (
                &[("a>**>leaf", "a")],
                &[&["a@^1", "x@^1", "y@^1"]],
                Some("a"),
            ),
            (&[("a>**>leaf", "a")], &[&["x@^1"]], None),
            (
                &[("a>**>leaf", "a"), ("leaf", "top")],
                &[&["a@^1"]],
                Some("a"),
            ),
            (
                &[("a>**>leaf", "a"), ("leaf", "top")],
                &[&["x@^1"]],
                Some("top"),
            ),
            // The range a dependency declares enters a block, not the version
            // that the block's own override may move it to.
            (
                &[("a@1", "2"), ("a@1>**>leaf", "a")],
                &[&["a@^1"]],
                Some("a"),
            ),
            (&[("a@1", "2"), ("a@1>**>leaf", "a")], &[&["a@^2"]], None),
            // The first rule to claim a dependency is the only one.
            (&[("a", "1"), ("a@1>**>leaf", "a")], &[&["a@^1"]], None),
            (
                &[("a>**>leaf", "a"), ("x", "1")],
                &[&["a@^1", "x@^1"]],
                None,
            ),
            (
                &[("a>**>leaf", "a"), ("b>**>leaf", "b")],
                &[&["a@^1", "b@^1"]],
                Some("b"),
            ),
            (&both, &[&["a@^1", "b@^1"]], Some("ab")),
            (&both, &[&["b@^1", "a@^1"]], Some("ba")),
            // A shared package takes the overrides of each path, and only those.
            (&both, &[&["a@^1", "x@^1"], &["b@^1", "x@^1"]], None),
            (
                &[("a>**>leaf", "a")],
                &[&["x@^1"], &["a@^1", "x@^1"]],
                Some("a"),
            ),
            (
                &[("a>**>leaf", "a"), ("b>**>leaf", "b")],
                &[&["b@^1"], &["a@^1"]],
                Some("a"),
            ),
        ] {
            let paths: Vec<Vec<&str>> = paths.iter().map(|path| path.to_vec()).collect();
            let paths: Vec<&[&str]> = paths.iter().map(Vec::as_slice).collect();
            assert_eq!(
                walk(overrides, &paths).as_deref(),
                want,
                "{overrides:?}, {paths:?}"
            );
        }
    }

    #[test]
    fn a_locked_version_enters_a_block_unless_the_range_declared_for_it_decides() {
        let moved = &[("a@1", "2.0.0"), ("a@1>**>b", "1")][..];
        let elsewhere = &[("a@1", "1.5.0"), ("a@1>**>b", "1"), ("a@2", "1.2.0")][..];
        for (overrides, installed, enters) in [
            (&[("a>**>b", "1")][..], "3.0.0", Some(true)),
            (&[("a@1>**>b", "1")], "1.5.0", Some(true)),
            (&[("a@1>**>b", "1")], "2.0.0", Some(false)),
            (moved, "2.0.0", None),
            (moved, "2.1.0", Some(false)),
            (&[("a@1>**>b", "1"), ("a", "1.5.0")], "1.5.0", None),
            (&[("a", "1.5.0"), ("a@1>**>b", "1")], "1.5.0", Some(false)),
            (elsewhere, "1.2.0", Some(false)),
            (&[("a@", "1.5.0"), ("b>**>c", "1")], "1.5.0", Some(false)),
            (&[("a@", "1.5.0"), ("b>**>c", "1")], "1.2.0", Some(false)),
            (&[("a@>**>b", "1")], "1.5.0", Some(true)),
        ] {
            let raw = overrides
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()));
            let above = Above {
                parents: &[],
                blocks: &Blocks::default(),
            };
            let rules = compile(&raw.collect());
            let below =
                OverrideSelection::NPM.enter_installed(&rules, ("a", None), installed, above);
            let entered = below.map(|blocks| blocks != Blocks::default());
            assert_eq!(entered, enters, "{overrides:?}, {installed}");
        }
    }

    #[test]
    fn a_package_that_holds_an_object_is_overridden_to_the_range_its_key_names() {
        let compiled = |keys: &[(&str, &str)]| {
            let raw = keys.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            let rules = compile(&raw.collect()).into_iter();
            rules
                .map(|rule| (rule.block.len(), rule.target.name, rule.replacement))
                .collect::<Vec<_>>()
        };
        let one = |depth, name: &str, value: Option<&str>| {
            (depth, name.to_string(), value.map(str::to_string))
        };
        assert_eq!(
            compiled(&[("a@^1>**>b>**>c", "3"), ("a@^1", "2")]),
            [
                one(0, "a", Some("2")),
                one(1, "b", None),
                one(2, "c", Some("3"))
            ]
        );
        assert_eq!(
            compiled(&[("a@^1>**>c", "3")]),
            [one(0, "a", Some("^1")), one(1, "c", Some("3"))]
        );
        // One with an empty range is the bare name.
        for key in ["a@>**>c", "a>**>c"] {
            assert_eq!(
                compiled(&[(key, "3")]),
                [one(0, "a", None), one(1, "c", Some("3"))]
            );
        }
        // Where that is a directory, it stays, and what is below it is overridden.
        let raw = OverrideMap::from([("a@1>**>c".to_string(), "3".to_string())]);
        let rules = compile(&raw);
        let outside = Above {
            parents: &[],
            blocks: &Blocks::default(),
        };
        let npm = OverrideSelection::NPM;
        for (declared, value) in [("^1.2.0", Some("1")), ("link:a", None), ("^2.0.0", None)] {
            let (picked, below) = npm.enter(&rules, asked("a", declared), outside);
            assert_eq!(picked, value, "{declared}");
            let below = Above {
                blocks: &below,
                ..outside
            };
            let held = npm.pick(&rules, asked("c", "*"), below).is_some();
            assert_eq!(held, declared != "^2.0.0", "{declared}");
        }
    }
}
