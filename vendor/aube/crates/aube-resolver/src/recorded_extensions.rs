//! The `packageExtensions` in the `package.json` of an npm 12 or Bun 1.4.4 project.
//!
//! Both tools take a package for what their rules make of it, and list it so in the
//! lockfile beside a record of what a rule did. So these go before anything else is read
//! from a manifest: what they add counts as declared by the package. What
//! [`crate::rewrite_dependency`] adds is a repair that neither lockfile shows.

use crate::Error;
use aube_lockfile::{AppliedExtension, LocalSource, LockedPackage, LockfileGraph, LockfileKind};
use aube_registry::VersionMetadata;
use aube_semver::Range;
use aube_util::{ExtensionDialect, ManifestExtensions, pkg};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The rules, read as the project's package manager reads them.
#[derive(Debug, Clone)]
pub struct RecordedExtensions {
    rules: Rules,
    is_pinned: bool,
}

#[derive(Debug, Clone)]
enum Rules {
    Npm {
        rules: Vec<NpmRule>,
        /// `None` without the field.
        hash: Option<String>,
    },
    Bun(Vec<BunRule>),
}

impl RecordedExtensions {
    /// npm stops at a rule it can't read. Bun warns and goes on without it.
    pub fn parse(project: &ManifestExtensions) -> Result<Self, Error> {
        let field = project.field.as_ref();
        let rules = match project.dialect {
            ExtensionDialect::Npm => Rules::Npm {
                rules: npm_rules(field).map_err(Error::InvalidPackageExtension)?,
                hash: field.map(aube_lockfile::npm_package_extensions_hash),
            },
            ExtensionDialect::Bun => Rules::Bun(bun_rules(field)),
        };
        Ok(Self {
            rules,
            is_pinned: project.is_pinned,
        })
    }

    /// The hash of the rules that npm's lockfile records.
    pub(crate) fn hash(&self) -> Option<&str> {
        match &self.rules {
            Rules::Npm { hash, .. } => hash.as_deref(),
            Rules::Bun(_) => None,
        }
    }

    /// Applies the rules to the manifest of a package from `source`, `None` for a
    /// registry, and returns what the lockfile records of it. npm extends what it unpacks,
    /// so no folder, and Bun only what comes from a registry.
    pub(crate) fn extend(
        &self,
        manifest: &mut VersionMetadata,
        source: Option<&LocalSource>,
    ) -> Result<Option<Box<AppliedExtension>>, Error> {
        use LocalSource::{Git, RemoteTarball, Tarball};
        let version = (!manifest.version_missing).then_some(manifest.version.as_str());
        let applied = match &self.rules {
            Rules::Npm { rules, .. }
                if matches!(source, None | Some(Git(_) | RemoteTarball(_) | Tarball(_))) =>
            {
                let selected = rules
                    .iter()
                    .filter(|rule| rule.selector.selects(&manifest.name, version));
                let extended = match selected.collect::<Vec<_>>()[..] {
                    [] => return Ok(None),
                    [rule] => rule.extend(manifest),
                    ref several => {
                        let keys: Vec<String> = several
                            .iter()
                            .map(|rule| format!("\"{}\"", rule.key))
                            .collect();
                        Err(format!(
                            "several packageExtensions rules match {}@{}: {}. Narrow or remove one of them",
                            manifest.name,
                            manifest.version,
                            keys.join(", ")
                        ))
                    }
                };
                extended.map_err(Error::InvalidPackageExtension)?
            }
            Rules::Bun(rules) if source.is_none() => {
                let change = BunChange::of(rules, &manifest.name, version, &Declared::by(manifest));
                if change == BunChange::default() {
                    return Ok(None);
                }
                let record = change.record();
                change.make(manifest);
                record
            }
            Rules::Npm { .. } | Rules::Bun(_) => return Ok(None),
        };
        Ok(Some(Box::new(applied)))
    }

    /// Whether `pkg`, from a registry and as the lockfile `graph` was read from lists it, is
    /// what the rules make of it. If not, only its own manifest says what it is.
    pub(crate) fn fits(&self, graph: &LockfileGraph, pkg: &LockedPackage) -> bool {
        let selects =
            |selector: &Selector| selector.selects(pkg.registry_name(), Some(&pkg.version));
        match &self.rules {
            Rules::Npm { rules, hash } => {
                graph.npm_header.package_extensions_hash == *hash
                    || pkg.applied_extension.is_none()
                        && !rules.iter().any(|rule| selects(&rule.selector))
            }
            Rules::Bun(rules) => {
                pkg.applied_extension.is_none() && !rules.iter().any(|rule| selects(&rule.selector))
                    || is_extended_as_bun(rules, pkg)
            }
        }
    }

    /// Why the project's package manager refuses `graph`, as read from its `kind` lockfile,
    /// under `--frozen-lockfile`: a rule changed.
    ///
    /// An npm or Bun without the feature ignores the field and drops the record when it writes
    /// a lockfile that had one, as earlier versions of this tool did. So where the project
    /// doesn't rule out such a one, a `frozen` install takes a lockfile without any trace of
    /// the rules as it is, and the next plain install applies them.
    pub fn drift(&self, graph: &LockfileGraph, kind: LockfileKind, frozen: bool) -> Option<String> {
        let mut packages = graph.packages.values();
        let is_extended = packages.any(|pkg| pkg.applied_extension.is_some());
        let lacks_all = frozen && !self.is_pinned && !is_extended;
        match &self.rules {
            Rules::Npm { hash, .. } if kind.is_npm() => {
                match (&graph.npm_header.package_extensions_hash, hash) {
                    (recorded, hash) if recorded == hash => None,
                    (None, _) if lacks_all => None,
                    (None, _) => Some("the lockfile was written without them".to_string()),
                    (_, None) => Some("package.json no longer has them".to_string()),
                    _ => Some("they changed since the lockfile was written".to_string()),
                }
            }
            Rules::Bun(_) if kind == LockfileKind::Bun && !lacks_all => {
                let mut packages = graph.packages.values();
                let changed =
                    packages.find(|pkg| pkg.local_source.is_none() && !self.fits(graph, pkg))?;
                Some(format!(
                    "they changed for {}@{} since the lockfile was written",
                    changed.registry_name(),
                    changed.version
                ))
            }
            Rules::Npm { .. } | Rules::Bun(_) => None,
        }
    }
}

/// The packages a rule is for: a name, with or without a range.
#[derive(Debug, Clone)]
struct Selector {
    name: String,
    range: Option<Range>,
}

impl Selector {
    fn selects(&self, name: &str, version: Option<&str>) -> bool {
        self.name == name
            && self
                .range
                .as_ref()
                .is_none_or(|range| version.is_some_and(|version| range.satisfies_str(version)))
    }
}

#[derive(Debug, Clone)]
struct NpmRule {
    key: String,
    selector: Selector,
    dependencies: Vec<(String, String)>,
    optional_dependencies: Vec<(String, String)>,
    peer_dependencies: Vec<(String, String)>,
    /// With the value of `optional`, if the rule has one.
    peer_dependencies_meta: Vec<(String, Option<bool>)>,
}

fn npm_rules(field: Option<&Value>) -> Result<Vec<NpmRule>, String> {
    let Some(field) = field else {
        return Ok(Vec::new());
    };
    let rules = field
        .as_object()
        .ok_or("packageExtensions must be an object")?;
    rules
        .iter()
        .map(|(key, rule)| NpmRule::parse(key, rule))
        .collect()
}

impl NpmRule {
    fn parse(key: &str, rule: &Value) -> Result<Self, String> {
        fn object<'v>(label: &str, value: &'v Value) -> Result<&'v Map<String, Value>, String> {
            let object = value.as_object();
            object.ok_or_else(|| format!("{label} must be an object"))
        }
        let ranges = |label: &str, value| -> Result<Vec<(String, String)>, String> {
            let rows = object(label, value)?.iter();
            rows.map(|(name, range)| match range {
                Value::Null | Value::Bool(false) => Err(format!(
                    "{label}.{name} would remove a dependency, which npm doesn't support"
                )),
                Value::String(range) if range == "-" => Err(format!(
                    "{label}.{name} would remove a dependency, which npm doesn't support"
                )),
                Value::String(range) => Ok((name.clone(), range.clone())),
                _ => Err(format!("{label}.{name} must be a string")),
            })
            .collect()
        };

        let (name, range) = pkg::split_name_spec(key);
        if !is_package_name(name) {
            return Err(format!(
                "packageExtensions[\"{key}\"] doesn't start with the name of a package"
            ));
        }
        let range = match range {
            None => None,
            // A blank range would match every version, which npm wants written as the name.
            Some(range) => {
                let parsed = Range::parse_loose(range).filter(|_| !range.trim().is_empty());
                Some(parsed.ok_or_else(|| {
                    format!(
                        "packageExtensions[\"{key}\"] has no semver range after the `@`. The name alone matches every version"
                    )
                })?)
            }
        };
        let mut parsed = Self {
            key: key.to_string(),
            selector: Selector {
                name: name.to_string(),
                range,
            },
            dependencies: Vec::new(),
            optional_dependencies: Vec::new(),
            peer_dependencies: Vec::new(),
            peer_dependencies_meta: Vec::new(),
        };
        let label = format!("packageExtensions[\"{key}\"]");
        for (field, value) in object(&label, rule)? {
            let label = format!("{label}.{field}");
            match field.as_str() {
                "dependencies" => parsed.dependencies = ranges(&label, value)?,
                "optionalDependencies" => parsed.optional_dependencies = ranges(&label, value)?,
                "peerDependencies" => parsed.peer_dependencies = ranges(&label, value)?,
                "peerDependenciesMeta" => {
                    for (name, meta) in object(&label, value)? {
                        let meta = object(&format!("{label}.{name}"), meta)?;
                        let optional = meta.get("optional").and_then(Value::as_bool);
                        parsed.peer_dependencies_meta.push((name.clone(), optional));
                    }
                }
                _ => {
                    return Err(format!(
                        "{label} isn't supported. A rule can have dependencies, optionalDependencies, peerDependencies, and peerDependenciesMeta"
                    ));
                }
            }
        }
        Ok(parsed)
    }

    /// Adds dependencies that the package doesn't have, and replaces the ranges of its peers.
    fn extend(&self, manifest: &mut VersionMetadata) -> Result<AppliedExtension, String> {
        let key = &self.key;
        for (field, rows) in [
            ("dependencies", &self.dependencies),
            ("optionalDependencies", &self.optional_dependencies),
        ] {
            for (name, range) in rows {
                if manifest.dependencies.contains_key(name)
                    || manifest.optional_dependencies.contains_key(name)
                {
                    return Err(format!(
                        "packageExtensions[\"{key}\"].{field}.{name} is a dependency of {}@{} already. Use `overrides` to change its version",
                        manifest.name, manifest.version
                    ));
                }
                let section = match field {
                    "dependencies" => &mut manifest.dependencies,
                    _ => &mut manifest.optional_dependencies,
                };
                section.insert(name.clone(), range.clone());
            }
        }
        let peers = self.peer_dependencies.iter().cloned();
        manifest.peer_dependencies.extend(peers);
        for (name, optional) in &self.peer_dependencies_meta {
            if !manifest.peer_dependencies.contains_key(name) {
                return Err(format!(
                    "packageExtensions[\"{key}\"].peerDependenciesMeta.{name} is no peer of {}@{}",
                    manifest.name, manifest.version
                ));
            }
            let meta = manifest.peer_dependencies_meta.entry(name.clone());
            let meta = meta.or_default();
            meta.optional = optional.unwrap_or(meta.optional);
        }
        fn names<V>(rows: &[(String, V)]) -> Vec<String> {
            rows.iter().map(|(name, _)| name.clone()).collect()
        }
        Ok(AppliedExtension {
            selector: Some(key.clone()),
            dependencies: names(&self.dependencies),
            optional_dependencies: names(&self.optional_dependencies),
            peer_dependencies: names(&self.peer_dependencies),
            peer_dependencies_meta: names(&self.peer_dependencies_meta),
        })
    }
}

/// Whether a package can have this name, as `validate-npm-package-name` reads it.
fn is_package_name(name: &str) -> bool {
    match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| pkg::is_tag_name(scope) && pkg::is_tag_name(name)),
        None => pkg::is_tag_name(name),
    }
}

#[derive(Debug, Clone)]
struct BunRule {
    selector: Selector,
    /// At most one that is a peer and one that is not for a name.
    edges: Vec<BunEdge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BunEdge {
    name: String,
    specifier: String,
    is_peer: bool,
    is_optional: bool,
}

impl BunEdge {
    fn is_beside(&self, other: &Self) -> bool {
        self.name == other.name && self.is_peer == other.is_peer
    }
}

fn bun_rules(field: Option<&Value>) -> Vec<BunRule> {
    let Some(field) = field else {
        return Vec::new();
    };
    let Some(rules) = field.as_object() else {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_IGNORED_PACKAGE_EXTENSION,
            "ignored `packageExtensions` in package.json: expected an object",
        );
        return Vec::new();
    };
    rules
        .iter()
        .filter_map(|(key, rule)| match BunRule::parse(key, rule) {
            Ok(rule) => Some(rule),
            Err(problem) => {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_IGNORED_PACKAGE_EXTENSION,
                    "ignored \"{key}\" in `packageExtensions`: expected {problem}",
                );
                None
            }
        })
        .collect()
}

impl BunRule {
    /// The error is what Bun expected.
    fn parse(key: &str, rule: &Value) -> Result<Self, &'static str> {
        let (name, range) = pkg::split_name_spec(key);
        if name.is_empty() || name.starts_with('@') && !name.contains('/') {
            return Err("\"name\" or \"name@range\"");
        }
        let range = range.map(|range| range.strip_prefix("npm:").unwrap_or(range));
        let range = match range {
            None => None,
            Some("") => return Err("\"name\" or \"name@range\""),
            // Prereleases count, as in Yarn.
            Some(range) => {
                let range = Range::parse_for_engines(range);
                Some(range.ok_or("a semver range after the \"@\"")?)
            }
        };
        let rule = rule.as_object().ok_or("an object")?;
        let mut edges: Vec<BunEdge> = Vec::new();
        for (field, is_peer, is_optional) in [
            ("dependencies", false, false),
            ("optionalDependencies", false, true),
            ("peerDependencies", true, false),
        ] {
            let Some(rows) = rule.get(field) else {
                continue;
            };
            for (name, specifier) in rows.as_object().ok_or("a map of specifiers")? {
                let specifier = specifier.as_str().ok_or("a map of specifiers")?;
                if name.is_empty() || !is_fetched(specifier) {
                    return Err(
                        "a version, a tag, a git repository or a tarball URL for every dependency",
                    );
                }
                let edge = BunEdge {
                    name: name.clone(),
                    specifier: specifier.to_string(),
                    is_peer,
                    is_optional,
                };
                edges.retain(|other| !other.is_beside(&edge));
                edges.push(edge);
            }
        }
        let meta = rule.get("peerDependenciesMeta").and_then(Value::as_object);
        for (name, meta) in meta.into_iter().flatten() {
            if meta.get("optional") != Some(&Value::Bool(true)) {
                continue;
            }
            match edges.iter_mut().find(|it| it.is_peer && it.name == *name) {
                Some(peer) => peer.is_optional = true,
                None => edges.push(BunEdge {
                    name: name.clone(),
                    specifier: "*".to_string(),
                    is_peer: true,
                    is_optional: true,
                }),
            }
        }
        Ok(Self {
            selector: Selector {
                name: name.to_string(),
                range,
            },
            edges,
        })
    }
}

/// Whether `specifier` means the same from every package. A path would be read from the
/// extended one, not from the project.
fn is_fetched(specifier: &str) -> bool {
    let is_archive = aube_lockfile::LocalSource::looks_like_remote_tarball_url(specifier);
    is_archive
        || aube_lockfile::parse_git_spec(specifier).is_some()
        || !(crate::is_non_registry_specifier(specifier)
            || pkg::is_path_spec(specifier)
            || pkg::is_workspace_spec(specifier)
            || pkg::is_catalog_spec(specifier))
}

/// What a package declares itself.
#[derive(Default)]
struct Declared<'a> {
    dependencies: BTreeSet<&'a str>,
    /// With whether each is optional.
    peers: BTreeMap<&'a str, bool>,
}

impl<'a> Declared<'a> {
    fn by(manifest: &'a VersionMetadata) -> Self {
        let meta = &manifest.peer_dependencies_meta;
        let is_optional = |name: &String| meta.get(name).is_some_and(|meta| meta.optional);
        // Bun gives an optional peer without a range one of `*`.
        let named_alone = meta.keys().filter(|name| is_optional(name));
        let peers = manifest.peer_dependencies.keys().chain(named_alone);
        Self {
            dependencies: (manifest.dependencies.keys())
                .chain(manifest.optional_dependencies.keys())
                .map(String::as_str)
                .collect(),
            peers: peers
                .map(|name| (name.as_str(), is_optional(name)))
                .collect(),
        }
    }

    /// The declarations of `pkg` without what `record` says a rule did.
    fn apart_from(record: &AppliedExtension, pkg: &'a LockedPackage) -> Self {
        let meta = pkg.manifest_peer_dependencies_meta();
        let is_optional = |name: &String| {
            meta.get(name).is_some_and(|meta| meta.optional)
                && !record.peer_dependencies_meta.contains(name)
        };
        Self {
            dependencies: (pkg.declared_dependencies.keys())
                .filter(|name| !record.dependencies.contains(name))
                .map(String::as_str)
                .collect(),
            peers: (pkg.manifest_peer_dependencies())
                .map(|(name, _)| name)
                .chain(meta.keys())
                .filter(|name| !record.peer_dependencies.contains(name))
                .map(|name| (name.as_str(), is_optional(name)))
                .collect(),
        }
    }
}

/// What Bun's rules do to a package.
#[derive(Default, PartialEq, Eq)]
struct BunChange {
    added: Vec<BunEdge>,
    /// Peers the package declares.
    made_optional: Vec<String>,
}

impl BunChange {
    /// What a package declares wins: a rule adds no name that it has in any section, and
    /// can only make a peer optional. The first rule for a name counts.
    fn of(rules: &[BunRule], name: &str, version: Option<&str>, declared: &Declared<'_>) -> Self {
        let selected = rules
            .iter()
            .filter(|rule| rule.selector.selects(name, version));
        let mut wanted: Vec<BunEdge> = Vec::new();
        for edge in selected.flat_map(|rule| &rule.edges) {
            match wanted.iter_mut().find(|first| first.is_beside(edge)) {
                Some(first) => first.is_optional |= edge.is_peer && edge.is_optional,
                None => wanted.push(edge.clone()),
            }
        }
        let mut change = Self::default();
        for edge in wanted {
            match declared.peers.get(edge.name.as_str()) {
                Some(false) if edge.is_peer && edge.is_optional => {
                    change.made_optional.push(edge.name);
                }
                Some(_) => {}
                None if declared.dependencies.contains(edge.name.as_str())
                    || change.added.iter().any(|it| it.name == edge.name) => {}
                None => change.added.push(edge),
            }
        }
        change
    }

    fn record(&self) -> AppliedExtension {
        let added = |peers: bool| {
            let mut names: Vec<String> = (self.added.iter())
                .filter(|edge| edge.is_peer == peers)
                .map(|edge| edge.name.clone())
                .collect();
            names.sort();
            names
        };
        let mut made_optional = self.made_optional.clone();
        made_optional.sort();
        AppliedExtension {
            dependencies: added(false),
            peer_dependencies: added(true),
            peer_dependencies_meta: made_optional,
            ..Default::default()
        }
    }

    fn make(self, manifest: &mut VersionMetadata) {
        for edge in self.added {
            if edge.is_peer && edge.is_optional {
                let meta = manifest.peer_dependencies_meta.entry(edge.name.clone());
                meta.or_default().optional = true;
            }
            let section = match (edge.is_peer, edge.is_optional) {
                (true, _) => &mut manifest.peer_dependencies,
                (false, true) => &mut manifest.optional_dependencies,
                (false, false) => &mut manifest.dependencies,
            };
            section.insert(edge.name, edge.specifier);
        }
        for name in self.made_optional {
            let meta = manifest.peer_dependencies_meta.entry(name);
            meta.or_default().optional = true;
        }
    }
}

/// Whether the rules make of `pkg` what its entry in `bun.lock` and the record beside it
/// say.
fn is_extended_as_bun(rules: &[BunRule], pkg: &LockedPackage) -> bool {
    let none = AppliedExtension::default();
    let record = pkg.applied_extension.as_deref().unwrap_or(&none);
    let declared = Declared::apart_from(record, pkg);
    let change = BunChange::of(rules, pkg.registry_name(), Some(&pkg.version), &declared);
    let peers: BTreeMap<_, _> = pkg.manifest_peer_dependencies().collect();
    let meta = pkg.manifest_peer_dependencies_meta();
    let is_optional = |name: &String| meta.get(name).is_some_and(|meta| meta.optional);
    change.record() == *record
        && change.made_optional.iter().all(is_optional)
        && change.added.iter().all(|edge| {
            let BunEdge {
                name, specifier, ..
            } = edge;
            if edge.is_peer {
                // Bun lists a required peer that it didn't resolve as an optional one.
                peers.get(name) == Some(&specifier) && (is_optional(name) || !edge.is_optional)
            } else {
                pkg.declared_dependencies.get(name) == Some(specifier)
                    && pkg.declared_optional.contains(name) == edge.is_optional
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(dialect: ExtensionDialect, field: Value) -> Result<RecordedExtensions, Error> {
        RecordedExtensions::parse(&ManifestExtensions {
            dialect,
            field: Some(field),
            is_pinned: true,
        })
    }

    fn manifest(fields: Value) -> VersionMetadata {
        let mut manifest = json!({ "name": "ui", "version": "1.2.0" });
        let fields = fields.as_object().cloned().unwrap_or_default();
        manifest.as_object_mut().unwrap().extend(fields);
        let manifest: aube_manifest::PackageJson = serde_json::from_value(manifest).unwrap();
        VersionMetadata::from_package_json(manifest)
    }

    fn sections(manifest: &VersionMetadata) -> Value {
        json!({
            "dependencies": manifest.dependencies,
            "optionalDependencies": manifest.optional_dependencies,
            "peerDependencies": manifest.peer_dependencies,
            "peerDependenciesMeta": manifest
                .peer_dependencies_meta
                .iter()
                .map(|(name, meta)| (name.clone(), meta.optional.into()))
                .collect::<Map<_, _>>(),
        })
    }

    #[test]
    fn npm_adds_dependencies_and_replaces_the_ranges_of_peers() {
        let field = json!({ "ui@^1.0.0": {
            "dependencies": { "a": "^1.0.0" },
            "optionalDependencies": { "b": "^1.0.0" },
            "peerDependencies": { "react": "^18.0.0" },
            "peerDependenciesMeta": { "react": { "optional": true } }
        }});
        let rules = rules(ExtensionDialect::Npm, field).unwrap();
        let mut ui = manifest(json!({
            "dependencies": { "own": "1.0.0" },
            "peerDependencies": { "react": "^17.0.0" }
        }));
        let applied = rules.extend(&mut ui, None).unwrap().unwrap();
        assert_eq!(
            sections(&ui),
            json!({
                "dependencies": { "a": "^1.0.0", "own": "1.0.0" },
                "optionalDependencies": { "b": "^1.0.0" },
                "peerDependencies": { "react": "^18.0.0" },
                "peerDependenciesMeta": { "react": true }
            })
        );
        let names = |name: &str| vec![name.to_string()];
        assert_eq!(
            *applied,
            AppliedExtension {
                selector: Some("ui@^1.0.0".to_string()),
                dependencies: names("a"),
                optional_dependencies: names("b"),
                peer_dependencies: names("react"),
                peer_dependencies_meta: names("react"),
            }
        );

        let folder = LocalSource::Directory("ui".into());
        let mut linked = manifest(json!({}));
        assert!(rules.extend(&mut linked, Some(&folder)).unwrap().is_none());
    }

    #[test]
    fn npm_stops_at_a_rule_it_cannot_apply() {
        for (field, reason) in [
            (json!([]), "must be an object"),
            (json!({ "ui@": {} }), "no semver range"),
            (json!({ "ui@latest": {} }), "no semver range"),
            (json!({ "@acme": {} }), "the name of a package"),
            (json!({ "ui": { "scripts": {} } }), "isn't supported"),
            (
                json!({ "ui": { "dependencies": { "a": null } } }),
                "would remove",
            ),
            (
                json!({ "ui": { "dependencies": { "a": "-" } } }),
                "would remove",
            ),
            (
                json!({ "ui": {}, "ui@1": {} }),
                "several packageExtensions rules match ui@1.2.0",
            ),
            (
                json!({ "ui": { "optionalDependencies": { "own": "2" } } }),
                "already",
            ),
            (
                json!({ "ui": { "peerDependenciesMeta": { "x": {} } } }),
                "is no peer",
            ),
        ] {
            let mut ui = manifest(json!({ "dependencies": { "own": "1.0.0" } }));
            let extended = rules(ExtensionDialect::Npm, field.clone())
                .and_then(|rules| rules.extend(&mut ui, None));
            let error = extended.expect_err(&field.to_string()).to_string();
            assert!(error.contains(reason), "{field}: {error}");
        }
    }

    #[test]
    fn bun_adds_only_names_the_package_has_nowhere() {
        let field = json!({
            "ui": {
                "dependencies": { "a": "^1.0.0", "own": "9.0.0", "react": "9.0.0" },
                "optionalDependencies": { "a": "^2.0.0" },
                "peerDependencies": { "react": "9.0.0", "vue": "^3.0.0" }
            },
            "ui@^1.0.0": {
                "dependencies": { "a": "^3.0.0", "b": "^1.0.0" },
                "peerDependenciesMeta": { "react": { "optional": true }, "vue": { "optional": true } }
            },
            "ui@>=2.0.0": { "dependencies": { "never": "1.0.0" } }
        });
        let rules = rules(ExtensionDialect::Bun, field).unwrap();
        let mut ui = manifest(json!({
            "dependencies": { "own": "1.0.0" },
            "peerDependencies": { "react": "^17.0.0" }
        }));
        let applied = rules.extend(&mut ui, None).unwrap().unwrap();
        assert_eq!(
            sections(&ui),
            json!({
                "dependencies": { "b": "^1.0.0", "own": "1.0.0" },
                "optionalDependencies": { "a": "^2.0.0" },
                "peerDependencies": { "react": "^17.0.0", "vue": "^3.0.0" },
                "peerDependenciesMeta": { "react": true, "vue": true }
            })
        );
        assert_eq!(
            *applied,
            AppliedExtension {
                dependencies: vec!["a".to_string(), "b".to_string()],
                peer_dependencies: vec!["vue".to_string()],
                peer_dependencies_meta: vec!["react".to_string()],
                ..Default::default()
            }
        );
    }

    #[test]
    fn bun_goes_on_without_a_rule_it_cannot_read() {
        let field = json!({
            "ui@": { "dependencies": { "a": "1" } },
            "ui@latest": { "dependencies": { "b": "1" } },
            "@acme": { "dependencies": { "c": "1" } },
            "ui@1.x": { "dependencies": { "d": "file:../d" } },
            "ui@npm:^1.0.0": { "dependencies": { "e": "acme/e", "f": "https://example.com/f.tgz" } }
        });
        let rules = rules(ExtensionDialect::Bun, field).unwrap();
        let mut ui = manifest(json!({}));
        rules.extend(&mut ui, None).unwrap();
        let added: Vec<&String> = ui.dependencies.keys().collect();
        assert_eq!(added, ["e", "f"]);
    }

    /// A package from `bun.lock` as `field` makes it of one that declares `own` and the
    /// peer `react`.
    fn locked(field: &Value) -> LockedPackage {
        let mut ui = manifest(json!({
            "dependencies": { "own": "1.0.0" },
            "peerDependencies": { "react": "^17.0.0" }
        }));
        let rules = rules(ExtensionDialect::Bun, field.clone()).unwrap();
        let applied_extension = rules.extend(&mut ui, None).unwrap();
        let optional = ui.optional_dependencies.keys().cloned().collect();
        let mut declared = ui.dependencies;
        declared.extend(ui.optional_dependencies);
        let meta = ui.peer_dependencies_meta.into_iter();
        LockedPackage {
            name: "ui".to_string(),
            version: "1.2.0".to_string(),
            dep_path: "ui@1.2.0".to_string(),
            declared_dependencies: declared,
            declared_dependencies_known: true,
            declared_optional: optional,
            peer_dependencies: ui.peer_dependencies,
            peer_dependencies_meta: meta
                .map(|(name, meta)| {
                    let optional = meta.optional;
                    (name, aube_lockfile::PeerDepMeta { optional })
                })
                .collect(),
            applied_extension,
            ..Default::default()
        }
    }

    #[test]
    fn a_bun_lockfile_goes_only_with_the_rules_it_was_written_with() {
        let extend = |fields: Value| json!({ "ui": fields });
        let all = [
            json!({}),
            extend(json!({ "dependencies": { "a": "^1.0.0" } })),
            extend(json!({ "dependencies": { "a": "^1.1.0" } })),
            extend(json!({ "optionalDependencies": { "a": "^1.0.0" } })),
            extend(json!({ "peerDependencies": { "a": "^1.0.0" } })),
            extend(json!({
                "peerDependencies": { "a": "^1.0.0" },
                "peerDependenciesMeta": { "a": { "optional": true } }
            })),
            extend(json!({ "peerDependenciesMeta": { "react": { "optional": true } } })),
        ];
        for (at, before) in all.iter().enumerate() {
            let mut graph = LockfileGraph::default();
            let ui = locked(before);
            graph.packages.insert(ui.dep_path.clone(), ui);
            for (with, now) in all.iter().enumerate() {
                let rules = rules(ExtensionDialect::Bun, now.clone()).unwrap();
                let drift = rules.drift(&graph, LockfileKind::Bun, true);
                // Bun lists an unresolved required peer as an optional one.
                let is_same = at == with || (at, with) == (5, 4);
                assert_eq!(drift.is_none(), is_same, "{before} then {now}: {drift:?}");
            }
        }
    }

    #[test]
    fn a_lockfile_without_a_trace_of_the_rules_is_refused_where_their_version_is_pinned() {
        let field = json!({ "ui": { "dependencies": { "a": "^1.0.0" } } });
        for (dialect, kind) in [
            (ExtensionDialect::Npm, LockfileKind::Npm),
            (ExtensionDialect::Bun, LockfileKind::Bun),
        ] {
            let mut graph = LockfileGraph::default();
            graph.npm_header.lockfile_version = Some(4);
            let ui = locked(&json!({}));
            graph.packages.insert(ui.dep_path.clone(), ui);
            let refused = |is_pinned, graph: &LockfileGraph, frozen| {
                let field = Some(field.clone());
                let project = ManifestExtensions {
                    dialect,
                    field,
                    is_pinned,
                };
                let rules = RecordedExtensions::parse(&project).unwrap();
                rules.drift(graph, kind, frozen).is_some()
            };
            assert!(refused(true, &graph, true), "{kind:?}");
            assert!(!refused(false, &graph, true), "{kind:?}");
            assert!(refused(false, &graph, false), "{kind:?}");
            graph.packages.values_mut().for_each(|pkg| {
                pkg.applied_extension = Some(Default::default());
            });
            assert!(refused(false, &graph, true), "{kind:?}");
        }
    }
}
