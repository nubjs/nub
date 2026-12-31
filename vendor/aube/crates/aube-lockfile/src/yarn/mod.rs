//! Parser for yarn.lock, covering both classic (v1) and berry (v2+).
//!
//! ## Classic (v1)
//!
//! Line-based, similar to YAML but not quite:
//!
//! ```text
//! # comment
//! "@scope/pkg@^1.0.0", "@scope/pkg@^1.1.0":
//!   version "1.2.3"
//!   resolved "https://..."
//!   integrity sha512-...
//!   dependencies:
//!     other-pkg "^2.0.0"
//! ```
//!
//! Top-level blocks are keyed by one or more comma-separated specifiers
//! (`name@range`). The body is indented 2 spaces. Nested sections like
//! `dependencies:` add another 2 spaces of indentation.
//!
//! ## Berry (v2+)
//!
//! Proper YAML with a `__metadata:` header and per-block
//! `resolution:` / `checksum:` / `languageName` / `linkType` fields:
//!
//! ```yaml
//! __metadata:
//!   version: 8
//!   cacheKey: 10c0
//!
//! "@scope/pkg@npm:^1.0.0, @scope/pkg@npm:^1.1.0":
//!   version: 1.1.0
//!   resolution: "@scope/pkg@npm:1.1.0"
//!   dependencies:
//!     foo: "npm:^2.0.0"
//!   checksum: 10c0/aabbcc...
//!   languageName: node
//!   linkType: hard
//! ```
//!
//! Multi-spec headers are serialized as a single YAML string containing
//! `", "`-separated specifiers. Values carry a protocol prefix: `npm:`
//! for registry packages (the common case), `workspace:` for monorepo
//! refs, `file:` / `link:` / `portal:` for local paths, `patch:` for
//! patched packages, and full URLs for `git:` / `http(s):` sources.
//!
//! yarn.lock does not distinguish direct deps from transitive ones, so we
//! cross-reference specifiers against the project's package.json to populate
//! `importers["."]`.

mod berry;
mod classic;
mod unlocked;

use crate::{Error, LockfileGraph, UnlockedResolution};
use aube_workspace::WorkspaceDiscoveryOptions;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) use berry::render_berry;
pub use berry::{Unpatched, extended_project, split_resolution, unpatched, write_berry};
pub(crate) use classic::render_classic;
pub use classic::write_classic;

/// Parse a yarn.lock file into a LockfileGraph, dispatching between
/// classic v1 and berry v2+ based on content.
///
/// The manifest is needed to identify direct dependencies (yarn.lock has
/// no notion of direct vs transitive).
pub fn parse(path: &Path, manifest: &aube_manifest::PackageJson) -> Result<LockfileGraph, Error> {
    parse_str(path, &crate::read_lockfile(path)?, manifest)
}

/// Parse `content`, which `path` names in errors.
pub(crate) fn parse_str(
    path: &Path,
    content: &str,
    manifest: &aube_manifest::PackageJson,
) -> Result<LockfileGraph, Error> {
    let mut graph = match is_berry(content) {
        true => berry::parse_berry_str(path, content, manifest)?,
        false => classic::parse_classic_str(path, content, manifest)?,
    };
    graph.tell_aliases_apart();
    Ok(graph)
}

/// True when `content` looks like a yarn berry (v2+) lockfile.
///
/// Detection is content-based because both classic and berry live in the
/// same `yarn.lock` filename. Berry always emits a top-level
/// `__metadata:` mapping (it's what yarn's own cache-key bookkeeping
/// reads), so its presence is a reliable marker.
pub fn is_berry(content: &str) -> bool {
    content
        .lines()
        .any(|l| l.trim_start().starts_with("__metadata:"))
}

/// Like [`is_berry`], but reads from disk. Returns `false` on IO
/// errors (including "file doesn't exist") so callers that branch on
/// the result can fall through to the classic path or skip the file
/// entirely without an extra error branch.
///
/// Reads only a 4 KiB prefix rather than the full file. Berry's
/// `__metadata:` header always appears in the first couple of lines
/// (yarn emits the two-line comment banner then the mapping
/// directly), so scanning more than that wastes I/O — `parse_one`
/// calls `yarn::parse` immediately after, which reads the file
/// fully, so keeping the detect cheap avoids doubling the cost for
/// monorepo-scale lockfiles.
///
/// Byte-level scan: `__metadata:` is pure ASCII so matching raw
/// bytes is safe even if the 4 KiB window happens to cut a
/// multi-byte UTF-8 sequence mid-character (a non-concern for yarn's
/// own output, but cheap insurance against future format tweaks).
pub fn is_berry_path(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4096];
    let n = f.read(&mut buf).unwrap_or(0);
    let needle = b"__metadata:";
    // Must appear at the start of a line: either the file head or
    // directly after a newline. A preceding `#` comment line is fine
    // because the newline before `__metadata` is what matters.
    buf[..n]
        .windows(needle.len())
        .enumerate()
        .any(|(i, w)| w == needle && (i == 0 || buf[i - 1] == b'\n'))
}

/// What finds a workspace's members in a directory by their patterns.
type Matching =
    fn(&Path, &[String], WorkspaceDiscoveryOptions) -> Result<Vec<PathBuf>, aube_workspace::Error>;

/// The importer keys of the workspace's members on disk. `patterns` are yarn's, of
/// `package.json`, and `matching` is what that yarn finds by them; without them another
/// package manager's list counts, since `import` reads a lockfile the project has left
/// behind. Neither format records which projects depend on what: classic holds no member
/// at all, and Berry merges a member's `dependencies` and `devDependencies`.
pub(super) fn discover_workspace_members(
    project_dir: &Path,
    patterns: Option<Vec<String>>,
    matching: Matching,
) -> Vec<String> {
    let found = match patterns {
        Some(yarn) => matching(project_dir, &yarn, Default::default()),
        None => aube_workspace::find_workspace_packages(project_dir),
    };
    let found = found.unwrap_or_default();
    let keys = found
        .iter()
        .map(|dir| aube_workspace::relative_key(dir, project_dir));
    keys.filter(|key| !key.is_empty()).collect()
}

/// The packages a `yarn.lock` has entries for: one for a registry version, whatever
/// its peers, and one for each source.
fn canonical_packages<'g>(
    path: &Path,
    graph: &'g LockfileGraph,
) -> Result<BTreeMap<String, &'g crate::LockedPackage>, Error> {
    let mut canonical = BTreeMap::new();
    for (dep_path, pkg) in &graph.packages {
        let key = match pkg.local_source {
            Some(_) => crate::npm::canonical_key_from_dep_path(dep_path),
            None => pkg.source_key(),
        };
        canonical.entry(key).or_insert(pkg);
    }
    crate::npm::check_edges(path, graph, &canonical)?;
    Ok(canonical)
}

/// The range `yarn.lock` lists for one that the manifest in `dir` declares, by the
/// rule of Yarn 1's `resolve-relative.js`: a `file:` or `link:` path is spelled from
/// `root`, and only one that began with `./` keeps it. `dir` is relative to `root`.
/// A bare `../path` stays as it is, since Yarn reads it from the root.
pub fn classic_range<'a>(range: &'a str, dir: &str, root: &Path) -> Cow<'a, str> {
    let (protocol, path) = match range.split_at_checked("file:".len()) {
        Some(split @ ("file:" | "link:", _)) => split,
        _ if Path::new(range).has_root() => ("file:", range),
        _ => return Cow::Borrowed(range),
    };
    let normalize = aube_util::path::normalize_lexical;
    let target = normalize(&root.join(dir).join(path));
    let relative = pathdiff::diff_paths(&target, normalize(root)).unwrap_or(target);
    let relative = aube_util::path::normalize_dep_path(&relative.to_string_lossy());
    let dotted = path == "." || path.starts_with("./");
    let bare = relative != "." && !relative.starts_with("../") && !relative.starts_with('/');
    let dot = if dotted && bare { "./" } else { "" };
    Cow::Owned(format!("{protocol}{dot}{relative}"))
}

/// Whether `version` is what Yarn writes for a folder it links to, whose own
/// version it leaves out: `0.0.0` in a v1 lockfile, `0.0.0-use.local` in Berry's.
pub(super) fn stands_in_for_a_version(source: Option<&crate::LocalSource>, version: &str) -> bool {
    use crate::LocalSource::{Link, Portal};
    matches!(source, Some(Link(_) | Portal(_))) && matches!(version, "0.0.0" | "0.0.0-use.local")
}

/// The package standing for a workspace that a published package depends on.
/// It carries no version of its own: the tree links to the folder.
pub(super) fn workspace_link_package(name: &str, dir: &Path) -> crate::LockedPackage {
    crate::LockedPackage::without_version(name, crate::LocalSource::Link(dir.to_path_buf()))
}

/// The projects of a workspace by the key of the link to each, with their `name@version` and
/// folder. A reader has a project under that key until [`settle_links`]: a package of the
/// registry can have its `name@version`, and Yarn keeps the two apart.
pub(super) type Projects = BTreeMap<String, (String, PathBuf)>;

/// Gives a project's dependency on another one the form that a resolve leaves: `name@version`,
/// without a package. It stays a link where a package has that key, or it would be that
/// package. So does one under a name of its own, by which nothing else finds the folder, and
/// one that has a package already.
pub(super) fn settle_links(
    importers: &mut BTreeMap<String, Vec<crate::DirectDep>>,
    packages: &mut BTreeMap<String, crate::LockedPackage>,
    projects: &Projects,
) {
    for dep in importers.values_mut().flatten() {
        let Some((own, dir)) = projects.get(&dep.dep_path) else {
            continue;
        };
        let link = workspace_link_package(&dep.name, dir);
        let version = own.strip_prefix(dep.name.as_str());
        if version.is_some_and(|it| it.starts_with('@'))
            && !packages.contains_key(own)
            && !packages.contains_key(&link.dep_path)
        {
            dep.dep_path.clone_from(own);
        } else {
            dep.dep_path.clone_from(&link.dep_path);
            packages.entry(link.dep_path.clone()).or_insert(link);
        }
    }
}

/// A project's own required peers that none of its sections declares, linked
/// to what the install already holds: a workspace in range, the root's own
/// copy, or else the newest version in range among the packages `reached`.
/// Yarn installs none of them, but it links every workspace and hoists most
/// packages to the root, where the project finds them; an isolated layout has
/// to link them, as the npm reader and a fresh resolve with
/// `auto-install-peers` do. A peer nothing installed satisfies stays out, as
/// Yarn leaves it unmet, and the project still reaches whatever copy the root
/// has. A leftover entry nothing requests is not installed, so it is no
/// candidate.
pub(super) fn importer_peers(
    pj: &aube_manifest::PackageJson,
    root: &[crate::DirectDep],
    packages: &std::collections::BTreeMap<String, crate::LockedPackage>,
    reached: &std::collections::BTreeSet<String>,
    workspace_link: impl Fn(&str, &str) -> Option<String>,
    record_specifier: bool,
) -> Vec<crate::DirectDep> {
    let in_range = |pkg: &crate::LockedPackage, range: &str| {
        pkg.alias_of.is_none()
            && pkg.local_source.is_none()
            && version_satisfies(&pkg.version, range)
    };
    pj.peer_dependencies
        .iter()
        .filter(|(name, _)| {
            !pj.peer_dependency_is_optional(name)
                && !pj.dependencies.contains_key(*name)
                && !pj.dev_dependencies.contains_key(*name)
                && !pj.optional_dependencies.contains_key(*name)
        })
        .filter_map(|(name, range)| {
            let dep_path = workspace_link(name, range)
                .or_else(|| {
                    root.iter()
                        .find(|d| d.name == *name)
                        .filter(|d| {
                            packages
                                .get(&d.dep_path)
                                .is_some_and(|p| in_range(p, range))
                        })
                        .map(|d| d.dep_path.clone())
                })
                .or_else(|| {
                    reached
                        .iter()
                        .filter_map(|key| packages.get(key))
                        .filter(|p| p.name == *name && in_range(p, range))
                        .filter_map(|p| Some((node_semver::Version::parse(&p.version).ok()?, p)))
                        .max_by(|a, b| a.0.cmp(&b.0))
                        .map(|(_, p)| p.dep_path.clone())
                })?;
            Some(crate::DirectDep {
                name: name.clone(),
                dep_path,
                dep_type: crate::DepType::Production,
                specifier: record_specifier.then(|| range.clone()),
            })
        })
        .collect()
}

/// Each project's direct dependencies and the range it declares them with, which
/// yarn lists in the entry's header: the root's from `manifest`, which may hold an
/// unsaved edit, and a member's as the graph has it. A member's path is left out:
/// it is relative to the member, and yarn does not write it that way.
pub(super) fn declared_by_importers<'a>(
    graph: &'a LockfileGraph,
    manifest: &'a aube_manifest::PackageJson,
) -> impl Iterator<Item = (&'a crate::DirectDep, &'a str)> {
    let by_root = |name: &str| {
        [
            &manifest.dependencies,
            &manifest.dev_dependencies,
            &manifest.optional_dependencies,
            &manifest.peer_dependencies,
        ]
        .into_iter()
        .find_map(|section| section.get(name))
    };
    graph.importers.iter().flat_map(move |(importer, deps)| {
        deps.iter().filter_map(move |dep| {
            let range = match importer.as_str() {
                "." => by_root(&dep.name)?,
                _ => dep.specifier.as_ref().filter(|range| !is_path(range))?,
            };
            Some((dep, range.as_str()))
        })
    })
}

fn is_path(range: &str) -> bool {
    ["file:", "link:", "portal:"]
        .iter()
        .any(|protocol| range.starts_with(protocol))
        || aube_util::pkg::is_path_spec(range)
}

/// What Yarn does with an entry of the project's `resolutions`, by its key and value alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionReading {
    Followed,
    /// It warns, and installs as if the entry weren't there.
    Ignored,
    /// It fails to install.
    Refused,
}

pub fn read_resolution(key: &str, target: &str, is_berry: bool) -> ResolutionReading {
    match is_berry {
        true if berry::is_resolution_key(key) => ResolutionReading::Followed,
        true => ResolutionReading::Ignored,
        false => classic::read_resolution(key, target),
    }
}

/// The record in `all` that says to resolve `name` from `range`, for the entry of
/// `resolutions` with this key. It is added if there is none.
fn unlocked_resolution<'a>(
    all: &'a mut Vec<UnlockedResolution>,
    entry: Option<&str>,
    name: &str,
    range: &str,
) -> &'a mut UnlockedResolution {
    let is_it = |it: &UnlockedResolution| {
        it.entry.as_deref() == entry && it.name == name && it.range == range
    };
    let index = all.iter().position(is_it).unwrap_or_else(|| {
        all.push(UnlockedResolution {
            entry: entry.map(str::to_string),
            name: name.to_string(),
            range: range.to_string(),
            projects: Default::default(),
            packages: Default::default(),
        });
        all.len() - 1
    });
    &mut all[index]
}

/// Every package the importers' declared dependencies reach, through any
/// section and any edge: what Yarn installs.
pub(super) fn reached<'a>(
    declared: impl IntoIterator<Item = &'a crate::DirectDep>,
    packages: &std::collections::BTreeMap<String, crate::LockedPackage>,
) -> std::collections::BTreeSet<String> {
    let mut queue: Vec<String> = declared
        .into_iter()
        .filter(|dep| packages.contains_key(&dep.dep_path))
        .map(|dep| dep.dep_path.clone())
        .collect();
    let mut seen: std::collections::BTreeSet<String> = queue.iter().cloned().collect();
    while let Some(key) = queue.pop() {
        for (name, tail) in &packages[&key].dependencies {
            if let Some(child) = crate::resolve_dep_edge(name, tail, |k| packages.contains_key(k))
                && seen.insert(child.clone())
            {
                queue.push(child);
            }
        }
    }
    seen
}

/// Does `version` satisfy the semver `range`? An empty/whitespace range
/// means "any" (npm/yarn/pnpm treat it as `*`; `node_semver` rejects it).
/// Mirrors the resolver's `version_satisfies` for the workspace-link
/// match — a bare uncached parse, since the workspace-sibling path runs
/// only over the handful of member-to-member deps, not a resolver hot loop.
pub(super) fn version_satisfies(version: &str, range: &str) -> bool {
    let range = if range.trim().is_empty() { "*" } else { range };
    let (Ok(v), Ok(r)) = (
        node_semver::Version::parse(version),
        aube_semver::parse_range(range),
    ) else {
        return false;
    };
    r.satisfies_node(&v)
}

#[cfg(test)]
mod tests;
