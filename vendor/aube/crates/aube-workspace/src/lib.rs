//! Workspace support for aube.
//!
//! Reads pnpm-workspace.yaml to discover workspace packages, falling back
//! to `package.json`'s `workspaces` field (yarn/npm/bun shape) when no
//! yaml is present. Supports the `workspace:` protocol for inter-package
//! dependencies.

pub mod graph;
pub mod members;
pub mod selector;
pub mod topo;

use aube_manifest::workspace::{MemberPattern, member_patterns};
use aube_util::WorkspaceMembership;
use aube_util::path_glob::{Dots, Segment, globstar_spans};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

pub use aube_manifest::workspace::{
    WorkspaceConfig, matches_member_patterns, relative_key, yarn_1_patterns,
};
pub use members::{Member, Members};
pub use selector::{EffectiveFilter, ProjectSelector, RootSelection, SelectOptions};

/// Whether workspace globs may select packages outside the workspace root.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkspaceBoundary {
    /// Preserve pnpm-compatible behavior, including patterns such as `../**`.
    #[default]
    AllowOutsideRoot,
    /// Reject absolute and parent-relative patterns.
    ///
    /// Embedding hosts that discover projects inside a preselected repository
    /// should use this mode so workspace configuration cannot expand the scan
    /// beyond that repository.
    ConfinedToRoot,
}

/// Controls workspace package discovery.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct WorkspaceDiscoveryOptions {
    /// Boundary applied to positive and negative workspace patterns.
    pub boundary: WorkspaceBoundary,
}

impl WorkspaceDiscoveryOptions {
    /// Restrict discovery to packages beneath the workspace root.
    pub fn confined_to_root() -> Self {
        Self {
            boundary: WorkspaceBoundary::ConfinedToRoot,
        }
    }
}

/// Whether `project_dir` is the root of a workspace project — i.e.
/// the user has set up workspace mode via `aube-workspace.yaml` /
/// `pnpm-workspace.yaml` or `package.json#workspaces`, regardless of
/// whether the current `packages:` glob actually matches any
/// directories on disk.
///
/// Distinct from [`find_workspace_packages`] returning a non-empty
/// list: a workspace whose only sub-package was just `rm -rf`ed
/// still counts as a workspace project (the yaml is still on disk),
/// but `find_workspace_packages` would return an empty vec.
/// Callers that need to drive workspace-shaped behavior on the
/// "all packages currently absent" boundary (lockfile importer
/// pruning, workspace-yaml-only validation) need this stronger
/// signal.
pub fn is_workspace_project_root(project_dir: &Path) -> bool {
    if aube_util::engine_context().workspace_membership == WorkspaceMembership::NoProject {
        return false;
    }
    if aube_manifest::workspace::workspace_yaml_names()
        .iter()
        .any(|name| project_dir.join(name).is_file())
    {
        return true;
    }
    workspace_patterns(project_dir).is_ok_and(|patterns| !patterns.is_empty())
}

/// Discover workspace package directories.
///
/// Precedence:
/// 1. `aube-workspace.yaml` / `pnpm-workspace.yaml` `packages:` (authoritative
///    when present — pnpm/aube projects keep yaml as source of truth).
/// 2. `package.json#workspaces` (yarn/npm/bun shape — array form or the
///    `{ packages: [...] }` object form), in a Yarn 2 project
///    [of its projects too](packages_matching_in_turn).
pub fn find_workspace_packages(project_dir: &Path) -> Result<Vec<PathBuf>, Error> {
    find_workspace_packages_with_options(project_dir, WorkspaceDiscoveryOptions::default())
}

/// [`aube_manifest::workspace::workspace_patterns`].
pub(crate) fn workspace_patterns(project_dir: &Path) -> Result<Vec<String>, Error> {
    aube_manifest::workspace::workspace_patterns(project_dir).map_err(|e| match e {
        aube_manifest::Error::Io(p, e) => Error::Io(p, e),
        aube_manifest::Error::Parse(pe) => Error::ParseDiag(pe),
        aube_manifest::Error::YamlParse(p, e) | aube_manifest::Error::YamlEdit(p, e) => {
            Error::Parse(p, e)
        }
    })
}

/// Discover workspace package directories with host-selected policy.
///
/// This has the same source precedence and matching behavior as
/// [`find_workspace_packages`]. The options only constrain behavior that an
/// embedding host may need to make stricter than the package-manager CLI.
/// [`WorkspaceBoundary::ConfinedToRoot`] returns canonical package paths so a
/// validated symlink cannot be redirected before the host consumes the result.
pub fn find_workspace_packages_with_options(
    project_dir: &Path,
    options: WorkspaceDiscoveryOptions,
) -> Result<Vec<PathBuf>, Error> {
    let patterns = workspace_patterns(project_dir)?;
    match aube_util::engine_context().workspace_membership {
        WorkspaceMembership::ListedInTurn => {
            packages_matching_in_turn(project_dir, &patterns, options)
        }
        _ => packages_matching(project_dir, &patterns, options),
    }
}

/// [`packages_matching`], and the packages that those list in `workspaces` of their own
/// `package.json`, as Yarn 2 and later have it.
pub fn packages_matching_in_turn(
    project_dir: &Path,
    patterns: &[String],
    options: WorkspaceDiscoveryOptions,
) -> Result<Vec<PathBuf>, Error> {
    let mut packages = packages_matching(project_dir, patterns, options)?;
    let mut seen: HashSet<_> = packages.iter().cloned().collect();
    seen.insert(project_dir.to_path_buf());
    let mut next = 0;
    while let Some(package) = packages.get(next).cloned() {
        next += 1;
        // Hardly any project has the field, and whoever loads a `package.json` that can't
        // be read reports it.
        let manifest = package.join("package.json");
        let listed = aube_util::package_json::read(&manifest)
            .ok()
            .filter(|text| text.contains("\"workspaces\""))
            .and_then(|text| aube_manifest::PackageJson::parse(&manifest, text).ok())
            .and_then(|manifest| manifest.workspaces);
        let Some(listed) = listed else { continue };
        for dir in packages_matching(&package, listed.patterns(), options)? {
            if seen.insert(dir.clone()) {
                packages.push(dir);
            }
        }
    }
    packages.sort_unstable();
    Ok(packages)
}

/// Discover the packages `patterns` name, whether or not a workspace lists them.
pub fn packages_matching(
    project_dir: &Path,
    patterns: &[String],
    options: WorkspaceDiscoveryOptions,
) -> Result<Vec<PathBuf>, Error> {
    if patterns.is_empty() {
        return Ok(vec![]);
    }

    let definition_path = aube_manifest::workspace::workspace_yaml_existing(project_dir)
        .unwrap_or_else(|| project_dir.join("package.json"));
    let confined_root = (options.boundary == WorkspaceBoundary::ConfinedToRoot)
        .then(|| {
            project_dir
                .canonicalize()
                .map_err(|error| Error::Io(project_dir.to_path_buf(), error))
        })
        .transpose()?;
    let mut negations = Vec::new();
    let mut positives = Vec::new();
    for raw in patterns {
        for pattern in member_patterns(raw) {
            validate_workspace_pattern(&definition_path, &pattern.written, options.boundary)?;
            if pattern.negated {
                negations.push(pattern);
            } else {
                positives.push(pattern);
            }
        }
    }

    // Overlapping patterns are valid and common — a project may list
    // both `packages/*` and a specific `packages/slack` entry, or mix
    // a glob with an explicit nested path (`packages/sdk/js`). Dedupe
    // so downstream consumers (linker importer iteration, bin wiring,
    // filter matching) see each workspace package exactly once;
    // otherwise `link_workspace` tries to symlink the same top-level
    // dep twice and blows up with EEXIST.
    let mut seen = HashSet::new();
    let mut packages = Vec::new();
    for pattern in &positives {
        for pkg_dir in walk(pattern, project_dir) {
            if negations
                .iter()
                .any(|negation| negation.names(&pkg_dir, project_dir))
            {
                continue;
            }
            let package_path = if let Some(confined_root) = &confined_root {
                let canonical_package = pkg_dir
                    .canonicalize()
                    .map_err(|error| Error::Io(pkg_dir.clone(), error))?;
                if !canonical_package.starts_with(confined_root) {
                    return Err(Error::Parse(
                        definition_path.clone(),
                        format!(
                            "workspace package {} resolves outside the workspace root",
                            pkg_dir.display()
                        ),
                    ));
                }
                canonical_package
            } else {
                pkg_dir
            };
            if seen.insert(package_path.clone()) {
                packages.push(package_path);
            }
        }
    }

    packages.sort_unstable();
    Ok(packages)
}

fn validate_workspace_pattern(
    definition_path: &Path,
    pattern: &str,
    boundary: WorkspaceBoundary,
) -> Result<(), Error> {
    if boundary == WorkspaceBoundary::ConfinedToRoot
        && (Path::new(pattern).has_root()
            || Path::new(pattern)
                .components()
                .any(|component| component == Component::ParentDir))
    {
        return Err(Error::Parse(
            definition_path.to_path_buf(),
            format!(
                "workspace pattern {pattern:?} must be relative and cannot escape the workspace root"
            ),
        ));
    }
    Ok(())
}

/// The directories holding a `package.json` that `pattern` matches.
fn walk(pattern: &MemberPattern, project_dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let (base, segments) = match pattern.glob.segments.split_first() {
        // `/a/b` splits to an empty name first, `C:/a` to its drive.
        Some((Segment::Literal(root), rest)) if pattern.absolute => {
            (project_dir.join(format!("{root}/")), rest)
        }
        _ => (project_dir.to_path_buf(), &pattern.glob.segments[..]),
    };
    walk_members(base, segments, &mut HashSet::new(), &mut found);
    // The project root is a member only where a pattern spells it (`.`).
    if !segments.is_empty() {
        found.retain(|dir| !relative_key(dir, project_dir).is_empty());
    }
    found
}

#[cfg(test)]
thread_local! {
    /// The directories [`walk_members`] listed on this thread.
    static LISTED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Collects the members `segments` reaches from `dir`, opening only the
/// directories a match can be in: `packages/*` reads `packages` and nothing
/// else, so a `target` or a home folder beside it costs nothing.
///
/// A `**` does not follow a symlink, as in npm: pnpm follows one and lists a
/// member once more for each link to it. Any other wildcard does. `opened` keeps a pattern with two `**` from reading a
/// directory twice for the same remainder.
fn walk_members(
    dir: PathBuf,
    segments: &[Segment],
    opened: &mut HashSet<(PathBuf, usize)>,
    found: &mut Vec<PathBuf>,
) {
    let Some((segment, rest)) = segments.split_first() else {
        if dir.join("package.json").is_file() {
            found.push(dir);
        }
        return;
    };
    if let Segment::Literal(name) = segment {
        match name.as_str() {
            "node_modules" => {}
            ".." => {
                // As pnpm normalizes it: the directory above by name, even
                // where `dir` is a symlink.
                let parent = match dir.file_name() {
                    Some(_) => dir.parent().unwrap_or(&dir).to_path_buf(),
                    None => dir.join(".."),
                };
                walk_members(parent, rest, opened, found);
            }
            name => walk_members(dir.join(name), rest, opened, found),
        }
        return;
    }
    let globstar = matches!(segment, Segment::Globstar);
    if globstar {
        if !opened.insert((dir.clone(), segments.len())) {
            return;
        }
        walk_members(dir.clone(), rest, opened, found);
    }
    #[cfg(test)]
    LISTED.with_borrow_mut(|listed| listed.push(dir.clone()));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| *name != "node_modules") else {
            continue;
        };
        if globstar {
            if globstar_spans(name, Dots::Spelled) && entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk_members(entry.path(), segments, opened, found);
            }
        } else if segment.matches(name, Dots::Spelled) && entry.path().is_dir() {
            walk_members(entry.path(), rest, opened, found);
        }
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum Error {
    #[error("I/O error at {0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("failed to parse {0}: {1}")]
    #[diagnostic(code(ERR_AUBE_WORKSPACE_PARSE))]
    Parse(PathBuf, String),
    /// Parse failure that came in via `aube_manifest::Error::Parse` and
    /// still carries its `NamedSource` + `SourceSpan`. Forwarded via
    /// `#[diagnostic(transparent)]` so `miette`'s `fancy` handler draws
    /// a pointer at the offending byte of the offending `package.json`.
    #[error(transparent)]
    #[diagnostic(transparent)]
    ParseDiag(Box<aube_manifest::ParseError>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn names(packages: Vec<PathBuf>) -> BTreeSet<String> {
        packages
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    /// What Yarn 4.9.2 lists for these files, but for the unreadable one, which it
    /// stops at.
    #[test]
    fn a_project_lists_projects_in_turn() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (project, manifest) in [
            ("", "{}"),
            ("packages/a", r#"{"workspaces":["inner/*","../b"]}"#),
            ("packages/a/inner/x", r#"{"workspaces":["deep"]}"#),
            ("packages/a/inner/x/deep", "{}"),
            ("packages/a/other", "{}"),
            ("packages/b", r#"{"workspaces":[".","../a","../.."]}"#),
            ("packages/broken", r#"{"workspaces":["#),
        ] {
            write(&root.join(project).join("package.json"), manifest);
        }
        let patterns = ["packages/*".to_string()];
        let found = packages_matching_in_turn(root, &patterns, Default::default()).unwrap();
        let found: Vec<_> = found.iter().map(|dir| relative_key(dir, root)).collect();
        assert_eq!(
            found,
            [
                "packages/a",
                "packages/a/inner/x",
                "packages/a/inner/x/deep",
                "packages/b",
                "packages/broken",
            ]
        );
    }

    /// `matches_member_patterns` must answer exactly what the walk finds,
    /// so every case asks BOTH on the same inputs. The expected column
    /// pins the WALK — a positive control proving the fixture is live and
    /// the case is not passing vacuously — and the matcher is then checked
    /// against the walk's answer rather than against a second hand-written
    /// list the two could drift away from together.
    ///
    /// The tree and the first eight cases are the ones pnpm 11 and 12 and npm 11 were run
    /// on, and each expected list is what pnpm put in its lockfile: a manifest on
    /// `packages` itself and a `__tests__` member, which only a `**` matching no
    /// directory reaches; a member two directories down, which a `*` must not reach; a
    /// dot directory, which a wildcard skips; and a dependency's `node_modules`. npm
    /// agreed on every case but the fifth, where it took no member at all.
    #[test]
    fn member_matching_agrees_with_workspace_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let universe = [
            "packages",
            "packages/app",
            "packages/app/__tests__",
            "packages/app/__tests__/fix",
            "packages/a/b/leaf/x",
            "packages/.hidden",
            "packages/skipped",
            "packages/app/node_modules/dep",
        ];
        for sub in universe {
            write(
                &dir.path().join(sub).join("package.json"),
                &format!(
                    r#"{{"name":"{}","version":"1.0.0"}}"#,
                    sub.replace('/', "-")
                ),
            );
        }

        let all = &[
            "packages",
            "packages/a/b/leaf/x",
            "packages/app",
            "packages/app/__tests__",
            "packages/app/__tests__/fix",
            "packages/skipped",
        ][..];
        let cases: [(&[&str], &[&str]); 15] = [
            (&["packages/**"], all),
            (&["packages/.*"], &["packages/.hidden"]),
            (&["packages/.*/**"], &["packages/.hidden"]),
            (
                &["packages/**/__tests__/**"],
                &["packages/app/__tests__", "packages/app/__tests__/fix"],
            ),
            (&["packages/*/leaf/**"], &[]),
            (&["./packages/**"], all),
            (
                &["packages/**", "!packages/*"],
                &[
                    "packages",
                    "packages/a/b/leaf/x",
                    "packages/app/__tests__",
                    "packages/app/__tests__/fix",
                ],
            ),
            (&["packages/*"], &["packages/app", "packages/skipped"]),
            (
                &["packages/**", "!./packages/skipped"],
                &[
                    "packages",
                    "packages/a/b/leaf/x",
                    "packages/app",
                    "packages/app/__tests__",
                    "packages/app/__tests__/fix",
                ],
            ),
            (
                &["packages/**", "!packages/app/**"],
                &["packages", "packages/a/b/leaf/x", "packages/skipped"],
            ),
            (&["./packages/*"], &["packages/app", "packages/skipped"]),
            (&["packages/*/"], &["packages/app", "packages/skipped"]),
            (&["packages/./*"], &["packages/app", "packages/skipped"]),
            (&["packages/*", "!packages/skipped"], &["packages/app"]),
            (&["*", "!packages/**"], &[]),
        ];

        for (patterns, expected_walk) in cases {
            let quoted = patterns
                .iter()
                .map(|p| format!(r#""{p}""#))
                .collect::<Vec<_>>()
                .join(",");
            write(
                &dir.path().join("package.json"),
                &format!(r#"{{"name":"r","version":"1.0.0","workspaces":[{quoted}]}}"#),
            );
            let walked: BTreeSet<String> = find_workspace_packages(dir.path())
                .unwrap()
                .iter()
                .filter_map(|p| pathdiff::diff_paths(p, dir.path()))
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .collect();
            assert_eq!(
                walked,
                expected_walk.iter().map(|s| s.to_string()).collect(),
                "the walk itself must see {expected_walk:?} for {patterns:?}"
            );

            let owned: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
            for candidate in universe {
                assert_eq!(
                    matches_member_patterns(candidate, &owned),
                    walked.contains(candidate),
                    "lexical matching disagreed with the walk for {patterns:?} \
                     on {candidate}; the walk saw {walked:?}"
                );
            }
        }
    }

    /// Case is asserted LEXICALLY rather than through the walk, on
    /// purpose: macOS ships a case-insensitive volume by default while CI
    /// runs on Linux, so a filesystem fixture would make the walk's answer
    /// a property of the volume rather than of the pattern language, and
    /// the comparison would mean different things on the two.
    ///
    /// What is pinned here is the pattern language, which is case-sensitive.
    #[test]
    fn member_matching_is_case_sensitive() {
        let patterns = vec!["packages/*".to_string()];
        assert!(
            matches_member_patterns("packages/app", &patterns),
            "the exact spelling must match"
        );
        let shouty = vec!["PACKAGES/*".to_string()];
        assert!(
            !matches_member_patterns("packages/app", &shouty),
            "a differently-cased pattern must not match"
        );
    }

    /// An in-root `normal/..` pair collapses; a leading `..` does not.
    ///
    /// Asserted lexically rather than through the walk because the two
    /// render in different frames, which is the whole point. npm accepts
    /// `packages/../apps/*`, discovers `apps/a` and keys it `apps/a` in
    /// the lockfile, so the matcher has to answer for `apps/a` — whereas
    /// the walk hands its caller an absolute path that `pathdiff` renders
    /// back as `packages/../apps/a`. Comparing those two spellings would
    /// be testing the rendering, not the membership question the npm
    /// reader actually asks.
    #[test]
    fn in_root_parent_components_collapse_but_leading_ones_do_not() {
        assert!(
            matches_member_patterns("apps/a", &["packages/../apps/*".to_string()]),
            "npm keys this member `apps/a`; not collapsing the `..` dropped a real importer"
        );
        assert!(
            !matches_member_patterns("apps/a", &["../apps/*".to_string()]),
            "a leading `..` points outside the project and must not collapse into `apps/*`"
        );
    }

    #[test]
    fn finds_packages_from_pnpm_workspace_yaml() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        );
        write(&dir.path().join("packages/a/package.json"), "{}");
        write(&dir.path().join("packages/b/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["a", "b"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn falls_back_to_package_json_workspaces_array() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"name":"root","workspaces":["apps/*","packages/*"]}"#,
        );
        write(&dir.path().join("apps/example/package.json"), "{}");
        write(&dir.path().join("packages/ui/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["example", "ui"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn falls_back_to_package_json_workspaces_object() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"name":"root","workspaces":{"packages":["apps/*"]}}"#,
        );
        write(&dir.path().join("apps/example/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["example"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn expands_brace_workspace_patterns() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"workspaces":["{apps,packages}/{web,lib}","!{apps,packages}/excluded/**"]}"#,
        );
        write(&dir.path().join("apps/web/package.json"), "{}");
        write(&dir.path().join("packages/lib/package.json"), "{}");
        write(
            &dir.path().join("packages/excluded/example/package.json"),
            "{}",
        );

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["lib", "web"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn confined_discovery_rejects_parent_relative_patterns() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - '../packages/**'\n",
        );

        let err = find_workspace_packages_with_options(
            dir.path(),
            WorkspaceDiscoveryOptions::confined_to_root(),
        )
        .unwrap_err();

        assert!(matches!(err, Error::Parse(_, _)));
        assert!(err.to_string().contains("cannot escape the workspace root"));
    }

    #[test]
    fn confined_discovery_validates_expanded_brace_alternatives() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"workspaces":["{../outside,packages}/*"]}"#,
        );

        let err = find_workspace_packages_with_options(
            dir.path(),
            WorkspaceDiscoveryOptions::confined_to_root(),
        )
        .unwrap_err();

        assert!(matches!(err, Error::Parse(_, _)));
        assert!(err.to_string().contains("../outside/*"));
        assert!(err.to_string().contains("cannot escape the workspace root"));
    }

    #[cfg(unix)]
    #[test]
    fn confined_discovery_rejects_symlinks_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        write(
            &workspace.join("package.json"),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(&outside.join("package.json"), "{}");
        std::fs::create_dir_all(workspace.join("packages")).unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("packages/linked")).unwrap();

        let err = find_workspace_packages_with_options(
            &workspace,
            WorkspaceDiscoveryOptions::confined_to_root(),
        )
        .unwrap_err();

        assert!(matches!(err, Error::Parse(_, _)));
        assert!(err.to_string().contains("resolves outside"));
    }

    #[cfg(unix)]
    #[test]
    fn confined_discovery_returns_the_validated_canonical_path() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let package = workspace.join("packages/app");
        let link = workspace.join("aliases/app");
        let outside = dir.path().join("outside");
        write(
            &workspace.join("package.json"),
            r#"{"workspaces":["aliases/*"]}"#,
        );
        write(&package.join("package.json"), "{}");
        write(&outside.join("package.json"), "{}");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&package, &link).unwrap();

        let found = find_workspace_packages_with_options(
            &workspace,
            WorkspaceDiscoveryOptions::confined_to_root(),
        )
        .unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert_eq!(found, vec![package.canonicalize().unwrap()]);
        assert_ne!(found, vec![link.canonicalize().unwrap()]);
    }

    #[test]
    fn empty_workspace_yaml_remains_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("pnpm-workspace.yaml"), "packages: []\n");
        write(
            &dir.path().join("package.json"),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(&dir.path().join("packages/app/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn yaml_wins_when_both_present() {
        // If pnpm-workspace.yaml defines packages, the fallback to
        // package.json#workspaces is not consulted — pnpm-style
        // projects treat yaml as source of truth.
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'from-yaml/*'\n",
        );
        write(
            &dir.path().join("package.json"),
            r#"{"name":"root","workspaces":["from-json/*"]}"#,
        );
        write(&dir.path().join("from-yaml/y/package.json"), "{}");
        write(&dir.path().join("from-json/j/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(names(found), ["y"].iter().map(|s| s.to_string()).collect());
    }

    #[test]
    fn negation_patterns_exclude_matched_directories() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!**/example/**'\n  - '!**/test/**'\n",
        );
        write(&dir.path().join("packages/keep/package.json"), "{}");
        write(&dir.path().join("packages/example/package.json"), "{}");
        write(&dir.path().join("packages/test/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["keep"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn negation_pattern_excludes_exact_path() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!packages/legacy'\n",
        );
        write(&dir.path().join("packages/keep/package.json"), "{}");
        write(&dir.path().join("packages/legacy/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["keep"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn negation_excluding_everything_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!packages/*'\n",
        );
        write(&dir.path().join("packages/a/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn negation_pattern_order_does_not_matter() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - '!**/example/**'\n  - 'packages/*'\n",
        );
        write(&dir.path().join("packages/keep/package.json"), "{}");
        write(&dir.path().join("packages/example/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["keep"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn negation_filters_recursive_positive_glob() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/**'\n  - '!**/test/**'\n",
        );
        write(&dir.path().join("packages/a/package.json"), "{}");
        write(&dir.path().join("packages/a/test/package.json"), "{}");
        write(&dir.path().join("packages/b/sub/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["a", "sub"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn negation_does_not_falsely_match_underscore_dirs() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!**/_'\n",
        );
        write(&dir.path().join("packages/keep/package.json"), "{}");
        write(&dir.path().join("packages/_/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        let kept = names(found);
        assert!(
            kept.contains("keep"),
            "underscore-targeted negation must not exclude unrelated dirs; got {kept:?}"
        );
        assert!(
            !kept.contains("_"),
            "literal-underscore directory must still be excluded; got {kept:?}"
        );
    }

    #[test]
    fn an_unclosed_bracket_is_literal_text() {
        let dir = tempfile::tempdir().unwrap();
        for member in ["a", "[b"] {
            write(
                &dir.path()
                    .join("packages")
                    .join(member)
                    .join("package.json"),
                "{}",
            );
        }
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!packages/[b'\n",
        );
        assert_eq!(
            names(find_workspace_packages(dir.path()).unwrap()),
            ["a".to_string()].into()
        );
    }

    #[test]
    fn the_walk_lists_only_directories_a_pattern_can_reach() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"workspaces":["packages/*","{apps,tools}/*","libs/**","./docs"]}"#,
        );
        for path in [
            "packages/a",
            "apps/web",
            "tools/cli",
            "libs/x/y",
            "docs",
            "unlisted/z",
            "target/debug/deps",
        ] {
            write(&dir.path().join(path).join("package.json"), "{}");
        }
        LISTED.take();
        assert_eq!(
            names(find_workspace_packages(dir.path()).unwrap()),
            ["a", "web", "cli", "y", "docs"].map(String::from).into()
        );
        let listed: BTreeSet<String> = LISTED
            .take()
            .iter()
            .map(|listed| relative_key(listed, dir.path()))
            .collect();
        assert_eq!(
            listed,
            ["packages", "apps", "tools", "libs", "libs/x", "libs/x/y"]
                .map(String::from)
                .into()
        );
    }

    #[test]
    fn missing_package_json_without_yaml_is_empty_not_error() {
        let dir = tempfile::tempdir().unwrap();
        let found = find_workspace_packages(dir.path()).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn package_json_without_workspaces_field_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("package.json"), r#"{"name":"solo"}"#);
        let found = find_workspace_packages(dir.path()).unwrap();
        assert!(found.is_empty());
    }

    /// Real projects (opencode, for one) list both a glob and an
    /// explicit nested path that the glob already matches. Without
    /// dedup, `link_workspace` later symlinks the same workspace dep
    /// twice into a downstream importer's `node_modules` and fails
    /// with EEXIST on the second write.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_member_needs_a_pattern_that_reaches_it_by_name() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("packages/b/package.json"), "{}");
        std::fs::create_dir(dir.path().join("links")).unwrap();
        std::os::unix::fs::symlink("../packages/b", dir.path().join("links/b")).unwrap();
        for (pattern, member) in [
            ("links/*", "links/b"),
            ("links/b", "links/b"),
            // Through a link, `**` would list `packages/b` a second time.
            ("**", "packages/b"),
        ] {
            write(
                &dir.path().join("package.json"),
                &format!(r#"{{"workspaces":["{pattern}"]}}"#),
            );
            assert_eq!(
                find_workspace_packages(dir.path()).unwrap(),
                [dir.path().join(member)],
                "{pattern}"
            );
        }
    }

    #[test]
    fn overlapping_patterns_dedupe_matched_packages() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"name":"root","workspaces":["packages/*","packages/slack","packages/sdk/js"]}"#,
        );
        write(&dir.path().join("packages/slack/package.json"), "{}");
        write(&dir.path().join("packages/sdk/js/package.json"), "{}");
        write(&dir.path().join("packages/other/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        // slack is matched by both `packages/*` and the explicit
        // `packages/slack`; must appear exactly once.
        let slack_count = found
            .iter()
            .filter(|p| p.ends_with("packages/slack"))
            .count();
        assert_eq!(slack_count, 1, "slack appeared {slack_count} times");
        // Nested-path entries (`packages/sdk/js`) that a simple
        // `packages/*` glob would NOT match still show up via the
        // explicit pattern.
        assert_eq!(
            names(found),
            ["js", "other", "slack"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
    }

    #[test]
    fn recursive_glob_skips_node_modules_subtrees() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/**/*'\n",
        );
        write(&dir.path().join("packages/a/package.json"), "{}");
        write(&dir.path().join("packages/nested/b/package.json"), "{}");
        write(
            &dir.path()
                .join("packages/a/node_modules/not-a-workspace/package.json"),
            "{}",
        );

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["a", "b"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn recursive_glob_with_mid_component_wildcard_uses_parent_root() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/prefix-*/**/*'\n",
        );
        write(&dir.path().join("packages/prefix-a/pkg/package.json"), "{}");
        write(
            &dir.path().join("packages/prefix-b/nested/app/package.json"),
            "{}",
        );
        write(&dir.path().join("packages/other/nope/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(
            names(found),
            ["app", "pkg"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn parent_relative_recursive_glob_finds_siblings() {
        // pnpm/test/monorepo/index.ts:996 — `pnpm-workspace.yaml`
        // sits in `monorepo/workspace/` and `packages: ['../**']`
        // sweeps every sibling under `monorepo/`. Aube anchors the
        // walker via the literal prefix so the recursion drops out
        // to the parent dir and `pathdiff` renders the relative
        // import key correctly.
        let dir = tempfile::tempdir().unwrap();
        let workspace_root = dir.path().join("monorepo/workspace");
        write(&workspace_root.join("package.json"), "{}");
        write(
            &workspace_root.join("pnpm-workspace.yaml"),
            "packages:\n  - '../**'\n  - '!../store/**'\n",
        );
        write(
            &dir.path().join("monorepo/package-1/package.json"),
            r#"{"name":"package-1"}"#,
        );
        write(
            &dir.path().join("monorepo/package-2/package.json"),
            r#"{"name":"package-2"}"#,
        );
        write(
            &dir.path().join("monorepo/store/excluded/package.json"),
            r#"{"name":"excluded"}"#,
        );

        let found = find_workspace_packages(&workspace_root).unwrap();
        let canonical: BTreeSet<PathBuf> = found
            .iter()
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
            .collect();
        let monorepo = dir.path().join("monorepo").canonicalize().unwrap();
        // Both siblings discovered, `store/excluded` pruned by the
        // negation pattern. The workspace dir itself (`..`/workspace)
        // is also visited by the walker but `install/mod.rs` skips
        // the empty-rel-path importer when it builds `manifests`,
        // so we just assert it doesn't break the discovery.
        assert!(canonical.contains(&monorepo.join("package-1")));
        assert!(canonical.contains(&monorepo.join("package-2")));
        assert!(!canonical.contains(&monorepo.join("store/excluded")));
    }

    /// pnpm reads an absolute `pnpm-workspace.yaml` pattern as an absolute
    /// path, negations included, and Yarn an absolute `package.json` one.
    #[test]
    fn a_leading_slash_is_an_absolute_path() {
        // One root per case: `WorkspaceConfig::load` caches by project dir.
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("ext/shared");
        for member in ["a", "b", "deep/c"] {
            write(&shared.join(member).join("package.json"), "{}");
        }
        let base = shared.to_string_lossy().replace('\\', "/");
        for (case, patterns, want) in [
            ("star", format!("  - '{base}/*'\n"), ["a", "b"]),
            (
                "globstar",
                format!("  - '{base}/**'\n  - '!{base}/b'\n"),
                ["a", "c"],
            ),
        ] {
            let root = dir.path().join(case);
            write(&root.join("package.json"), "{}");
            write(
                &root.join("pnpm-workspace.yaml"),
                &format!("packages:\n{patterns}"),
            );
            let found = find_workspace_packages(&root).unwrap();
            assert_eq!(
                names(found),
                want.iter().map(|s| s.to_string()).collect(),
                "{patterns}"
            );
        }

        // Yarn reads a `package.json` pattern the same way.
        let root = dir.path().join("yarn");
        write(&root.join("packages/p/package.json"), "{}");
        let base = root.to_string_lossy().replace('\\', "/");
        write(
            &root.join("package.json"),
            &format!(r#"{{"workspaces":["{base}/packages/*"]}}"#),
        );
        assert_eq!(
            names(find_workspace_packages(&root).unwrap()),
            ["p".to_string()].into_iter().collect()
        );
    }

    #[test]
    fn parent_relative_glob_does_not_loop_on_self_visit() {
        // The walker re-encounters `monorepo/workspace` while
        // recursing under the parent dir. The visited set keys on
        // canonical paths so the second visit terminates instead
        // of re-walking the workspace root in an unbounded loop.
        let dir = tempfile::tempdir().unwrap();
        let workspace_root = dir.path().join("ws");
        write(&workspace_root.join("package.json"), "{}");
        write(
            &workspace_root.join("pnpm-workspace.yaml"),
            "packages:\n  - '../**'\n",
        );
        // Many siblings — without dedupe the workspace dir would
        // be re-walked from inside the parent recursion and the
        // visited set would balloon. Cap the assertion at a sane
        // upper bound rather than guessing the exact count, since
        // tempdir layout (e.g. macOS `/private/var` symlink) can
        // affect whether the workspace itself ends up in the set.
        for i in 0..20 {
            write(&dir.path().join(format!("sib-{i}/package.json")), "{}");
        }
        let found = find_workspace_packages(&workspace_root).unwrap();
        assert!(
            (20..=21).contains(&found.len()),
            "expected 20 or 21 packages (siblings + optional self), got {}",
            found.len()
        );
    }

    #[test]
    fn is_workspace_project_root_detects_yaml_only() {
        // pnpm-workspace.yaml present, packages: empty (or matches
        // nothing on disk). `find_workspace_packages` returns [] —
        // but the project IS still a workspace, and downstream
        // workspace-shaped behavior (lockfile importer pruning,
        // workspace yaml-only validation) needs to know.
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'absent/*'\n",
        );
        assert!(is_workspace_project_root(dir.path()));
        assert!(find_workspace_packages(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn a_dot_pattern_matches_hidden_directories_and_not_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"workspaces":["examples/.*/*"]}"#,
        );
        write(&dir.path().join("examples/.lab/one/package.json"), "{}");
        write(&dir.path().join("examples/shown/package.json"), "{}");
        write(&dir.path().join("www/package.json"), "{}");

        let found = find_workspace_packages(dir.path()).unwrap();
        assert_eq!(names(found), ["one".to_string()].into());
    }

    #[test]
    fn is_workspace_project_root_detects_package_json_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        );
        assert!(is_workspace_project_root(dir.path()));
    }

    #[test]
    fn is_workspace_project_root_returns_false_when_neither_marker_present() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("package.json"),
            r#"{"name":"single","version":"1.0.0"}"#,
        );
        assert!(!is_workspace_project_root(dir.path()));
    }
}
