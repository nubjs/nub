//! What a lockfile copies from the `package.json` of each project beside the
//! dependencies to install: its name, version, license, commands, a declaration that
//! another section replaces.
//!
//! Each format has one function that says what it copies. Its writer writes that and the
//! check here compares with it, so no project is stale after a write.

use crate::io::{ParseOptions, atomic_write_lockfile, parse_one, read_lockfile};
use crate::{DirectDep, DriftStatus, Error, LockfileGraph, LockfileKind, NpmNode, Projects};
use aube_manifest::PackageJson;
use aube_util::pkg::{
    NpmSpec, PlainRanges, parse_npm_spec, range_binds_member, workspace_alias_target,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A field a lockfile copies that says something else in `package.json` now.
pub(crate) struct ChangedField<'a> {
    pub importer: &'a str,
    pub field: &'static str,
    pub recorded: Option<&'a Value>,
    pub now: Option<Value>,
}

/// The fields that no install goes by. It reads the `package.json` for those it needs.
const INSTALLS_NOTHING: [&str; 12] = [
    "workspaces",
    "acceptDependencies",
    "bin",
    "binDir",
    "engines",
    "os",
    "cpu",
    "libc",
    "license",
    "funding",
    "deprecated",
    "hasInstallScript",
];

/// The new text of a lockfile whose packages all stand.
pub struct EditedLockfile {
    path: PathBuf,
    kind: LockfileKind,
    text: String,
}

impl EditedLockfile {
    pub fn write(&self) -> Result<(), Error> {
        atomic_write_lockfile(&self.path, self.text.as_bytes(), self.kind)
    }
}

impl LockfileGraph {
    /// The project of `manifests` that the lockfile has nothing of. One that declares
    /// nothing passes [`Self::check_drift`], as there is nothing to install for it, but
    /// every package manager lists it too, and npm and Bun refuse a lockfile that
    /// doesn't.
    pub fn unlisted_project<'a>(&self, manifests: &'a [(String, PackageJson)]) -> Option<&'a str> {
        let mut projects = manifests.iter().map(|(importer, _)| importer.as_str());
        projects.find(|importer| !self.importers.contains_key(*importer))
    }

    /// Whether `dep` is npm's link of the workspace's root in the root, which nobody declares.
    pub(crate) fn is_link_npm_adds_to_root(&self, dep: &DirectDep) -> bool {
        dep.specifier.is_none() && self.link_importer(dep) == Some(".")
    }

    /// Whether npm's lockfile has the link to the workspace's `root` that npm makes where
    /// `workspaces` lists the root. `npm ci` refuses one without it, as up to Nub 0.11.9
    /// wrote it, and npm drops the link of a root that is no longer listed.
    pub fn check_root_link(&self, root: &PackageJson) -> DriftStatus {
        let is_listed = root.workspaces.as_ref().is_some_and(|it| it.lists_root());
        let is_linked = |name: &String| {
            let at_root = self.npm_tree.get(&format!("node_modules/{name}"));
            matches!(at_root, Some(NpmNode::Link(_)))
        };
        let mut rows = self.importers.get(".").into_iter().flatten();
        let reason = if is_listed && root.name.as_ref().is_some_and(|name| !is_linked(name)) {
            "the root is in the workspace but not in the lockfile"
        } else if !is_listed && rows.any(|dep| self.is_link_npm_adds_to_root(dep)) {
            "the root is in the lockfile but not in the workspace"
        } else {
            return DriftStatus::Fresh;
        };
        DriftStatus::Stale {
            reason: reason.to_string(),
        }
    }

    /// What makes the package manager that writes a `kind` lockfile refuse this one under
    /// `--frozen-lockfile`, of all that [`Self::check_drift`] can't see: a workspace
    /// project it lacks, or that it has under another name. [`Self::check_project_links`]
    /// has the versions.
    ///
    /// Nub installs a lockfile that has too much without that part. Bun refuses one with a
    /// project that left the workspace, and pnpm since 11.28 and 12.8 one with a project
    /// whose folder has lost its `package.json`.
    pub fn check_frozen_projects(&self, kind: LockfileKind, projects: Projects<'_>) -> DriftStatus {
        let stale = |reason| DriftStatus::Stale { reason };
        let lists_all = kind.is_npm() || kind == LockfileKind::Bun;
        // pnpm wants the ones that declare something, and `check_drift` sees most of that.
        let before_pnpm_12 =
            kind == LockfileKind::Pnpm && !aube_util::engine_context().pnpm_reaches((12, 0, 0));
        let is_wanted = |manifest: &PackageJson| {
            let has_peers =
                self.settings.auto_install_peers && !manifest.peer_dependencies.is_empty();
            lists_all || before_pnpm_12 && (has_peers || manifest.publish_directory().is_some())
        };
        // `npm ci` compares the version at each place, so a package can stand for the link to
        // a project that is listed.
        let has_package = |importer: &str, manifest: &PackageJson| {
            let place = format!("node_modules/{}", manifest.name.as_ref()?);
            let NpmNode::Package(key) = self.npm_tree.get(&place)? else {
                return None;
            };
            let recorded = self.recorded_projects.get(importer)?.get("version")?;
            Some(recorded.as_str()? == self.packages.get(key)?.version)
        };
        let members = projects.manifests.iter().filter(|(path, _)| path != ".");
        let unlisted = members.clone().find(|(importer, manifest)| {
            !self.importers.contains_key(importer)
                && is_wanted(manifest)
                && has_package(importer, manifest) != Some(true)
        });
        if let Some((importer, _)) = unlisted {
            let reason = format!("{importer} is in the workspace but not in the lockfile");
            return stale(reason);
        }
        if !lists_all {
            return DriftStatus::Fresh;
        }
        for change in self.changed_fields(kind, projects) {
            let ChangedField { importer, .. } = change;
            let member = members.clone().find(|(path, _)| path == importer);
            let Some(name) = member.and_then(|(_, manifest)| manifest.name.as_deref()) else {
                continue;
            };
            let link = self.npm_tree.get(&format!("node_modules/{name}"));
            let is_linked = matches!(link, Some(NpmNode::Link(dir)) if dir == importer);
            if change.field == "name" && !is_linked {
                return stale(format!(
                    "{importer} is named {name}, which the lockfile doesn't have"
                ));
            }
        }
        DriftStatus::Fresh
    }

    /// Whether this is a `bun.lock` that Bun left `project` out of. Bun before 1.4.4 does that
    /// where the root has the registry's package of its name, in a range that the project
    /// doesn't meet. It installs nothing for the project then, and a frozen install compares
    /// nothing of it.
    pub fn bun_leaves_out(&self, (importer, manifest): &(String, PackageJson)) -> bool {
        let version = manifest.version.as_deref().unwrap_or("0.0.0");
        let is_too_old_or_new =
            |range: &str| aube_semver::parse_range(range).is_ok() && !binds(range, version);
        let mut rows = self.importers.get(".").into_iter().flatten();
        self.bun_lockfile_version.is_some()
            && !self.importers.contains_key(importer)
            && rows.any(|row| {
                let asked = row.specifier.as_deref();
                asked.is_some_and(|range| {
                    let (package, range) = asked_package(&row.name, range);
                    manifest.name.as_deref() == Some(package) && is_too_old_or_new(range)
                })
            })
    }

    /// Compare what a `kind` lockfile copies from the `package.json` of each project
    /// with the file now.
    ///
    /// [`Self::check_drift`] doesn't see any of it, and most of it installs nothing, so
    /// it is for an install that may write the lockfile, and for the write itself. A
    /// `frozen` install only compares what pnpm's does.
    pub fn check_projects_drift(
        &self,
        kind: LockfileKind,
        projects: Projects<'_>,
        frozen: bool,
    ) -> DriftStatus {
        if kind.records_peer_contexts() {
            return self.check_project_fields_drift(projects.manifests, kind, frozen);
        }
        if frozen {
            return DriftStatus::Fresh;
        }
        match self.changed_fields(kind, projects).first() {
            Some(ChangedField {
                importer, field, ..
            }) => DriftStatus::Stale {
                reason: format!("{importer}: its {field} changed"),
            },
            None => DriftStatus::Fresh,
        }
    }

    fn changed_fields<'a>(
        &'a self,
        kind: LockfileKind,
        projects: Projects<'a>,
    ) -> Vec<ChangedField<'a>> {
        match kind {
            LockfileKind::Bun => crate::bun::changed_fields(self, projects.manifests),
            LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
                let listed = projects.manifests.iter();
                let listed: BTreeMap<_, _> = listed.map(|(path, own)| (path, own)).collect();
                let mut changed = Vec::new();
                // npm has an entry for each folder a project links to as well.
                for (importer, recorded) in &self.recorded_projects {
                    let read;
                    let manifest = match listed.get(importer) {
                        Some(manifest) => *manifest,
                        None => {
                            let path = projects.root.join(importer).join("package.json");
                            // A submodule that isn't checked out: nothing better is
                            // known of it.
                            let Some(manifest) = (projects.read)(&path) else {
                                continue;
                            };
                            read = manifest;
                            &read
                        }
                    };
                    changed.extend(crate::npm::changed_fields(importer, manifest, recorded));
                }
                changed
            }
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry => Vec::new(),
        }
    }

    /// The `kind` lockfile in `dir` that this graph was read from, with the projects as
    /// they are now, if what changed about them installs nothing.
    ///
    /// It keeps the rest of the file as it is, where a new resolve moves packages that
    /// have nothing to do with a new version, and fails where it may not read one, such
    /// as a Git repository below a dependency.
    pub fn with_projects_now(
        &self,
        dir: &Path,
        kind: LockfileKind,
        manifest: &PackageJson,
        projects: Projects<'_>,
        plain_ranges: PlainRanges,
    ) -> Option<EditedLockfile> {
        let changed = self.changed_fields(kind, projects);
        let stands = |it: &ChangedField<'_>| self.stands(projects, it, plain_ranges);
        if changed.is_empty() || !changed.iter().all(stands) {
            return None;
        }
        let path = dir.join(kind.filename());
        let text = read_lockfile(&path).ok()?;
        let text = match kind {
            LockfileKind::Bun => crate::bun::with_fields(text, &changed)?,
            _ => crate::npm::with_fields(&path, &text, &changed)?,
        };
        let read = parse_one(&path, text.clone(), kind, manifest, ParseOptions::default()).ok()?;
        let right = read.check_projects_drift(kind, projects, false) == DriftStatus::Fresh;
        right.then_some(EditedLockfile { path, kind, text })
    }

    /// Whether every package stays what it is after `change`. A version, and the root's
    /// name, matters to a range that can link the project. Most roots are published, and
    /// what a range on one of those got from the registry stays.
    fn stands(
        &self,
        projects: Projects<'_>,
        change: &ChangedField<'_>,
        plain_ranges: PlainRanges,
    ) -> bool {
        let text = |value: Option<&'_ Value>| Some(value?.as_str()?.to_string());
        let (recorded, now) = (text(change.recorded), text(change.now.as_ref()));
        let is_root = change.importer == ".";
        // `None` is a range that isn't known.
        let can_link = |range: &Option<&str>| {
            plain_ranges.link(is_root) || range.is_none_or(|it| it.starts_with("workspace:"))
        };
        match change.field {
            "name" if is_root => {
                let mut names = [recorded, now].into_iter().flatten();
                names.all(|name| !self.ranges_for(projects, &name).any(|it| can_link(&it)))
            }
            "version" => {
                let mut manifests = projects.manifests.iter();
                let listed = manifests.find(|(importer, _)| importer == change.importer);
                let folder = || {
                    let name = self.recorded_projects.get(change.importer)?.get("name")?;
                    name.as_str()
                };
                let name = match listed {
                    Some((_, manifest)) => manifest.name.as_deref(),
                    None => folder(),
                };
                // As the resolver has a project without one.
                let version = |it: Option<String>| it.unwrap_or_else(|| "0.0.0".to_string());
                let (recorded, now) = (version(recorded), version(now));
                let ranges = name.into_iter();
                let ranges = ranges.flat_map(|it| self.ranges_for(projects, it));
                ranges.filter(can_link).all(|range| {
                    range.is_some_and(|range| binds(range, &recorded) == binds(range, &now))
                })
            }
            field => INSTALLS_NOTHING.contains(&field),
        }
    }

    /// Each range that a project or a package has for a dependency on `name`, `None` for
    /// one that isn't known.
    fn ranges_for<'a>(
        &'a self,
        projects: Projects<'a>,
        name: &'a str,
    ) -> impl Iterator<Item = Option<&'a str>> {
        let sections = projects.manifests.iter().flat_map(|(_, it)| {
            [
                &it.dependencies,
                &it.dev_dependencies,
                &it.optional_dependencies,
                &it.peer_dependencies,
            ]
        });
        let of_projects = sections.flatten().filter_map(move |(key, range)| {
            let aliased = workspace_alias_target(range) == Some(name);
            (key == name || aliased).then(|| (!aliased).then_some(range.as_str()))
        });
        let of_packages = self.packages.values().filter_map(move |package| {
            let mut edges = [&package.dependencies, &package.optional_dependencies].into_iter();
            let declared = [&package.declared_dependencies, &package.peer_dependencies];
            let range = declared.iter().find_map(|ranges| ranges.get(name));
            (range.is_some() || edges.any(|it| it.contains_key(name)))
                .then(|| range.map(String::as_str))
        });
        of_projects.chain(of_packages)
    }
}

/// What a message calls the project at `importer`.
pub fn project_label(importer: &str) -> &str {
    match importer {
        "." => "the root project",
        importer => importer,
    }
}

/// The package of the registry that `key: range` asks for, and in which range.
fn asked_package<'a>(key: &'a str, range: &'a str) -> (&'a str, &'a str) {
    match parse_npm_spec(range) {
        Some(NpmSpec::Alias { name, range }) => (name, range.unwrap_or("*")),
        Some(NpmSpec::Range(range)) => (key, range),
        None => (key, range),
    }
}

/// Whether `range` links a project at `version`.
fn binds(range: &str, version: &str) -> bool {
    let (range, workspace) = match range.strip_prefix("workspace:") {
        Some(range) => (range, true),
        None => (range, false),
    };
    range_binds_member(range, workspace, |range| {
        let range = aube_semver::parse_range(range).ok()?;
        let version = node_semver::Version::parse(version).ok();
        Some(version.is_some_and(|version| range.satisfies_node(&version)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Both have what Nub's own writer would not: npm's older format, a second copy of
    // `leaf`, and a field that a later version may add. `leaf` needs a published version of
    // the root, and the project `two`.
    const NPM: &str = r#"{
  "name": "app",
  "version": "1.0.0",
  "lockfileVersion": 2,
  "requires": true,
  "packages": {
    "": {
      "name": "app",
      "version": "1.0.0",
      "license": "MIT",
      "workspaces": [
        "packages/*"
      ]
    },
    "node_modules/app": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/app/-/app-1.0.0.tgz"
    },
    "node_modules/leaf": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/leaf/-/leaf-1.0.0.tgz",
      "later": "kept",
      "dependencies": {
        "app": "1",
        "two": "1"
      }
    },
    "node_modules/one": {
      "resolved": "packages/one",
      "link": true
    },
    "node_modules/two": {
      "resolved": "packages/two",
      "link": true
    },
    "packages/one": {
      "version": "1.0.0",
      "later": "kept",
      "dependencies": {
        "leaf": "^1.0.0"
      }
    },
    "packages/one/node_modules/leaf": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/leaf/-/leaf-1.0.0.tgz",
      "dependencies": {
        "app": "1",
        "two": "1"
      }
    },
    "packages/two": {
      "version": "1.0.0",
      "dependencies": {
        "one": "^1.0.0"
      }
    }
  },
  "dependencies": {
    "leaf": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/leaf/-/leaf-1.0.0.tgz"
    }
  }
}
"#;
    const BUN: &str = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "app",
    },
    "packages/one": {
      "name": "one",
      "version": "1.0.0",
      "dependencies": {
        "leaf": "^1.0.0",
      },
      "later": "kept",
    },
    "packages/two": {
      "name": "two",
      "version": "1.0.0",
      "dependencies": {
        "one": "^1.0.0",
      },
    },
  },
  "packages": {
    "app": ["app@1.0.0", "", {}, ""],

    "leaf": ["leaf@1.0.0", "", { "dependencies": { "app": "1", "two": "1" } }, ""],

    "one": ["one@workspace:packages/one"],

    "two": ["two@workspace:packages/two"],

    "one/leaf": ["leaf@1.0.0", "", { "dependencies": { "app": "1", "two": "1" } }, ""],
  }
}
"#;

    /// The lockfile once `fields` are in the `package.json` of the project at `path`, if
    /// that takes no resolve.
    fn edited(kind: LockfileKind, path: &str, fields: &Value) -> Option<String> {
        edited_linking(kind, path, fields, PlainRanges::Members)
    }

    fn edited_linking(
        kind: LockfileKind,
        path: &str,
        fields: &Value,
        plain_ranges: PlainRanges,
    ) -> Option<String> {
        let dir = tempfile::TempDir::new().unwrap();
        let mut packages = BTreeMap::from([
            (
                ".",
                json!({ "name": "app", "version": "1.0.0", "license": "MIT",
                    "workspaces": ["packages/*"] }),
            ),
            (
                "packages/one",
                json!({ "name": "one", "version": "1.0.0", "dependencies": { "leaf": "^1.0.0" } }),
            ),
            (
                "packages/two",
                json!({ "name": "two", "version": "1.0.0", "dependencies": { "one": "^1.0.0" } }),
            ),
        ]);
        let package = packages.get_mut(path).unwrap().as_object_mut().unwrap();
        package.extend(fields.as_object().unwrap().clone());
        package.retain(|_, value| !value.is_null());
        for (path, package) in &packages {
            let dir = dir.path().join(path);
            std::fs::create_dir_all(&dir).unwrap();
            let text = serde_json::to_string_pretty(package).unwrap();
            std::fs::write(dir.join("package.json"), text).unwrap();
        }
        let manifests: Vec<(String, PackageJson)> = packages
            .into_iter()
            .map(|(path, package)| (path.to_string(), serde_json::from_value(package).unwrap()))
            .collect();
        let lockfile = dir.path().join(kind.filename());
        let text = if kind == LockfileKind::Bun { BUN } else { NPM };
        std::fs::write(&lockfile, text).unwrap();
        let root = &manifests[0].1;
        let graph = crate::parse_lockfile(dir.path(), root).unwrap();
        let projects = Projects::unlinked(&manifests);
        let edited = graph.with_projects_now(dir.path(), kind, root, projects, plain_ranges)?;
        edited.write().unwrap();
        Some(std::fs::read_to_string(lockfile).unwrap())
    }

    #[test]
    fn a_field_that_installs_nothing_is_all_that_changes_in_the_file() {
        use LockfileKind::{Bun, Npm};
        let one = "\"packages/one\": {\n      \"version\": \"1.0.0\",\n";
        let leaf = "\"dependencies\": {\n        \"leaf\": \"^1.0.0\"\n      }";
        let bun_one = "\"name\": \"one\",\n      \"version\": \"1.0.0\",\n";
        let version = "\"version\": \"1.0.0\",\n";
        for (kind, path, fields, from, to) in [
            (
                Npm,
                "packages/one",
                json!({ "version": "1.1.0" }),
                one.to_string(),
                one.replace("1.0.0", "1.1.0"),
            ),
            // npm has an object after everything else, and `dependencies` first of those.
            (
                Npm,
                "packages/one",
                json!({ "license": "MIT", "bin": "./cli.js" }),
                format!("{one}      \"later\": \"kept\",\n      {leaf}\n"),
                format!(
                    "{one}      \"later\": \"kept\",\n      \"license\": \"MIT\",\n      \
                     {leaf},\n      \"bin\": {{\n        \"one\": \"cli.js\"\n      }}\n"
                ),
            ),
            (
                Npm,
                ".",
                json!({ "license": null }),
                "      \"license\": \"MIT\",\n".to_string(),
                String::new(),
            ),
            (
                Bun,
                "packages/one",
                json!({ "version": "1.1.0" }),
                bun_one.to_string(),
                bun_one.replace("1.0.0", "1.1.0"),
            ),
            (
                Bun,
                "packages/two",
                json!({ "bin": { "tool": "./cli.js" } }),
                format!("\"name\": \"two\",\n      {version}"),
                format!(
                    "\"name\": \"two\",\n      {version}      \"bin\": {{\n        \
                     \"tool\": \"./cli.js\",\n      }},\n"
                ),
            ),
            (
                Bun,
                "packages/two",
                json!({ "directories": { "bin": "commands" } }),
                format!("\"name\": \"two\",\n      {version}"),
                format!("\"name\": \"two\",\n      {version}      \"binDir\": \"commands\",\n"),
            ),
        ] {
            let text = if kind == Bun { BUN } else { NPM };
            assert_eq!(text.matches(&from).count(), 1, "{from}");
            let edited = edited(kind, path, &fields).unwrap_or_default();
            assert_eq!(edited, text.replace(&from, &to), "{kind:?} {path} {fields}");
        }
        // npm has the root's at the top of the file too. The published one stays.
        for (field, from, to) in [("version", "1.0.0", "2.0.0"), ("name", "app", "main")] {
            let line = |value: &str| format!("\"{field}\": \"{value}\",\n");
            let text = NPM.replacen(&line(from), &line(to), 2);
            let fields = json!({ field: to });
            assert_eq!(edited(Npm, ".", &fields), Some(text), "{fields}");
            let linked = edited_linking(Npm, ".", &fields, PlainRanges::Projects);
            assert_eq!(linked, None, "{fields}");
        }
    }

    /// npm no longer keeps the root's name and version up to date there.
    #[test]
    fn the_top_of_an_npm_lockfile_of_version_4_stays() {
        let text = |version: &str| {
            json!({
                "name": "app", "version": "1.0.0", "lockfileVersion": 4,
                "packages": { "": { "name": "app", "version": version } },
            })
        };
        let change = ChangedField {
            importer: ".",
            field: "version",
            recorded: None,
            now: Some(json!("2.0.0")),
        };
        let path = Path::new("package-lock.json");
        let edited = crate::npm::with_fields(path, &text("1.0.0").to_string(), &[change]);
        let edited: Value = serde_json::from_str(&edited.unwrap()).unwrap();
        assert_eq!(edited, text("2.0.0"));
    }

    #[test]
    fn a_field_that_can_change_a_package_takes_a_resolve() {
        for kind in [LockfileKind::Npm, LockfileKind::Bun] {
            for (path, fields) in [
                // Out of the range that `two` has for it.
                ("packages/one", json!({ "version": "2.0.0" })),
                // Out of the one that `leaf` has.
                ("packages/two", json!({ "version": "2.0.0" })),
                ("packages/one", json!({ "name": "uno" })),
                (
                    "packages/one",
                    json!({ "peerDependencies": { "leaf": "*" } }),
                ),
            ] {
                assert_eq!(edited(kind, path, &fields), None, "{kind:?} {fields}");
            }
        }
    }
}
