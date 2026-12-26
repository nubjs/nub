//! Whether a lockfile still installs what the projects declare, for the package
//! managers that ask that rather than whether each recorded range reads the same.
//!
//! `npm ci` builds the tree the manifests ask for on top of the locked one, and
//! refuses where that needs a package the lockfile does not place there
//! (`validateLockfile`). `bun install --frozen-lockfile` does the same, and also
//! refuses when the tree would lose a package (`Lockfile::eql`). So a range that
//! still admits the locked version, a dependency moved to another section, and one
//! that another package already brings in all install (measured, npm 11.21 and
//! 12.2, Bun 1.3.14 and 1.5.0). pnpm compares the ranges' text ([`crate::drift`]).

use crate::drift::{DriftStatus, effective_overrides};
use crate::{
    DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph, LockfileKind, Projects,
    SectionPrecedence,
};
use aube_manifest::PackageJson;
use aube_manifest::catalogs::catalog_range;
use aube_util::overrides::{Above, Blocks, Declared, OverrideMap, Section};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::collections::{BTreeMap, BTreeSet, HashSet};

impl LockfileGraph {
    /// Whether `self`, a lockfile read with [`crate::parse_lockfile_for_projects`],
    /// places everything `projects` and `linked` declare. `recorded` is the same
    /// lockfile as it was written, whose declarations hold by definition.
    pub fn check_declared(
        &self,
        recorded: &LockfileGraph,
        projects: Projects<'_>,
        linked: &[(String, PackageJson)],
        workspace_overrides: &OverrideMap,
        workspace_catalogs: &BTreeMap<String, BTreeMap<String, String>>,
        kind: LockfileKind,
    ) -> DriftStatus {
        let precedence = SectionPrecedence::of(kind);
        let workspace = projects;
        let projects = workspace.manifests;
        let root = projects.iter().find(|(importer, _)| importer == ".");
        let overrides = root.map_or_else(OverrideMap::new, |(_, manifest)| {
            effective_overrides(manifest, workspace_overrides, workspace_catalogs)
        });
        let rules = aube_util::overrides::compile(&overrides);
        let selections = aube_util::engine_context().override_selections;
        let blocks = crate::project_blocks(&rules, selections[0], workspace, precedence);
        let outside = Blocks::default();
        let stale = |importer: &str, reason: String| DriftStatus::Stale {
            reason: match importer {
                "." => reason,
                importer => format!("{importer}: {reason}"),
            },
        };

        // A directory nothing links to any more has no importer left to compare.
        let linked = linked
            .iter()
            .filter(|(importer, _)| self.importers.contains_key(importer));
        // npm leaves what such a directory bundles to the directory.
        let linked = linked.map(|(importer, manifest)| {
            (importer, manifest, crate::drift::bundled_names(manifest))
        });
        let listed = projects
            .iter()
            .map(|(importer, manifest)| (importer, manifest, BTreeSet::new()));
        for (importer, manifest, shipped) in listed.chain(linked) {
            let Some(deps) = self.importers.get(importer) else {
                return DriftStatus::Stale {
                    reason: format!("{importer} is in the workspace but not in the lockfile"),
                };
            };
            let was = recorded.importers.get(importer).into_iter().flatten();
            let project = crate::project_ident(importer, manifest, selections[0]);
            let above = Above {
                parents: project.as_slice(),
                blocks: blocks.get(importer).unwrap_or(&outside),
            };
            let unresolved = recorded.skipped_optional_dependencies.get(importer);
            let precedence = precedence.for_importer(importer);
            let ignored = &self.ignored_optional_dependencies;
            let dependencies =
                crate::declared_dependencies(manifest, ignored, precedence, |_| false)
                    .map(|dep| (dep.name, dep.range, Some(dep.section)));
            // npm's `legacy-peer-deps` installs none.
            let peers = (self.settings.auto_install_peers)
                .then(|| manifest.non_optional_peer_dependencies())
                .into_iter()
                .flatten()
                .filter(|(name, _)| {
                    !manifest.dependencies.contains_key(*name)
                        && !manifest.dev_dependencies.contains_key(*name)
                        && !manifest.optional_dependencies.contains_key(*name)
                })
                .map(|(name, spec)| (name, spec, None));
            for (name, spec, section) in dependencies.chain(peers) {
                let Some(dep) = deps.iter().find(|dep| dep.name == *name) else {
                    if section == Some(DepType::Optional)
                        && unresolved.and_then(|skipped| skipped.get(name)) == Some(spec)
                    {
                        continue;
                    }
                    if shipped.contains(name) {
                        continue;
                    }
                    return stale(importer, format!("manifest adds {name}@{spec}"));
                };
                if was
                    .clone()
                    .any(|was| was.name == *name && was.specifier.as_ref() == Some(spec))
                {
                    continue;
                }
                // Bun installs a project's own peer whatever version is there.
                if section.is_none() && kind == LockfileKind::Bun {
                    continue;
                }
                let range = catalog_range(spec, name, workspace_catalogs).unwrap_or(spec);
                let declared_in = section.map_or(Section::Peer, Section::from);
                let declared = Declared::new(name, spec, Some(declared_in)).with_range(range);
                let overridden = selections
                    .iter()
                    .find_map(|it| Some((it, it.pick(&rules, declared, above)?)));
                // Where a path starts.
                let (range, folder) = match overridden {
                    Some((it, value)) if it.starts_at_root(value) => (value, "."),
                    Some((_, value)) => (value, importer.as_str()),
                    None => (range, importer.as_str()),
                };
                let recorded = was.clone().find(|was| was.name == *name);
                let recorded = recorded.and_then(|was| was.specifier.as_deref());
                if !self.admits(dep, range, recorded, folder, workspace, kind) {
                    let locked = self.packages.get(&dep.dep_path);
                    let locked = locked.map_or("nothing", |package| package.version.as_str());
                    return stale(
                        importer,
                        format!("{name}: manifest says {spec}, lockfile has {locked}"),
                    );
                }
            }
        }

        if kind == LockfileKind::Bun {
            if let Some(reason) = self.wrongly_locked(projects, &overrides, workspace_catalogs) {
                return DriftStatus::Stale { reason };
            }
            let kept = self.installed_by(projects);
            let mut lost: Vec<&str> = recorded
                .installed_by(projects)
                .difference(&kept)
                .filter_map(|dep_path| recorded.packages.get(dep_path))
                // A project stays in the tree whether or not another depends on it.
                .filter(|package| !matches!(package.local_source, Some(LocalSource::Link(_))))
                .map(|package| package.dep_path.as_str())
                .collect();
            lost.sort_unstable();
            if let Some(package) = lost.first() {
                return DriftStatus::Stale {
                    reason: format!("no project needs {package} any more"),
                };
            }
        }
        DriftStatus::Fresh
    }

    /// Unlinks each package that `recorded` needs for a dependency which is gone
    /// from `self`, and that only an optional peer still names. npm and Bun don't
    /// install one for that (`calcDepFlags` in Arborist).
    pub(crate) fn unlink_abandoned_peers(&mut self, recorded: &LockfileGraph) {
        let needed = self.needed();
        let mut abandoned = recorded.needed();
        abandoned.retain(|dep_path| !needed.contains(dep_path));
        if abandoned.is_empty() {
            return;
        }
        self.unlink_optional_peers(|target| abandoned.contains(target));
    }

    /// Drops each package that only optional peers bring in and that another one depends on,
    /// such as its own plugin. Bun drops it from a lockfile (`held_at_load` in its
    /// `lockfile.rs`), so its frozen install refuses one that has it. It keeps a package that
    /// nothing but an optional peer names.
    pub fn drop_what_optional_peers_hold(&mut self) {
        let key =
            |target: &LockedPackage| crate::npm::canonical_key_from_dep_path(&target.dep_path);
        let mut held: HashSet<String> = HashSet::new();
        for package in self.packages.values() {
            let names = package.dependencies.keys();
            let names = names.filter(|name| !is_optional_peer(package, name));
            held.extend(names.filter_map(|name| self.dependency(package, name).map(key)));
        }
        let direct = self.importers.values().flatten();
        let kept = self.closure_along(direct.map(|dep| dep.dep_path.as_str()), |package, name| {
            let is_held = |target: &LockedPackage| held.contains(&key(target));
            !is_optional_peer(package, name) || !self.dependency(package, name).is_some_and(is_held)
        });
        if kept.len() < self.packages.len() {
            self.unlink_optional_peers(|target| !kept.contains(target));
            self.retain_reached();
        }
    }

    /// Unlinks the optional peers that are one of the packages `gone`.
    fn unlink_optional_peers(&mut self, gone: impl Fn(&str) -> bool) {
        let mut unlinked = Vec::new();
        for (dep_path, package) in &self.packages {
            for (name, value) in &package.dependencies {
                if is_optional_peer(package, name)
                    && let Some(target) = self.edge_target(name, value)
                    && gone(&target)
                {
                    unlinked.push((dep_path.clone(), name.clone()));
                }
            }
        }
        for (dep_path, name) in unlinked {
            if let Some(package) = self.packages.get_mut(&dep_path) {
                package.dependencies.remove(&name);
                package.optional_dependencies.remove(&name);
            }
        }
    }

    /// Every package some project leads to other than as an optional peer.
    fn needed(&self) -> HashSet<String> {
        let direct = self.importers.values().flatten();
        self.closure_along(direct.map(|dep| dep.dep_path.as_str()), |package, name| {
            !is_optional_peer(package, name)
        })
    }

    /// Every package the dependencies of `projects` reach.
    fn installed_by(&self, projects: &[(String, PackageJson)]) -> HashSet<String> {
        self.transitive_closure(
            projects
                .iter()
                .filter_map(|(importer, _)| self.importers.get(importer))
                .flatten()
                .map(|dep| dep.dep_path.as_str()),
        )
    }

    /// Whether `range`, in which a path starts at `folder`, admits the package the lockfile
    /// places for `dep`: Arborist's `depValid`. `recorded` is what the lockfile says that the
    /// project declared.
    fn admits(
        &self,
        dep: &DirectDep,
        range: &str,
        recorded: Option<&str>,
        folder: &str,
        projects: Projects<'_>,
        kind: LockfileKind,
    ) -> bool {
        let Some(package) = self.packages.get(&dep.dep_path) else {
            return false;
        };
        let range = range.trim();
        if let Some(spec) = parse_npm_spec(range) {
            let (name, range) = match spec {
                NpmSpec::Alias { name, range } => (name, range.unwrap_or("*")),
                NpmSpec::Range(range) => (dep.name.as_str(), range),
            };
            return package.registry_name() == name && admits_version(package, range, None, kind);
        }
        if range.starts_with("workspace:") {
            return matches!(package.local_source, Some(LocalSource::Link(_)));
        }
        if ["file:", "link:"].iter().any(|it| range.starts_with(it))
            || aube_util::pkg::is_path_spec(range)
        {
            let folder = projects.root.join(folder);
            let asked = LocalSource::declared(range, &folder, projects.root);
            let held = package.local_source.as_ref().zip(asked);
            return held.is_some_and(|(held, asked)| held.has_path_of(&asked, projects.root));
        }
        let project = match &package.local_source {
            Some(LocalSource::RemoteTarball(tarball)) if tarball.url == range => return true,
            Some(source @ LocalSource::Git(_)) if names_commit(source, range, recorded) => {
                return true;
            }
            Some(source @ LocalSource::Link(_)) => {
                let path = normalize_dep_path(&source.path_posix());
                projects
                    .manifests
                    .iter()
                    .find(|(importer, _)| *importer == path)
            }
            Some(_) if !kind.is_npm() => return false,
            _ => None,
        };
        package.alias_of.is_none()
            && admits_version(package, range, project.map(|(_, manifest)| manifest), kind)
    }
}

/// Whether `range` names the commit `source` is locked at, by itself or as another
/// spelling of what the project `recorded`. Any other branch or tag, and a recorded
/// commit's branch, can lead elsewhere by now, which takes a fetch to tell.
fn names_commit(source: &LocalSource, range: &str, recorded: Option<&str>) -> bool {
    let Some(named) = crate::git_source_identity(range) else {
        return false;
    };
    let locked = source.specifier();
    [Some(locked.as_str()), recorded]
        .into_iter()
        .flatten()
        .any(|spec| crate::git_source_identity(spec).as_ref() == Some(&named))
}

/// Whether `package` has `name` as an optional peer, and as nothing else.
fn is_optional_peer(package: &LockedPackage, name: &str) -> bool {
    let peer = package.peer_dependencies_meta.get(name);
    peer.is_some_and(|peer| peer.optional) && !package.declared_dependencies.contains_key(name)
}

/// `semver.satisfies` as npm reads a dependency's range, `project` being the
/// workspace project `package` links to, whose version is the one on disk. npm asks
/// nothing about where the package came from.
fn admits_version(
    package: &LockedPackage,
    range: &str,
    project: Option<&PackageJson>,
    kind: LockfileKind,
) -> bool {
    if matches!(range, "" | "*") {
        return true;
    }
    let version = match project {
        Some(project) => Some(project.version.as_deref().unwrap_or("0.0.0")),
        None => package.recorded_version(),
    };
    let Some(version) = version else {
        return false;
    };
    match aube_semver::parse_range(range) {
        Ok(range) => range.satisfies_str(version),
        // npm takes any package that has an address for a tag; Bun looks the tag up
        // again, which a frozen install that trusts its lockfile does not.
        Err(_) => {
            aube_util::pkg::is_tag_name(range)
                && matches!(
                    package.local_source,
                    None | Some(LocalSource::RemoteTarball(_))
                )
                && kind.is_npm()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const NPM: &str = r#"{
  "name": "root",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "root",
      "workspaces": ["pkgs/*"],
      "dependencies": { "lib": "^1.0.0" },
      "devDependencies": { "tool": "^1.0.0" }
    },
    "node_modules/deep": { "version": "1.1.0", "integrity": "sha512-deep==" },
    "node_modules/lib": {
      "version": "1.5.0",
      "integrity": "sha512-lib==",
      "dependencies": { "deep": "^1.0.0" }
    },
    "node_modules/one": { "resolved": "pkgs/one", "link": true },
    "node_modules/tool": { "version": "1.2.0", "integrity": "sha512-tool==", "dev": true },
    "pkgs/one": { "version": "1.0.0", "dependencies": { "lib": "^1.0.0" } }
  }
}"#;

    const BUN: &str = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
      "dependencies": { "lib": "^1.0.0" },
      "devDependencies": { "tool": "^1.0.0" },
    },
    "pkgs/one": { "name": "one", "version": "1.0.0", "dependencies": { "lib": "^1.0.0" } },
  },
  "packages": {
    "deep": ["deep@1.1.0", "", {}, "sha512-deep=="],
    "lib": ["lib@1.5.0", "", { "dependencies": { "deep": "^1.0.0" } }, "sha512-lib=="],
    "one": ["one@workspace:pkgs/one"],
    "tool": ["tool@1.2.0", "", {}, "sha512-tool=="],
  }
}"#;

    /// `lock` as it was written and as it reads for these projects, and why a frozen
    /// install of them refuses it, if it does. `{root}` in a manifest is the folder they are in.
    fn read(
        kind: LockfileKind,
        lock: &str,
        projects: &[(&str, Value)],
        linked: &[(&str, Value)],
    ) -> (LockfileGraph, LockfileGraph, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(kind.filename()), lock).unwrap();
        let folder = dir.path().to_str().unwrap().replace('\\', "/");
        let on_disk = |projects: &[(&str, Value)]| -> Vec<(String, PackageJson)> {
            let write = |(path, manifest): &(&str, Value)| {
                let project = dir.path().join(path);
                std::fs::create_dir_all(&project).unwrap();
                let manifest = manifest.to_string().replace("{root}", &folder);
                std::fs::write(project.join("package.json"), &manifest).unwrap();
                let manifest = serde_json::from_str(&manifest).unwrap();
                ((*path).to_string(), manifest)
            };
            projects.iter().map(write).collect()
        };
        let (projects, linked) = (on_disk(projects), on_disk(linked));
        let root = &projects[0].1;
        let recorded = crate::parse_lockfile(dir.path(), root).unwrap();
        let declared =
            crate::parse_lockfile_for_projects(dir.path(), root, &projects, &linked, &recorded)
                .unwrap()
                .unwrap();
        let none = OverrideMap::new();
        let projects = Projects {
            root: dir.path(),
            ..Projects::unlinked(&projects)
        };
        let refusal = match declared.check_declared(
            &recorded,
            projects,
            &linked,
            &none,
            &BTreeMap::new(),
            kind,
        ) {
            DriftStatus::Fresh => None,
            DriftStatus::Stale { reason } => Some(reason),
        };
        (recorded, declared, refusal)
    }

    fn refusal(kind: LockfileKind, lock: &str, projects: &[(&str, Value)]) -> Option<String> {
        read(kind, lock, projects, &[]).2
    }

    /// `host` ships `leaf` 7.8.6, and that copy is what loads, whatever an override says.
    /// Each format records it in its own way, and each check has to see it.
    #[test]
    fn an_override_does_not_reach_what_a_package_ships() {
        let npm = || {
            r#"{
              "name": "root", "lockfileVersion": 3, "requires": true,
              "packages": {
                "": { "name": "root", "dependencies": { "host": "^1.0.0" } },
                "node_modules/host": {
                  "version": "1.2.0", "integrity": "sha512-host==",
                  "bundleDependencies": ["leaf"], "dependencies": { "leaf": "^7.0.0" }
                },
                "node_modules/host/node_modules/leaf": { "version": "7.8.6", "inBundle": true }
              }
            }"#
            .to_string()
        };
        let bun = |meta: &str, value: &str| {
            format!(
                r#"{{
                  "lockfileVersion": 1,
                  "workspaces": {{ "": {{ "name": "root", "dependencies": {{ "host": "^1.0.0" }} }} }},
                  "overrides": {{ "leaf": "{value}" }},
                  "packages": {{
                    "host": ["host@1.2.0", "", {{ "dependencies": {{ "leaf": "^7.0.0" }} }}, "sha512-host=="],
                    "host/leaf": ["leaf@7.8.6", "", {meta}, "sha512-leaf=="],
                  }}
                }}"#
            )
        };
        let pnpm = |value: &str| {
            format!(
                "lockfileVersion: '9.0'\n\n\
                 settings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n\
                 overrides:\n  leaf: {value}\n\n\
                 importers:\n\n  .:\n    dependencies:\n      host:\n        \
                 specifier: ^1.0.0\n        version: 1.2.0\n\n\
                 packages:\n\n  host@1.2.0:\n    resolution: {{integrity: sha512-host==}}\n    \
                 bundledDependencies:\n      - leaf\n\n\
                 snapshots:\n\n  host@1.2.0: {{}}\n"
            )
        };
        const URL: &str = "https://acme.test/leaf.tgz";
        let refused = |kind: LockfileKind, lock: &str, field: &str, value: &str| {
            let root = json!({
                "name": "root", "dependencies": { "host": "^1.0.0" }, field: { "leaf": value },
            });
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(kind.filename()), lock).unwrap();
            let manifest: PackageJson = serde_json::from_value(root.clone()).unwrap();
            let graph = crate::parse_lockfile(dir.path(), &manifest).unwrap();
            let projects = [(".".to_string(), manifest)];
            let (none, catalogs) = Default::default();
            let projects = Projects::unlinked(&projects);
            let drift =
                graph.check_drift_workspace_for_kind(projects, &none, &[], &catalogs, true, kind);
            let drift = match drift {
                DriftStatus::Fresh => None,
                DriftStatus::Stale { reason } => Some(reason),
            };
            // pnpm goes by the text of what the projects declare alone.
            let declared = match kind {
                LockfileKind::Pnpm => None,
                kind => refusal(kind, lock, &[(".", root)]),
            };
            [drift, declared]
        };
        for value in [URL, "8.0.0"] {
            for field in ["overrides", "resolutions"] {
                for (kind, lock) in [
                    (LockfileKind::Npm, npm()),
                    (LockfileKind::Bun, bun(r#"{ "bundled": true }"#, value)),
                    (LockfileKind::Pnpm, pnpm(value)),
                ] {
                    let got = refused(kind, &lock, field, value);
                    assert_eq!(got, [None, None], "{kind:?}, {field}: {value}");
                }
            }
        }
        // Without the mark `leaf` is installed for `host`, and it still is where what `host`
        // ships needs it too.
        let installed = bun("{}", URL);
        let needed_twice = installed
            .replace(r#"{ "leaf": "^7.0.0" }"#, r#"{ "kit": "^1.0.0", "leaf": "^7.0.0" }"#)
            .replace(
                r#""host/leaf""#,
                r#""host/kit": ["kit@1.0.0", "", {
                  "peerDependencies": { "leaf": "^7.0.0" }, "optionalPeers": ["leaf"], "bundled": true
                }, "sha512-kit=="],
                "host/leaf""#,
            );
        for lock in [installed, needed_twice] {
            let got = refused(LockfileKind::Bun, &lock, "overrides", URL);
            let reason = format!("host: leaf comes from {URL}, lockfile has leaf@7.8.6");
            assert_eq!(got, [Some(reason.clone()), Some(reason)], "{lock}");
        }
    }

    /// Nub used to lock one version of a package for every project of a Bun workspace.
    #[test]
    fn a_version_no_range_ever_asked_for_is_refused() {
        let lock = BUN.replacen(r#""lib": "^1.0.0""#, r#""lib": "^2.0.0""#, 1);
        let root = json!({
            "name": "root",
            "workspaces": ["pkgs/*"],
            "dependencies": { "lib": "^2.0.0" },
            "devDependencies": { "tool": "^1.0.0" },
        });
        let one = json!({ "name": "one", "version": "1.0.0", "dependencies": { "lib": "^1.0.0" } });
        assert_eq!(
            refusal(LockfileKind::Bun, &lock, &[(".", root), ("pkgs/one", one)]).as_deref(),
            Some("lib: manifest says ^2.0.0, lockfile has lib@1.5.0")
        );
    }

    #[test]
    fn a_lockfile_is_refused_when_it_would_install_something_else() {
        let one = json!({ "name": "one", "version": "1.0.0", "dependencies": { "lib": "^1.0.0" } });
        let root = |deps: Value, dev: Value| {
            json!({
                "name": "root",
                "workspaces": ["pkgs/*"],
                "dependencies": deps,
                "devDependencies": dev,
            })
        };
        let lib = |range: &str| root(json!({ "lib": range }), json!({ "tool": "^1.0.0" }));
        let both = |reason: &'static str| [Some(reason); 2];
        for (edit, manifest, refused) in [
            ("nothing", lib("^1.0.0"), [None; 2]),
            ("a wider range", lib(">=1"), [None; 2]),
            ("the locked version", lib("1.5.0"), [None; 2]),
            (
                "another section",
                root(json!({ "lib": "^1.0.0", "tool": "^1.0.0" }), json!({})),
                [None; 2],
            ),
            (
                "a dependency of a dependency",
                root(
                    json!({ "lib": "^1.0.0", "deep": "^1.0.0" }),
                    json!({ "tool": "^1.0.0" }),
                ),
                [None; 2],
            ),
            (
                "a range the locked version is outside",
                lib("^2.0.0"),
                both("lib: manifest says ^2.0.0, lockfile has 1.5.0"),
            ),
            (
                "another package under the name",
                lib("npm:other@1"),
                both("lib: manifest says npm:other@1, lockfile has 1.5.0"),
            ),
            (
                "a new dependency",
                root(
                    json!({ "lib": "^1.0.0", "new": "^1.0.0" }),
                    json!({ "tool": "^1.0.0" }),
                ),
                both("manifest adds new@^1.0.0"),
            ),
            (
                "a dependency removed",
                root(json!({ "lib": "^1.0.0" }), json!({})),
                [None, Some("no project needs tool@1.2.0 any more")],
            ),
        ] {
            let projects = [(".", manifest), ("pkgs/one", one.clone())];
            let got = [(LockfileKind::Npm, NPM), (LockfileKind::Bun, BUN)]
                .map(|(kind, lock)| refusal(kind, lock, &projects));
            assert_eq!(got.each_ref().map(Option::as_deref), refused, "{edit}");
        }

        for (kind, lock) in [(LockfileKind::Npm, NPM), (LockfileKind::Bun, BUN)] {
            let gone = refusal(kind, lock, &[(".", lib("^1.0.0"))]);
            assert_eq!(gone, None, "a project gone, {kind:?}");
            let added = [
                (".", lib("^1.0.0")),
                ("pkgs/one", one.clone()),
                ("pkgs/two", json!({ "name": "two", "version": "1.0.0" })),
            ];
            assert_eq!(
                refusal(kind, lock, &added).as_deref(),
                Some("pkgs/two is in the workspace but not in the lockfile"),
                "{kind:?}"
            );
        }
    }

    /// npm compares a range with the locked version alone, a tag with nothing, and any
    /// other source with the one the package came from.
    #[test]
    fn an_npm_dependency_from_another_source_is_refused() {
        let registry = "https://registry.npmjs.org/lib/-/lib-1.5.0.tgz";
        let archive = "https://example.com/lib-1.5.0.tgz";
        let commit = "a".repeat(40);
        let git = format!("git+ssh://git@github.com/acme/lib.git#{commit}");
        let pinned = format!("acme/lib#{commit}");
        for (resolved, recorded, declared, refused) in [
            (registry, "^1.0.0", "latest", false),
            (registry, "^1.0.0", "1.5.O", false),
            (registry, "^1.0.0", "^1.5.O", true),
            (registry, "^1.0.0", registry, false),
            (registry, "^1.0.0", archive, true),
            (registry, "^1.0.0", "acme/lib", true),
            (registry, "^1.0.0", "github:acme/lib", true),
            (
                registry,
                "^1.0.0",
                "git+ssh://git@example.com/lib.git",
                true,
            ),
            (registry, "^1.0.0", "file:./lib", true),
            (registry, "^1.0.0", "./lib-1.5.0.tgz", true),
            (archive, archive, "^1.0.0", false),
            (archive, archive, "^2.0.0", true),
            (archive, archive, "latest", false),
            (archive, archive, "https://example.com/lib-1.6.0.tgz", true),
            (&git, "acme/lib#main", "^1.0.0", false),
            (&git, "acme/lib#main", "^2.0.0", true),
            (&git, "acme/lib#main", "latest", true),
            (&git, "acme/lib#main", "github:acme/lib#main", false),
            (&git, "acme/lib#main", &pinned, false),
            (&git, "acme/lib#main", "acme/lib#next", true),
            (&git, "acme/lib#main", "acme/other#main", true),
            (&git, &pinned, "acme/lib#main", true),
        ] {
            let lock = NPM.replacen("^1.0.0", recorded, 1).replace(
                "sha512-lib==\"",
                &format!("sha512-lib==\", \"resolved\": \"{resolved}\""),
            );
            let root = json!({
                "name": "root",
                "workspaces": ["pkgs/*"],
                "dependencies": { "lib": declared },
                "devDependencies": { "tool": "^1.0.0" },
            });
            let got = refusal(LockfileKind::Npm, &lock, &[(".", root)]);
            assert_eq!(got.is_some(), refused, "{recorded} to {declared}: {got:?}");
        }
    }

    /// It starts at the project that has it, and in an override at the root.
    #[test]
    fn a_path_in_an_npm_project_is_compared_from_where_it_starts() {
        let lock = json!({ "lockfileVersion": 3, "packages": {
            "": { "workspaces": ["pkgs/one"], "dependencies": { "lib": "file:gone" } },
            "libs/lib": { "version": "1.0.0" },
            "node_modules/lib": { "resolved": "libs/lib", "link": true },
            "node_modules/one": { "resolved": "pkgs/one", "link": true },
            "pkgs/one": { "version": "1.0.0", "dependencies": { "lib": "file:gone" } },
        } });
        let lock = lock.to_string();
        for (in_root, in_member, overridden, refused) in [
            ("file:libs/lib", "file:../../libs/lib", None, false),
            ("file:{root}/libs/lib", "{root}/libs/lib", None, false),
            ("{root}/pkgs/../libs/lib", "*", None, false),
            ("file:{root}/libs/other", "*", None, true),
            ("*", "file:{root}/libs/other", None, true),
            ("*", "file:libs/lib", None, true),
            ("^1.0.0", "^1.0.0", Some("file:libs/lib"), false),
            ("^1.0.0", "^1.0.0", Some("file:{root}/libs/lib"), false),
            ("^1.0.0", "^1.0.0", Some("file:../../libs/lib"), true),
            ("^1.0.0", "^1.0.0", Some("file:{root}/libs/other"), true),
        ] {
            let overrides: BTreeMap<_, _> = overridden.map(|it| ("lib", it)).into_iter().collect();
            let root = json!({
                "workspaces": ["pkgs/one"],
                "dependencies": { "lib": in_root },
                "overrides": overrides,
            });
            let one =
                json!({ "name": "one", "version": "1.0.0", "dependencies": { "lib": in_member } });
            let got = refusal(LockfileKind::Npm, &lock, &[(".", root), ("pkgs/one", one)]);
            let case = format!("{in_root}, {in_member}, {overridden:?}");
            assert_eq!(got.is_some(), refused, "{case}: {got:?}");
        }
    }

    /// Bun compares the source as well, whatever the version. A spec that names the
    /// locked commit is the one change that needs no look at the repository.
    #[test]
    fn a_bun_dependency_from_another_source_is_refused() {
        let commit = "a".repeat(40);
        let registry =
            r#"["lib@1.5.0", "", { "dependencies": { "deep": "^1.0.0" } }, "sha512-lib=="]"#;
        let git = format!(
            r#"["lib@git+ssh://git@github.com/acme/lib.git#{commit}", {{ "dependencies": {{ "deep": "^1.0.0" }} }}, "{commit}"]"#
        );
        let folder = r#"["lib@file:lib", { "dependencies": { "deep": "^1.0.0" } }]"#;
        let pinned = format!("acme/lib#{commit}");
        for (entry, recorded, declared, refused) in [
            (registry, "^1.0.0", "latest", true),
            (registry, "^1.0.0", "acme/lib", true),
            (
                registry,
                "^1.0.0",
                "https://example.com/lib-1.5.0.tgz",
                true,
            ),
            (&git, "acme/lib#main", "^1.0.0", true),
            (&git, "acme/lib#main", "*", true),
            (&git, "acme/lib#main", &pinned, false),
            (&git, "acme/lib#main", "acme/lib#next", true),
            (&git, &pinned, "acme/lib#main", true),
            (folder, "file:./lib", "*", true),
            (folder, "file:./lib", "file:lib", false),
        ] {
            let lock = BUN.replacen("^1.0.0", recorded, 1);
            let lock = lock.replace(registry, entry);
            let root = json!({
                "name": "root",
                "workspaces": ["pkgs/*"],
                "dependencies": { "lib": declared },
                "devDependencies": { "tool": "^1.0.0" },
            });
            let got = refusal(LockfileKind::Bun, &lock, &[(".", root)]);
            assert_eq!(got.is_some(), refused, "{recorded} to {declared}: {got:?}");
        }
    }

    /// An install that accepts the lockfile goes on with the second reading.
    #[test]
    fn a_lockfile_reads_the_same_for_the_projects_it_was_written_for() {
        let peer = r#""peerDependencies": { "deep": "^1.0.0" }"#;
        let recorded = r#""devDependencies": { "tool": "^1.0.0" }"#;
        let root = json!({
            "name": "root",
            "workspaces": ["pkgs/*"],
            "dependencies": { "lib": "^1.0.0" },
            "devDependencies": { "tool": "^1.0.0" },
            "peerDependencies": { "deep": "^1.0.0" },
        });
        let one = json!({ "name": "one", "version": "1.0.0", "dependencies": { "lib": "^1.0.0" } });
        for (kind, lock) in [(LockfileKind::Npm, NPM), (LockfileKind::Bun, BUN)] {
            let lock = lock.replace(recorded, &format!("{recorded}, {peer}"));
            let projects = [(".", root.clone()), ("pkgs/one", one.clone())];
            let (recorded, declared, _) = read(kind, &lock, &projects, &[]);
            assert!(recorded.importers["."].iter().any(|dep| dep.name == "deep"));
            assert_eq!(format!("{declared:#?}"), format!("{recorded:#?}"));
        }
    }

    /// npm installs none of what a directory it links to bundles, and its lockfile
    /// (npm 11.19.0) has no package for it.
    #[test]
    fn what_a_linked_directory_bundles_is_no_new_dependency() {
        let lock = include_str!("../tests/fixtures/npm-native-filedir-bundle.json");
        let root = json!({ "name": "app", "devDependencies": { "dep": "file:./dep" } });
        for (bundled, refused) in [
            (json!(["alpha"]), None),
            (json!([]), Some("dep: manifest adds alpha@1.0.0")),
        ] {
            let dep = json!({
                "name": "dep",
                "version": "1.0.0",
                "dependencies": { "alpha": "1.0.0" },
                "bundleDependencies": bundled,
            });
            let projects = [(".", root.clone())];
            let (_, _, got) = read(LockfileKind::Npm, lock, &projects, &[("dep", dep)]);
            assert_eq!(got.as_deref(), refused);
        }
    }

    /// npm and Bun remove a dependency that only an optional peer still names. A
    /// package that nothing but the peer led to stays.
    #[test]
    fn an_optional_peer_keeps_no_dependency_that_was_removed() {
        let npm = NPM
            .replace(
                r#""dependencies": { "deep": "^1.0.0" }"#,
                r#""dependencies": { "deep": "^1.0.0" },
      "peerDependencies": { "lone": "*", "tool": "*" },
      "peerDependenciesMeta": { "lone": { "optional": true }, "tool": { "optional": true } }"#,
            )
            .replace(
                r#""node_modules/one""#,
                r#""node_modules/lone": { "version": "1.0.0", "integrity": "sha512-lone==" },
    "node_modules/one""#,
            );
        let bun = BUN
            .replace(
                r#"{ "dependencies": { "deep": "^1.0.0" } }"#,
                r#"{ "dependencies": { "deep": "^1.0.0" }, "peerDependencies": { "lone": "*", "tool": "*" }, "optionalPeers": ["lone", "tool"] }"#,
            )
            .replace(
                r#""one": ["one@"#,
                r#""lone": ["lone@1.0.0", "", {}, "sha512-lone=="],
    "one": ["one@"#,
            );
        let removed = "no project needs tool@1.2.0 any more";
        for (kind, lock, refused) in [
            (LockfileKind::Npm, npm, None),
            (LockfileKind::Bun, bun, Some(removed)),
        ] {
            let root = |tool: Value| {
                json!({
                    "name": "root",
                    "workspaces": ["pkgs/*"],
                    "dependencies": { "lib": ">=1.0.0" },
                    "devDependencies": tool,
                })
            };
            let installed = |tool: Value| {
                let (_, mut declared, refusal) = read(kind, &lock, &[(".", root(tool))], &[]);
                declared.retain_reached();
                let names = declared.packages.into_values().map(|package| package.name);
                (names.collect::<Vec<_>>(), refusal)
            };
            let (kept, refusal) = installed(json!({ "tool": "^1.0.0" }));
            assert_eq!(kept, ["deep", "lib", "lone", "tool"], "{kind:?}");
            assert_eq!(refusal, None, "{kind:?}");
            let (left, refusal) = installed(json!({}));
            assert_eq!(left, ["deep", "lib", "lone"], "{kind:?}");
            assert_eq!(refusal.as_deref(), refused, "{kind:?}");
        }
    }

    /// Bun leaves an optional dependency it could not resolve out of the packages.
    /// Once a project requires it, the install would go without it.
    #[test]
    fn a_recorded_optional_dependency_with_no_package_is_no_change() {
        let lock = BUN.replace(
            r#""devDependencies""#,
            r#""optionalDependencies": { "absent": "^1.0.0" }, "devDependencies""#,
        );
        for (section, range, refused) in [
            ("optionalDependencies", "^1.0.0", None),
            (
                "optionalDependencies",
                "^2.0.0",
                Some("manifest adds absent@^2.0.0"),
            ),
            (
                "dependencies",
                "^1.0.0",
                Some("manifest adds absent@^1.0.0"),
            ),
        ] {
            let mut root = json!({
                "name": "root",
                "workspaces": ["pkgs/*"],
                "dependencies": { "lib": "^1.0.0" },
                "optionalDependencies": {},
                "devDependencies": { "tool": "^1.0.0" },
            });
            root[section]["absent"] = range.into();
            let got = refusal(LockfileKind::Bun, &lock, &[(".", root)]);
            assert_eq!(got.as_deref(), refused, "{section} {range}");
        }
    }
}
