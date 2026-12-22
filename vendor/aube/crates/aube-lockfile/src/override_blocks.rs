//! Where npm's nested overrides reach into a workspace.
use crate::{LocalSource, LockfileGraph};
use aube_manifest::PackageJson;
use aube_util::overrides::{Above, Blocks, OverrideRule, OverrideSelection};
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{WorkspaceSpec, parse_workspace_spec, split_name_spec};
use std::collections::{BTreeMap, BTreeSet, HashSet};

impl LockfileGraph {
    /// What the lockfile holds below a package or project called `name`, itself
    /// included, as `name@version`. `members` are the workspace's names and
    /// importer paths. An importer that is no longer a member may have had any
    /// name, and counts as this one.
    pub fn held_below(&self, name: &str, members: &BTreeMap<String, String>) -> HashSet<String> {
        let named = self.packages.iter().filter(|(_, pkg)| pkg.name == name);
        let named: Vec<&str> = named.map(|(dep_path, _)| dep_path.as_str()).collect();
        let paths: BTreeSet<&String> = members.values().collect();
        let gone = self.importers.keys().filter(|path| !paths.contains(path));
        let mut projects: BTreeSet<&str> = gone
            .map(String::as_str)
            .filter(|path| *path != ".")
            .chain(members.get(name).map(String::as_str))
            .collect();
        loop {
            let direct = projects.iter().filter_map(|path| self.importers.get(*path));
            let direct = direct.flatten().map(|dep| dep.dep_path.as_str());
            let below = self.transitive_closure(named.iter().copied().chain(direct));
            let known = projects.len();
            // A link is to a directory, whatever name the dependency goes by.
            let member = |dep_path: &String| {
                let package = self.packages.get(dep_path);
                match package.and_then(|package| package.local_source.as_ref()) {
                    Some(link @ LocalSource::Link(_)) => paths.get(&link.path_posix()).copied(),
                    _ => members.get(split_name_spec(dep_path).0),
                }
            };
            projects.extend(below.iter().filter_map(member).map(String::as_str));
            if projects.len() == known {
                return below
                    .iter()
                    .map(|dep_path| without_peers(dep_path).to_string())
                    .collect();
            }
        }
    }
}

/// `dep_path` less its peer suffix, which no override goes by.
pub fn without_peers(dep_path: &str) -> &str {
    dep_path.split('(').next().unwrap_or(dep_path)
}

/// The nested overrides in force in each project of `manifests`, by importer
/// path. Every member is a dependency of the workspace, and may be one of other
/// members, whose own then reach it. A directory of `linked` is no member, and
/// only a link to it reaches it. The root project is no one's.
pub fn project_blocks(
    rules: &[OverrideRule],
    selection: OverrideSelection,
    manifests: &[(String, PackageJson)],
    linked: &[(String, PackageJson)],
) -> BTreeMap<String, Blocks> {
    if rules.iter().all(|rule| rule.block.is_empty()) {
        return BTreeMap::new();
    }
    let members: BTreeMap<&str, (&str, &PackageJson)> = manifests
        .iter()
        .filter(|(path, _)| path != ".")
        .filter_map(|(path, manifest)| Some((manifest.name.as_deref()?, (path.as_str(), manifest))))
        .collect();
    let projects: BTreeMap<&str, &PackageJson> = manifests
        .iter()
        .chain(linked)
        .map(|(path, manifest)| (path.as_str(), manifest))
        .collect();
    let mut blocks: BTreeMap<String, Blocks> = members
        .iter()
        .map(|(name, (path, manifest))| {
            let version = manifest.version.as_deref().unwrap_or_default();
            let outside = Above {
                parents: &[],
                blocks: &Blocks::default(),
            };
            let (_, entered) = selection.enter(rules, name, version, version, outside);
            (path.to_string(), entered)
        })
        .collect();
    let mut changed: Vec<&str> = projects.keys().copied().collect();
    while let Some(project) = changed.pop() {
        let above = blocks.get(project).cloned().unwrap_or_default();
        let manifest = projects[project];
        for (name, declared) in manifest
            .dependencies
            .iter()
            .chain(&manifest.dev_dependencies)
            .chain(&manifest.optional_dependencies)
        {
            let target = match (directory(project, declared), parse_workspace_spec(declared)) {
                (Some(dir), _) => projects
                    .get_key_value(dir.as_str())
                    .map(|(path, manifest)| (*path, *manifest)),
                (None, Some(WorkspaceSpec::Alias { name, .. })) => members.get(name).copied(),
                _ => members.get(name.as_str()).copied(),
            };
            let Some((path, target)) = target.filter(|(path, _)| *path != ".") else {
                continue;
            };
            let above = Above {
                parents: &[],
                blocks: &above,
            };
            // `workspace:*` and a path say nothing to match a key's range by.
            let declared = range_of(declared);
            let version = target.version.as_deref().unwrap_or(declared);
            let range = aube_semver::parse_range(declared).map_or(version, |_| declared);
            let (picked, reached) = selection.enter(rules, name, range, range, above);
            if !links(picked.map_or(declared, range_of), target) {
                continue;
            }
            let known = blocks.get(path).cloned().unwrap_or_default();
            let joined = known.join(&reached);
            if joined != known {
                blocks.insert(path.to_string(), joined);
                changed.push(path);
            }
        }
    }
    blocks
}

/// The directory `spec` names in place of a package, from the workspace root.
fn directory(project: &str, spec: &str) -> Option<String> {
    let path = match parse_workspace_spec(spec) {
        Some(WorkspaceSpec::Path(path)) => path,
        _ => ["link:", "portal:", "file:"]
            .iter()
            .find_map(|protocol| spec.strip_prefix(protocol))
            .or_else(|| spec.starts_with('.').then_some(spec))?,
    };
    Some(normalize_dep_path(&format!("{project}/{path}")))
}

/// The range `spec` declares. An alias goes by its own, whatever it names, as in
/// npm, and one without a version takes the newest release.
fn range_of(spec: &str) -> &str {
    let alias = spec.strip_prefix("npm:").map(split_name_spec);
    alias.map_or(spec, |(_, range)| range.unwrap_or("latest"))
}

/// Whether a dependency on a member's name is the member rather than a release:
/// a range its version is in, or its directory. A tag is neither.
fn links(spec: &str, member: &PackageJson) -> bool {
    let version = member.version.as_deref().unwrap_or_default();
    let accepts = |range: aube_semver::Range| {
        node_semver::Version::parse(version).is_ok_and(|version| range.satisfies_node(&version))
    };
    const LOCAL: [&str; 7] = [
        "workspace:",
        "link:",
        "portal:",
        "file:",
        "catalog:",
        ".",
        "/",
    ];
    matches!(spec, "" | "*")
        || aube_semver::parse_range(spec).is_ok_and(accepts)
        || LOCAL.iter().any(|prefix| spec.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_util::overrides::compile;

    #[test]
    fn a_projects_overrides_hold_where_it_links() {
        let project = |name: &str, dependencies: &[(&str, &str)]| {
            let range = |(name, range): &(&str, &str)| (name.to_string(), range.to_string());
            let manifest = PackageJson {
                name: Some(name.to_string()),
                version: Some("1.0.0".to_string()),
                dependencies: dependencies.iter().map(range).collect(),
                ..Default::default()
            };
            (name.to_string(), manifest)
        };
        let manifests = [
            project("outer", &[("middle", "workspace:*")]),
            project("middle", &[("inner", "^1.0.0"), ("released", "^2.0.0")]),
            project("inner", &[("outer", "1.0.0")]),
            project("released", &[]),
            project("apart", &[("inner", "npm:inner"), ("outer", "latest")]),
            project("aliased", &[("inner", "npm:inner@^1.0.0")]),
            project("renamed", &[("other", "workspace:inner@*")]),
            project("beside", &[("other", "link:../inner")]),
        ];
        let holds_in = |keys: &[(&str, &str)]| -> Vec<&str> {
            let raw = keys.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            let rules = compile(&raw.collect());
            let blocks = project_blocks(&rules, OverrideSelection::NPM, &manifests, &[]);
            let applies = |path: &str| {
                let above = Above {
                    parents: &[],
                    blocks: &blocks[path],
                };
                let picked = OverrideSelection::NPM.pick(&rules, "leaf", "^1", "^1", above);
                picked.is_some()
            };
            let paths = manifests.iter().map(|(path, _)| path.as_str());
            paths.filter(|path| applies(path)).collect()
        };
        let linked = ["outer", "middle", "inner"];
        assert_eq!(holds_in(&[("outer>**>leaf", "2")]), linked);
        assert_eq!(holds_in(&[("inner>**>leaf", "2")]), linked);
        assert_eq!(holds_in(&[("middle@1>**>leaf", "2")]), linked);
        assert_eq!(holds_in(&[("middle@2>**>leaf", "2")]), [""; 0]);
        assert_eq!(holds_in(&[("released>**>leaf", "2")]), ["released"]);
        assert_eq!(holds_in(&[("apart>**>leaf", "2")]), ["apart"]);
        for parent in ["aliased", "renamed", "beside"] {
            let key = format!("{parent}>**>leaf");
            assert_eq!(holds_in(&[(&key, "2")]), [&linked[..], &[parent]].concat());
        }
        // An override that sends a dependency elsewhere takes the link away.
        let replaced = [("outer>**>leaf", "2"), ("outer>**>inner", "3")];
        assert_eq!(holds_in(&replaced), ["outer", "middle"]);
        let replaced = [("aliased>**>leaf", "2"), ("aliased>**>inner@1.1.0", "3")];
        assert_eq!(holds_in(&replaced), ["aliased"]);
    }
}
