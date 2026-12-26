//! Where npm's nested overrides reach into a workspace.
use crate::{LocalSource, LockfileGraph, SectionPrecedence, declared_dependencies};
use aube_manifest::PackageJson;
use aube_util::overrides::{Above, Blocks, Declared, OverrideRule, OverrideSelection};
use aube_util::path::{normalize_dep_path, normalize_lexical};
use aube_util::pkg::{
    NpmSpec, WorkspaceSpec, parse_npm_spec, parse_workspace_spec, split_name_spec,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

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
                    Some(link @ LocalSource::Link(_)) => {
                        let project = self.project_at(&link.path_posix())?;
                        paths.get(&project.to_string()).copied()
                    }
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

/// `dep_path` less its peer suffix, which no override goes by. That starts at the first `(`,
/// also when a hash stands for a long one. A `_<hex>` at the end belongs to an address.
pub fn without_peers(dep_path: &str) -> &str {
    dep_path.split('(').next().unwrap_or(dep_path)
}

/// A workspace's projects, by importer path, and how to reach the other
/// directories they link to.
#[derive(Clone, Copy)]
pub struct Projects<'a> {
    pub root: &'a Path,
    pub manifests: &'a [(String, PackageJson)],
    /// Reads a `package.json`, so an install can record what it compared.
    pub read: &'a (dyn Fn(&Path) -> Option<PackageJson> + Sync),
}

impl<'a> Projects<'a> {
    /// Projects that link to no directory.
    pub fn unlinked(manifests: &'a [(String, PackageJson)]) -> Self {
        Self {
            root: Path::new(""),
            manifests,
            read: &|_| None,
        }
    }

    /// What `project` declares, a name in several sections once. npm's root links
    /// every member under its name, whatever it declares for that name.
    fn declared_by<'m>(
        self,
        project: &str,
        manifest: &'m PackageJson,
        precedence: SectionPrecedence,
    ) -> impl Iterator<Item = (&'m String, &'m String)> {
        static IGNORED: BTreeSet<String> = BTreeSet::new();
        let links_members = project == "." && precedence == SectionPrecedence::Npm;
        let members = self.manifests.iter().filter(move |_| links_members);
        let members: BTreeSet<&str> = members
            .filter(|(path, _)| path != ".")
            .filter_map(|(_, member)| member.name.as_deref())
            .collect();
        declared_dependencies(manifest, &IGNORED, precedence, |_| false)
            .filter(move |dep| !members.contains(dep.name.as_str()))
            .map(|dep| (dep.name, dep.range))
    }
}

/// What an override's `parent>child` takes the project at `path` to be. To npm only
/// a workspace member is one, not the root project.
pub fn project_ident(
    path: &str,
    manifest: &PackageJson,
    selection: OverrideSelection,
) -> Option<(String, String)> {
    if path == "." && selection == OverrideSelection::NPM {
        return None;
    }
    let version = manifest.version.clone().unwrap_or_default();
    Some((manifest.name.clone()?, version))
}

/// The nested overrides in force in each of `projects`, by importer path. Every
/// member is a dependency of the workspace, and may be one of other members,
/// whose own then reach it. A directory that is no member carries them on to the
/// projects it links. The root project is no one's.
pub fn project_blocks(
    rules: &[OverrideRule],
    selection: OverrideSelection,
    projects: Projects<'_>,
    precedence: SectionPrecedence,
) -> BTreeMap<String, Blocks> {
    if rules.iter().all(|rule| rule.block.is_empty()) {
        return BTreeMap::new();
    }
    let linked = linked_directories(projects, precedence);
    let workspace = projects;
    let Projects {
        root, manifests, ..
    } = workspace;
    let members: BTreeMap<&str, (&str, &PackageJson)> = manifests
        .iter()
        .filter(|(path, _)| path != ".")
        .filter_map(|(path, manifest)| Some((manifest.name.as_deref()?, (path.as_str(), manifest))))
        .collect();
    let projects: BTreeMap<&str, &PackageJson> = manifests
        .iter()
        .chain(&linked)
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
            let member = Declared::new(name, version, None);
            let (_, entered) = selection.enter(rules, member, outside);
            (path.to_string(), entered)
        })
        .collect();
    let mut changed: Vec<&str> = projects.keys().copied().collect();
    while let Some(project) = changed.pop() {
        let above = blocks.get(project).cloned().unwrap_or_default();
        let manifest = projects[project];
        let parent = project_ident(project, manifest, selection);
        for (name, declared) in workspace.declared_by(project, manifest, precedence) {
            let dir = directory(root, project, declared);
            let target = match (dir, parse_workspace_spec(declared)) {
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
                parents: parent.as_slice(),
                blocks: &above,
            };
            // `workspace:*` and a path say nothing to match a key's range by.
            let declared = range_of(declared);
            let version = target.version.as_deref().unwrap_or(declared);
            let range = aube_semver::parse_range(declared).map_or(version, |_| declared);
            let member = Declared::new(name, range, None);
            let (picked, reached) = selection.enter(rules, member, above);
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

/// The directories inside the workspace that `projects` link to and that are none of
/// them, and those that they link to in turn, with their manifests, by path as from
/// [`directory`]. npm installs what they declare.
pub fn linked_directories(
    projects: Projects<'_>,
    precedence: SectionPrecedence,
) -> Vec<(String, PackageJson)> {
    let Projects {
        root,
        manifests,
        read,
    } = projects;
    let links = |project: &str, manifest: &PackageJson| -> Vec<String> {
        projects
            .declared_by(project, manifest, precedence)
            .filter_map(|(_, spec)| directory(root, project, spec))
            .collect()
    };
    let mut seen: BTreeSet<String> = manifests.iter().map(|(path, _)| path.clone()).collect();
    let mut queue: Vec<String> = manifests
        .iter()
        .flat_map(|(path, manifest)| links(path, manifest))
        .collect();
    let mut linked = Vec::new();
    while let Some(path) = queue.pop() {
        // npm installs nothing for a directory outside the project, whose path is in full.
        if Path::new(&path).is_absolute() || !seen.insert(path.clone()) {
            continue;
        }
        if let Some(manifest) = read(&root.join(&path).join("package.json")) {
            queue.extend(links(&path, &manifest));
            linked.push((path, manifest));
        }
    }
    linked
}

/// The directory `spec` names in place of a package: from the workspace root, or
/// in full where it lies outside.
fn directory(root: &Path, project: &str, spec: &str) -> Option<String> {
    let path = match parse_workspace_spec(spec) {
        Some(WorkspaceSpec::Path(path)) => path,
        _ => ["link:", "portal:", "file:"]
            .iter()
            .find_map(|protocol| spec.strip_prefix(protocol))
            .or_else(|| spec.starts_with('.').then_some(spec))?,
    };
    let path = normalize_lexical(&root.join(project).join(path));
    let path = path.strip_prefix(normalize_lexical(root)).unwrap_or(&path);
    Some(normalize_dep_path(&path.to_string_lossy()))
}

/// The range `spec` declares. An alias goes by its own, whatever it names, as in
/// npm, and one without a version takes the newest release.
fn range_of(spec: &str) -> &str {
    match parse_npm_spec(spec) {
        Some(NpmSpec::Alias { range, .. }) => range.unwrap_or("latest"),
        Some(NpmSpec::Range(range)) => range,
        None => spec,
    }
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
    fn a_key_without_its_peers_ends_at_the_first_parenthesis() {
        for (key, plain) in [
            ("a@1.0.0", "a@1.0.0"),
            ("@scope/a@1.0.0(b@1.0.0)", "@scope/a@1.0.0"),
            ("a@1.0.0(b@1.0.0(c@2.0.0))(c@2.0.0)", "a@1.0.0"),
            (
                "a@git+abc1234567890123(0123456789abcdef0123456789abcdef)",
                "a@git+abc1234567890123",
            ),
            (
                "a@git+abc1234567890123_0123456789",
                "a@git+abc1234567890123_0123456789",
            ),
        ] {
            assert_eq!(without_peers(key), plain);
        }
    }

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
        let (path, mut twice) = project("twice", &[("inner", "file:../inner")]);
        let optional = ("inner".to_string(), "file:../gone".to_string());
        twice.optional_dependencies.extend([optional]);
        let mut root = project("rootp", &[("outer", "file:./apart")]);
        root.0 = ".".to_string();
        let manifests = [
            root,
            (path, twice),
            project("outer", &[("middle", "workspace:*")]),
            project("middle", &[("inner", "^1.0.0"), ("released", "^2.0.0")]),
            project("inner", &[("outer", "1.0.0")]),
            project("released", &[]),
            project("apart", &[("inner", "npm:inner"), ("outer", "latest")]),
            project("aliased", &[("inner", "npm:inner@^1.0.0")]),
            project("renamed", &[("other", "workspace:inner@*")]),
            project("beside", &[("other", "link:../inner")]),
            project("through", &[("folder", "file:../folder")]),
            project("in_full", &[("folder", "file:/work/folder")]),
            project("beyond", &[("folder", "file:../../folder")]),
        ];
        // No project of the workspace, but on the way to one.
        let read = |path: &Path| {
            let (_, folder) = project("folder", &[("inner", "file:/work/inner")]);
            path.ends_with("folder/package.json").then_some(folder)
        };
        let holds_in = |keys: &[(&str, &str)]| -> Vec<&str> {
            let raw = keys.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            let rules = compile(&raw.collect());
            let projects = Projects {
                // Without a drive, no path is absolute on Windows.
                root: Path::new(if cfg!(windows) { "C:/work" } else { "/work" }),
                manifests: &manifests,
                read: &read,
            };
            let blocks = project_blocks(
                &rules,
                OverrideSelection::NPM,
                projects,
                SectionPrecedence::Npm,
            );
            let applies = |path: &str| {
                let above = Above {
                    parents: &[],
                    blocks: &blocks[path],
                };
                let picked =
                    OverrideSelection::NPM.pick(&rules, Declared::new("leaf", "^1", None), above);
                picked.is_some()
            };
            let members = manifests.iter().skip(1).map(|(path, _)| path.as_str());
            members.filter(|path| applies(path)).collect()
        };
        let linked = ["outer", "middle", "inner"];
        assert_eq!(holds_in(&[("outer>**>leaf", "2")]), linked);
        assert_eq!(holds_in(&[("inner>**>leaf", "2")]), linked);
        assert_eq!(holds_in(&[("middle@1>**>leaf", "2")]), linked);
        assert_eq!(holds_in(&[("middle@2>**>leaf", "2")]), [""; 0]);
        assert_eq!(holds_in(&[("released>**>leaf", "2")]), ["released"]);
        assert_eq!(holds_in(&[("apart>**>leaf", "2")]), ["apart"]);
        assert_eq!(holds_in(&[("beyond>**>leaf", "2")]), ["beyond"]);
        assert_eq!(holds_in(&[("twice>**>leaf", "2")]), ["twice"]);
        for parent in ["aliased", "renamed", "beside", "through", "in_full"] {
            let key = format!("{parent}>**>leaf");
            assert_eq!(holds_in(&[(&key, "2")]), [&linked[..], &[parent]].concat());
        }
        // An override that sends a dependency elsewhere takes the link away.
        let replaced = [("outer>**>leaf", "2"), ("outer>**>inner", "3")];
        assert_eq!(holds_in(&replaced), ["outer", "middle"]);
        let replaced = [("outer>**>leaf", "2"), ("middle>inner", "3")];
        assert_eq!(holds_in(&replaced), ["outer", "middle"]);
        let replaced = [("aliased>**>leaf", "2"), ("aliased>**>inner@1.1.0", "3")];
        assert_eq!(holds_in(&replaced), ["aliased"]);
    }
}
