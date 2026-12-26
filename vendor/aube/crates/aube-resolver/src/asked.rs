//! Whether each dependency in an npm lockfile is locked to what is asked for now.
//!
//! `package-lock.json` has the range each package declares and no overrides. So an
//! override that was added, changed, or removed shows only in a package that neither the
//! override in effect nor, without one, the declared range can have picked. npm compares
//! them the same way (`Edge.satisfiedBy` in Arborist), for what a project itself declares and
//! for every package that the root leads to. It doesn't go through a link, so below a workspace
//! package it leaves one that an override should have moved.

use crate::local_source::{is_declared_source, is_non_registry_specifier};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph, Projects, SectionPrecedence};
use aube_util::overrides::{Above, Blocks, OverrideMap, OverrideRule, OverrideSelection, compile};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The overrides in effect.
struct Overrides<'a> {
    rules: &'a [OverrideRule],
    selection: OverrideSelection,
    /// The project's folder, where a path in an override starts.
    root: &'a Path,
}

/// What a project or a package says of one of its dependencies.
#[derive(Clone, Copy)]
struct Declared<'a> {
    name: &'a str,
    range: &'a str,
    /// Only an override can say what a peer is. npm installs one that is out of range too
    /// (`--legacy-peer-deps`).
    is_peer: bool,
}

impl Overrides<'_> {
    /// What is asked for in place of `locked`, unless that can be it, and the nested
    /// overrides in force below it.
    fn wanted<'a>(
        &'a self,
        declared: Declared<'a>,
        locked: &LockedPackage,
        above: Above<'_>,
    ) -> (Option<&'a str>, Blocks) {
        let Declared {
            name,
            range,
            is_peer,
        } = declared;
        let (rule, below) = (self.selection).enter_rule(self.rules, name, range, range, above);
        let value = rule.and_then(|rule| Some((rule, rule.replacement.as_deref()?)));
        let Some((rule, value)) = value else {
            let wanted = !is_peer && !can_stand_for(locked, range, None);
            return (wanted.then_some(range), below);
        };
        // npm leaves a version that a key's range doesn't name, though the declared range
        // meets the key's.
        let outside_key = || {
            let key = rule.target.version_req.as_deref();
            key.is_some_and(|key| !can_stand_for(locked, key, None))
                && can_stand_for(locked, range, None)
        };
        let wanted = !can_stand_for(locked, value, Some(self.root)) && !outside_key();
        (wanted.then_some(value), below)
    }
}

/// Whether npm takes `locked` for a dependency on `spec`. It goes by the version alone,
/// whatever package has it, unless `spec` names one or a source. A tag could have been
/// anything. A path is compared if `from`, the folder it starts at, is given.
pub(crate) fn can_stand_for(locked: &LockedPackage, spec: &str, from: Option<&Path>) -> bool {
    let spec = spec.trim();
    if is_non_registry_specifier(spec) {
        let root = from.unwrap_or(Path::new(""));
        let asked = LocalSource::declared(spec, root, root);
        let Some((held, asked)) = locked.local_source.as_ref().zip(asked) else {
            return false;
        };
        return match (held.path(), asked.path()) {
            (Some(_), Some(_)) => from.is_none_or(|root| held.has_path_of(&asked, root)),
            (None, None) => is_declared_source(held, &asked),
            _ => false,
        };
    }
    let range = match parse_npm_spec(spec) {
        Some(NpmSpec::Alias { name, .. }) if name != locked.registry_name() => return false,
        Some(NpmSpec::Alias { range, .. }) => range.unwrap_or("*"),
        Some(NpmSpec::Range(range)) => range,
        None => spec,
    };
    let version = locked.recorded_version();
    version.is_none_or(|version| aube_lockfile::may_admit(range, version))
}

/// A dependency that is locked to something else than is asked for.
struct Unasked<'a> {
    name: &'a str,
    /// What it is locked to, for a peer.
    peer: Option<&'a str>,
    reason: String,
}

/// Why `graph`, read from npm's lockfile, no longer has what `projects` ask for: the first
/// dependency that is locked to something else.
///
/// Where paths with different overrides meet at a package, one path that asks for what is
/// locked is enough. The lockfile has one copy of the package for all of them, and npm
/// leaves it as well.
pub fn unasked_dependency(
    graph: &LockfileGraph,
    projects: Projects<'_>,
    workspace_overrides: &OverrideMap,
    selection: OverrideSelection,
) -> Option<String> {
    let (_, root) = projects.manifests.iter().find(|(path, _)| path == ".")?;
    let rules = compile(&aube_lockfile::effective_overrides(
        root,
        workspace_overrides,
        &BTreeMap::new(),
    ));
    let overrides = Overrides {
        rules: &rules,
        selection,
        root: projects.root,
    };
    let npm = SectionPrecedence::Npm;
    let linked = aube_lockfile::linked_directories(projects, npm);
    let blocks = aube_lockfile::project_blocks(&rules, selection, projects, npm);
    let members: BTreeSet<&str> = projects.manifests.iter().map(|(path, _)| &**path).collect();
    // Which project is linked where is no question of versions, and a package comes with
    // what it bundles.
    let is_settled = |locked: &LockedPackage| match &locked.local_source {
        Some(link @ LocalSource::Link(_)) => {
            members.contains(&*normalize_dep_path(&link.path_posix()))
        }
        _ => locked.in_bundle,
    };
    // A peer that something else depends on is what that asks for.
    let mut depended_on: BTreeSet<&str> = BTreeSet::new();
    let reason = |owner: &str, name: &str, locked: &LockedPackage, wanted: &str| {
        let version = &locked.version;
        format!("{owner} has {name} {version}, but {wanted} is asked for")
    };

    let (ignored, outside) = (BTreeSet::new(), Blocks::default());
    let mut queue: Vec<(&str, Blocks)> = Vec::new();
    let mut unasked: Vec<Unasked> = Vec::new();
    for (path, manifest) in projects.manifests.iter().chain(&linked) {
        let parent = aube_lockfile::project_ident(path, manifest, selection);
        let above = Above {
            parents: parent.as_slice(),
            blocks: blocks.get(path).unwrap_or(&outside),
        };
        let declared: BTreeMap<&str, &str> =
            aube_lockfile::declared_dependencies(manifest, &ignored, npm, |_| false)
                .map(|dep| (dep.name.as_str(), dep.range.as_str()))
                .collect();
        for dep in graph.importers.get(path).into_iter().flatten() {
            let locked = graph.packages.get(&dep.dep_path);
            let Some(locked) = locked.filter(|locked| !is_settled(locked)) else {
                continue;
            };
            let own = declared.get(dep.name.as_str()).copied();
            let peer = || {
                manifest
                    .peer_dependencies
                    .get(&dep.name)
                    .map(String::as_str)
            };
            let Some(range) = own.or_else(peer) else {
                continue;
            };
            let declared = Declared {
                name: &dep.name,
                range,
                is_peer: own.is_none(),
            };
            let (wanted, below) = overrides.wanted(declared, locked, above);
            if own.is_some() {
                depended_on.insert(&dep.dep_path);
            }
            unasked.extend(wanted.map(|wanted| Unasked {
                name: &dep.name,
                peer: own.is_none().then_some(&*dep.dep_path),
                reason: reason(path, &dep.name, locked, wanted),
            }));
            queue.push((&dep.dep_path, below));
        }
    }

    let mut reached: BTreeMap<&str, Vec<Blocks>> = BTreeMap::new();
    let mut below: BTreeMap<&str, Vec<Unasked>> = BTreeMap::new();
    while let Some((dep_path, blocks)) = queue.pop() {
        let Some(package) = graph.packages.get(dep_path) else {
            continue;
        };
        let known = reached.entry(dep_path).or_default();
        // npm locks what a linked directory depends on as a project's.
        if known.contains(&blocks) || matches!(package.local_source, Some(LocalSource::Link(_))) {
            continue;
        }
        known.push(blocks.clone());
        let parent = [(package.name.clone(), package.version.clone())];
        let above = Above {
            parents: &parent,
            blocks: &blocks,
        };
        let mut wrong = Vec::new();
        let edges = (package.dependencies.iter())
            .filter(|(name, _)| !package.bundled_dependencies.contains(name));
        for (name, edge) in edges {
            let own = package.declared_dependencies.get(name);
            let Some(range) = own.or_else(|| package.peer_dependencies.get(name)) else {
                continue;
            };
            let target = graph.edge_target(name, edge);
            let target = target.and_then(|key| graph.packages.get_key_value(&key));
            let Some((key, locked)) = target.filter(|(_, locked)| !is_settled(locked)) else {
                continue;
            };
            let declared = Declared {
                name,
                range,
                is_peer: own.is_none(),
            };
            let (wanted, below) = overrides.wanted(declared, locked, above);
            // npm repairs no copy below a workspace project while another one has what the
            // package declares, and neither does the writer.
            let wanted = wanted.filter(|wanted| {
                let fits = |held: &LockedPackage| can_stand_for(held, range, None);
                *wanted != range || !graph.an_npm_copy_finds(dep_path, name, fits)
            });
            if own.is_some() {
                depended_on.insert(key);
            }
            wrong.extend(wanted.map(|wanted| Unasked {
                name,
                peer: own.is_none().then_some(key),
                reason: reason(&package.spec_key(), name, locked, wanted),
            }));
            queue.push((key, below));
        }
        match below.entry(dep_path) {
            Entry::Vacant(entry) => {
                entry.insert(wrong);
            }
            Entry::Occupied(mut entry) => entry
                .get_mut()
                .retain(|held| wrong.iter().any(|other| held.name == other.name)),
        }
    }
    unasked.extend(below.into_values().flatten());
    let is_provided = |it: &Unasked| it.peer.is_some_and(|peer| depended_on.contains(peer));
    let found = unasked.into_iter().find(|it| !is_provided(it));
    found.map(|it| it.reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOCK: &str = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": { "name": "app", "dependencies": { "mid": "^1.0.0", "wrap": "^1.0.0" } },
    "node_modules/deep": { "version": "1.2.0", "integrity": "sha512-deep==" },
    "node_modules/host": { "version": "1.0.0", "integrity": "sha512-host==", "peer": true },
    "node_modules/mid": {
      "version": "1.0.0",
      "integrity": "sha512-mid==",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/wrap": {
      "version": "1.0.0",
      "integrity": "sha512-wrap==",
      "dependencies": { "mid": "^1.0.0" },
      "peerDependencies": { "host": "^1.0.0" }
    }
  }
}"#;

    /// What `lock` lacks for a project with these dependencies and `overrides`.
    fn unasked(lock: &str, dependencies: &str, overrides: serde_json::Value) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package-lock.json"), lock).unwrap();
        let names = dependencies.split(' ');
        let dependencies: BTreeMap<&str, &str> = names.map(|name| (name, "^1.0.0")).collect();
        let root = json!({ "name": "app", "dependencies": dependencies, "overrides": overrides });
        let root = serde_json::from_value(root).unwrap();
        let graph = aube_lockfile::parse_lockfile(dir.path(), &root).unwrap();
        let projects = [(".".to_string(), root)];
        let projects = Projects::unlinked(&projects);
        unasked_dependency(
            &graph,
            projects,
            &OverrideMap::new(),
            OverrideSelection::NPM,
        )
    }

    #[test]
    fn a_dependency_no_override_in_effect_can_have_picked_is_found() {
        let of_mid = |wanted: &str| {
            Some(format!(
                "mid@1.0.0 has deep 1.2.0, but {wanted} is asked for"
            ))
        };
        let of_wrap = "wrap@1.0.0 has host 1.0.0, but 2.0.0 is asked for".to_string();
        for (overrides, expected) in [
            (json!({}), None),
            (json!({ "deep": "2.0.0" }), of_mid("2.0.0")),
            (json!({ "deep": "^1.1.0" }), None),
            (json!({ "deep": "latest" }), None),
            // By a key's range, npm goes for the version that is there.
            (json!({ "deep@1": "2.0.0" }), of_mid("2.0.0")),
            (json!({ "deep@1.1.0": "2.0.0" }), None),
            (json!({ "deep@2": "3.0.0" }), None),
            (json!({ "deep": "npm:other@1" }), of_mid("npm:other@1")),
            (json!({ "deep": "acme/deep" }), of_mid("acme/deep")),
            (json!({ "deep": "file:./deep" }), of_mid("file:./deep")),
            (json!({ "mid": { "deep": "2.0.0" } }), of_mid("2.0.0")),
            // The project has the same `mid`, and there it asks for this `deep`.
            (json!({ "wrap": { "deep": "2.0.0" } }), None),
            (json!({ "host": "2.0.0" }), Some(of_wrap)),
        ] {
            let found = unasked(LOCK, "mid wrap", overrides.clone());
            assert_eq!(found, expected, "{overrides}");
        }
        let below_wrap = unasked(LOCK, "wrap", json!({ "wrap": { "deep": "2.0.0" } }));
        assert_eq!(below_wrap, of_mid("2.0.0"));
        // The project's own `host` is the peer too, and no override moves that.
        let wrap = r#""wrap": "^1.0.0" }"#;
        let provided = LOCK.replace(wrap, &wrap.replace(" }", r#", "host": "^1.0.0" }"#));
        let of_wrap = json!({ "wrap": { "host": "2.0.0" } });
        assert_eq!(unasked(&provided, "mid wrap host", of_wrap), None);
        // `mid` ships its own `deep`, which npm lists only where it has unpacked `mid`.
        let mid = r#""integrity": "sha512-mid==","#;
        let bundled = LOCK.replace(mid, &format!(r#"{mid} "bundleDependencies": ["deep"],"#));
        let of_deep = json!({ "deep": "2.0.0" });
        assert_eq!(unasked(&bundled, "mid wrap", of_deep), None);
    }

    /// Of an override that is gone, the lockfile has only the package.
    #[test]
    fn a_dependency_out_of_its_declared_range_is_found() {
        let moved = LOCK.replace("1.2.0", "2.0.0");
        let wrong = "mid@1.0.0 has deep 2.0.0, but ^1.0.0 is asked for".to_string();
        assert_eq!(unasked(&moved, "mid wrap", json!({})), Some(wrong.clone()));
        assert_eq!(
            unasked(&moved, "mid wrap", json!({ "deep": "2.0.0" })),
            None
        );
        // npm leaves a copy like that where another one of the package has the right version.
        let copy = r#""node_modules/wrap/node_modules/deep": { "version": "1.2.0" },
    "node_modules/wrap/node_modules/mid": {
      "version": "1.0.0",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/wrap": {"#;
        let twice = moved.replace(r#""node_modules/wrap": {"#, copy);
        assert_eq!(unasked(&twice, "mid wrap", json!({})), None);
        let of_deep = unasked(&twice, "mid wrap", json!({ "deep": "1.2.0" }));
        assert_eq!(of_deep, Some(wrong.replace("^1.0.0", "1.2.0")));
        // npm installs a peer out of its range with `--legacy-peer-deps`.
        let host = r#""node_modules/host": { "version": "1.0.0""#;
        let peer = LOCK.replace(host, &host.replace("1.0.0", "2.0.0"));
        assert_eq!(unasked(&peer, "mid wrap", json!({})), None);
        // And it takes any package of that name whose version is in range.
        let alias = LOCK.replace(r#""1.2.0","#, r#""1.2.0", "name": "other","#);
        assert_eq!(unasked(&alias, "mid wrap", json!({})), None);
    }
}
