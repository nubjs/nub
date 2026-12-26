//! Whether each dependency in an npm lockfile is locked to what is asked for now.
//!
//! `package-lock.json` has the range each package declares and no overrides. So an
//! override that was added, changed, or removed shows only in a package that neither the
//! override in effect nor, without one, the declared range can have picked. npm compares
//! them the same way (`Edge.satisfiedBy` in Arborist), for what a project itself declares and
//! for every package that the root leads to. It doesn't go through a link, so below a workspace
//! package it leaves one that an override should have moved.

use crate::local_source::{is_declared_source, is_non_registry_specifier};
use aube_lockfile::npm::NpmCopy;
use aube_lockfile::{
    LocalSource, LockedPackage, LockfileGraph, NpmNode, Projects, SectionPrecedence,
};
use aube_util::overrides::{Above, Blocks, OverrideMap, OverrideRule, OverrideSelection, compile};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::borrow::Cow;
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

/// Whose dependencies [`unasked_dependency`] compares.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AskedBy {
    /// What the projects declare, which is where `npm ci` refuses a lockfile. It takes one
    /// that has another version below a package.
    Projects,
    Anything,
}

/// Whether `npm ci` takes `graph` though the project at `path` asks for `name` at `spec`, and
/// is locked to `locked`. It goes by the version even if `spec` names another package.
///
/// npm builds the tree anew and wants each of its versions in the lockfile, at the same
/// place. A right version goes to the root where nothing else is in its way. So a wrong copy
/// in the project's own `node_modules` gives way to a right one at the root, or, with none
/// there, stays because it is newer.
fn npm_ci_takes(
    graph: &LockfileGraph,
    path: &str,
    name: &str,
    locked: &LockedPackage,
    spec: &str,
) -> bool {
    if is_non_registry_specifier(spec) {
        return false;
    }
    let range = match parse_npm_spec(spec) {
        Some(NpmSpec::Alias { range, .. }) => range.unwrap_or("*"),
        Some(NpmSpec::Range(range)) => range,
        None => spec,
    };
    let version = locked.recorded_version();
    let fits = |version: Option<&str>| version.is_none_or(|it| aube_lockfile::may_admit(range, it));
    if fits(version) {
        return true;
    }
    let place = format!("node_modules/{name}");
    if !graph.npm_tree.contains_key(&format!("{path}/{place}")) {
        return false;
    }
    match graph.npm_tree.get(&place) {
        Some(NpmNode::Package(key)) => {
            let at_root = graph.packages.get(key);
            fits(at_root.and_then(LockedPackage::recorded_version))
        }
        Some(NpmNode::Link(_)) => true,
        None => {
            let lowest = aube_semver::parse_range(range).ok();
            let lowest = lowest.and_then(|range| range.min_version());
            lowest < version.and_then(aube_semver::Version::parse)
        }
    }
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
    asked_by: AskedBy,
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
    let reason = |owner: &str, declared: Declared<'_>, locked: &LockedPackage, wanted: &str| {
        let (name, version) = (declared.name, &locked.version);
        match wanted == declared.range {
            true => format!("{owner} asks for {name} {wanted}, but the lockfile has {version}"),
            false => {
                format!(
                    "an override asks for {name} {wanted} in {owner}, but the lockfile has {version}"
                )
            }
        }
    };

    let (ignored, outside) = (BTreeSet::new(), Blocks::default());
    // Each with whether only a further copy of a package leads there.
    let mut queue: Vec<((&str, bool), Blocks)> = Vec::new();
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
            let (mut wanted, below) = overrides.wanted(declared, locked, above);
            if asked_by == AskedBy::Projects {
                wanted = wanted.filter(|it| !npm_ci_takes(graph, path, &dep.name, locked, it));
            }
            if own.is_some() {
                depended_on.insert(&dep.dep_path);
            }
            unasked.extend(wanted.map(|wanted| Unasked {
                name: &dep.name,
                peer: own.is_none().then_some(&*dep.dep_path),
                reason: reason(aube_lockfile::project_label(path), declared, locked, wanted),
            }));
            queue.push(((&dep.dep_path, false), below));
        }
    }
    if asked_by == AskedBy::Projects {
        // Which peer is locked can be up to a package further down.
        let found = unasked.into_iter().find(|it| it.peer.is_none());
        return found.map(|it| it.reason);
    }

    // Only an override can ask for something else in a further copy (below), and only in place
    // of a version that it doesn't allow.
    let is_overruled = |locked: &LockedPackage| {
        let rules = rules.iter().filter(|rule| rule.target.name == locked.name);
        let mut wanted = rules.filter_map(|rule| rule.replacement.as_deref());
        wanted.any(|wanted| !can_stand_for(locked, wanted, Some(projects.root)))
    };
    let npm_copies = match graph.packages.values().any(is_overruled) {
        true => graph.npm_copies(),
        false => Cow::default(),
    };
    let mut copies: BTreeMap<&str, Vec<&NpmCopy>> = BTreeMap::new();
    for copy in npm_copies.values() {
        copies.entry(&copy.package).or_default().push(copy);
    }
    let mut reached: BTreeMap<(&str, bool), Vec<Blocks>> = BTreeMap::new();
    let mut below: BTreeMap<(&str, bool), Vec<Unasked>> = BTreeMap::new();
    while let Some(((dep_path, in_copy), blocks)) = queue.pop() {
        let Some(package) = graph.packages.get(dep_path) else {
            continue;
        };
        let known = reached.entry((dep_path, in_copy)).or_default();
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
            .filter(|(name, _)| !package.bundled_dependencies.contains(name))
            .filter_map(|(name, edge)| {
                let key = graph.edge_target(name, edge)?;
                Some((name, graph.packages.get_key_value(&key)?, in_copy))
            });
        let further = copies.get(dep_path).into_iter().flatten();
        let further = further
            .flat_map(|copy| &copy.finds)
            .filter_map(|(name, key)| Some((name, graph.packages.get_key_value(key)?, true)));
        for (name, (key, locked), in_copy) in edges.chain(further) {
            let own = package.declared_dependencies.get(name);
            let Some(range) = own.or_else(|| package.peer_dependencies.get(name)) else {
                continue;
            };
            if package.ships(name) || is_settled(locked) {
                continue;
            }
            let declared = Declared {
                name,
                range,
                is_peer: own.is_none(),
            };
            let (wanted, below) = overrides.wanted(declared, locked, above);
            // npm repairs no copy below a workspace project while another one has what the
            // package declares, and neither does the writer. A resolve gives a further copy
            // another version for an override alone.
            let wanted = wanted.filter(|wanted| {
                let fits = |held: &LockedPackage| can_stand_for(held, range, None);
                *wanted != range || !(in_copy || graph.an_npm_copy_finds(dep_path, name, fits))
            });
            if own.is_some() {
                depended_on.insert(key);
            }
            wrong.extend(wanted.map(|wanted| Unasked {
                name,
                peer: own.is_none().then_some(key),
                reason: reason(&package.spec_key(), declared, locked, wanted),
            }));
            queue.push(((key, in_copy), below));
        }
        match below.entry((dep_path, in_copy)) {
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
        unasked_by(AskedBy::Anything, lock, dependencies, overrides)
    }

    fn unasked_by(
        asked_by: AskedBy,
        lock: &str,
        dependencies: &str,
        overrides: serde_json::Value,
    ) -> Option<String> {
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
            asked_by,
        )
    }

    #[test]
    fn a_dependency_no_override_in_effect_can_have_picked_is_found() {
        let of_mid = |wanted: &str| {
            let locked = "in mid@1.0.0, but the lockfile has 1.2.0";
            Some(format!("an override asks for deep {wanted} {locked}"))
        };
        let of_wrap =
            "an override asks for host 2.0.0 in wrap@1.0.0, but the lockfile has 1.0.0".to_string();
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
            let found = unasked_by(AskedBy::Projects, LOCK, "mid wrap", overrides);
            assert_eq!(found, None);
        }
        // `npm ci` looks at what the project itself declares.
        let own = json!({ "mid": "2.0.0", "deep": "2.0.0" });
        let found = unasked_by(AskedBy::Projects, LOCK, "mid wrap", own);
        let reason =
            "an override asks for mid 2.0.0 in the root project, but the lockfile has 1.0.0";
        assert_eq!(found.as_deref(), Some(reason));
        let below_wrap = unasked(LOCK, "wrap", json!({ "wrap": { "deep": "2.0.0" } }));
        assert_eq!(below_wrap, of_mid("2.0.0"));
        // A second `mid` finds another `deep`, and that one a `leaf` of its own.
        let copy = LOCK.replace(
            r#""node_modules/wrap": {"#,
            r#""node_modules/wrap/node_modules/deep": {
      "version": "1.1.0",
      "dependencies": { "leaf": "^1.0.0" }
    },
    "node_modules/wrap/node_modules/leaf": { "version": "2.0.0" },
    "node_modules/wrap/node_modules/mid": {
      "version": "1.0.0",
      "integrity": "sha512-mid==",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/wrap": {"#,
        );
        let below_copy =
            "an override asks for leaf 1.0.0 in deep@1.1.0, but the lockfile has 2.0.0";
        for (overrides, expected) in [
            (json!({}), None),
            (json!({ "deep": "^1.1.0" }), None),
            (
                json!({ "deep": "1.2.0" }),
                Some("an override asks for deep 1.2.0 in mid@1.0.0, but the lockfile has 1.1.0"),
            ),
            (json!({ "leaf": "1.0.0" }), Some(below_copy)),
        ] {
            let found = unasked(&copy, "mid wrap", overrides.clone());
            assert_eq!(found.as_deref(), expected, "{overrides}");
        }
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

    #[test]
    fn a_package_that_npm_ci_leaves_where_it_is_is_no_projects_to_refuse() {
        let lock = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "app", "workspaces": ["one"] },
    "node_modules/one": { "resolved": "one", "link": true },
    "one": { "dependencies": { "deep": "^1.0.0" } },
    "one/node_modules/deep": { "version": "1.2.0" }
  }
}"#;
        let hoisted = lock.replace("one/node_modules/deep", "node_modules/deep");
        let beside = |version: &str| {
            let at_root =
                format!(r#""node_modules/deep": {{ "version": "{version}" }}, "one": {{"#);
            lock.replace(r#""one": {"#, &at_root)
        };
        let (beside_older, beside_newer) = (beside("1.0.0"), beside("2.0.0"));
        let linked = hoisted.replace(
            r#""node_modules/deep": {"#,
            r#""node_modules/deep": { "resolved": "deep", "link": true }, "deep": {"#,
        );
        let refuses = |lock: &str, section: &str, wanted: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package-lock.json"), lock).unwrap();
            let root =
                json!({ "name": "app", "workspaces": ["one"], "overrides": { "deep": wanted } });
            let one = json!({ "name": "one", section: { "deep": "^1.0.0" } });
            let projects = [(".", root), ("one", one)]
                .map(|(path, it)| (path.to_string(), serde_json::from_value(it).unwrap()));
            let graph = aube_lockfile::parse_lockfile(dir.path(), &projects[0].1).unwrap();
            let projects = Projects::unlinked(&projects);
            let (none, npm) = (OverrideMap::new(), OverrideSelection::NPM);
            unasked_dependency(&graph, projects, &none, npm, AskedBy::Projects).is_some()
        };
        for (wanted, expected) in [
            ("1.1.0", [true, false, true, true]),
            ("1.0.0", [true, false, false, true]),
            ("^1.3.0", [true, true, true, true]),
            ("2.0.0", [true, true, true, false]),
            // npm goes by the version, whatever package has it.
            ("npm:other@^1.0.0", [false; 4]),
            ("npm:other@2", [true, true, true, false]),
            ("acme/deep", [true; 4]),
        ] {
            let locks = [&hoisted, lock, &beside_older, &beside_newer];
            assert_eq!(
                locks.map(|lock| refuses(lock, "dependencies", wanted)),
                expected,
                "{wanted}"
            );
            let of_a_folder = refuses(&linked, "dependencies", wanted);
            assert_eq!(of_a_folder, expected[0], "{wanted}, a folder at the root");
        }
        let peer = refuses(&hoisted, "peerDependencies", "2.0.0");
        assert!(!peer, "which peer is locked can be up to another package");
    }

    /// Of an override that is gone, the lockfile has only the package.
    #[test]
    fn a_dependency_out_of_its_declared_range_is_found() {
        let moved = LOCK.replace("1.2.0", "2.0.0");
        let wrong = "mid@1.0.0 asks for deep ^1.0.0, but the lockfile has 2.0.0".to_string();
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
        let of_override =
            "an override asks for deep 1.2.0 in mid@1.0.0, but the lockfile has 2.0.0";
        assert_eq!(of_deep.as_deref(), Some(of_override));
        // npm installs a peer out of its range with `--legacy-peer-deps`.
        let host = r#""node_modules/host": { "version": "1.0.0""#;
        let peer = LOCK.replace(host, &host.replace("1.0.0", "2.0.0"));
        assert_eq!(unasked(&peer, "mid wrap", json!({})), None);
        // And it takes any package of that name whose version is in range.
        let alias = LOCK.replace(r#""1.2.0","#, r#""1.2.0", "name": "other","#);
        assert_eq!(unasked(&alias, "mid wrap", json!({})), None);
    }
}
