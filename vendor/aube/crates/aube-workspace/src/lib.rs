//! Workspace support for aube.
//!
//! Reads pnpm-workspace.yaml to discover workspace packages, falling back
//! to `package.json`'s `workspaces` field (yarn/npm/bun shape) when no
//! yaml is present. Supports the `workspace:` protocol for inter-package
//! dependencies.

pub mod selector;
pub mod topo;

use std::path::{Component, Path, PathBuf};

pub use aube_manifest::workspace::WorkspaceConfig;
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
    if aube_manifest::workspace::workspace_yaml_names()
        .iter()
        .any(|name| project_dir.join(name).is_file())
    {
        return true;
    }
    package_json_workspace_patterns(project_dir)
        .map(|patterns| !patterns.is_empty())
        .unwrap_or(false)
}

/// Discover workspace package directories.
///
/// Precedence:
/// 1. `aube-workspace.yaml` / `pnpm-workspace.yaml` `packages:` (authoritative
///    when present — pnpm/aube projects keep yaml as source of truth).
/// 2. `package.json#workspaces` (yarn/npm/bun shape — array form or the
///    `{ packages: [...] }` object form).
pub fn find_workspace_packages(project_dir: &Path) -> Result<Vec<PathBuf>, Error> {
    find_workspace_packages_with_options(project_dir, WorkspaceDiscoveryOptions::default())
}

/// The workspace's package patterns, from `pnpm-workspace.yaml` (or its
/// aube equivalent) when one exists, else `package.json#workspaces`.
pub(crate) fn workspace_patterns(project_dir: &Path) -> Result<Vec<String>, Error> {
    if aube_manifest::workspace::workspace_yaml_existing(project_dir).is_some() {
        let config = WorkspaceConfig::load(project_dir).map_err(|e| match e {
            aube_manifest::Error::Io(p, e) => Error::Io(p, e),
            aube_manifest::Error::YamlParse(p, e) | aube_manifest::Error::YamlEdit(p, e) => {
                Error::Parse(p, e)
            }
            aube_manifest::Error::Parse(pe) => Error::ParseDiag(pe),
        })?;
        return Ok(config.packages);
    }
    package_json_workspace_patterns(project_dir)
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
    let config = WorkspaceConfig::load(project_dir).map_err(|e| match e {
        aube_manifest::Error::Io(p, e) => Error::Io(p, e),
        aube_manifest::Error::YamlParse(p, e) | aube_manifest::Error::YamlEdit(p, e) => {
            Error::Parse(p, e)
        }
        aube_manifest::Error::Parse(pe) => Error::ParseDiag(pe),
    })?;

    let workspace_yaml = aube_manifest::workspace::workspace_yaml_existing(project_dir);
    let patterns: Vec<String> = if workspace_yaml.is_some() {
        config.packages.clone()
    } else {
        package_json_workspace_patterns(project_dir)?
    };

    if patterns.is_empty() {
        return Ok(vec![]);
    }

    let definition_path = workspace_yaml.unwrap_or_else(|| project_dir.join("package.json"));
    let confined_root = (options.boundary == WorkspaceBoundary::ConfinedToRoot)
        .then(|| {
            project_dir
                .canonicalize()
                .map_err(|error| Error::Io(project_dir.to_path_buf(), error))
        })
        .transpose()?;
    let mut neg_matchers = Vec::new();
    let mut positives = Vec::new();
    for raw in &patterns {
        let (negated, pattern) = raw
            .strip_prefix('!')
            .map_or((false, raw.as_str()), |pattern| (true, pattern));
        for expanded in expand_braces(pattern) {
            validate_workspace_pattern(&definition_path, &expanded, options.boundary)?;
            if negated {
                let matcher = member_glob(&expanded)
                    .map_err(|e| Error::Parse(definition_path.clone(), e.to_string()))?;
                neg_matchers.push((matcher, expanded));
            } else {
                positives.push(expanded);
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
    let mut seen = std::collections::HashSet::new();
    let mut packages = Vec::new();
    for pattern in &positives {
        for pkg_dir in expand_workspace_pattern(project_dir, &definition_path, pattern)? {
            // Each negation matches in its own frame: `../sibling` as written
            // from `project_dir` for a relative one, the absolute path for an
            // absolute one.
            if neg_matchers.iter().any(|(matcher, negation)| {
                member_glob_matches(matcher, &member_key(&pkg_dir, project_dir, negation), true)
            }) {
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
        && (Path::new(pattern).is_absolute()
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

/// Does `path` name a workspace member under `patterns`?
///
/// `path` is project-root-relative with `/` separators — the spelling an
/// importer key already uses. Purely lexical: no filesystem access, so a
/// caller holding only a lockfile and a manifest can ask the question.
///
/// This exists because a `package-lock.json` CANNOT answer it. npm keys
/// both a workspace member (`packages/app`) and a local directory
/// dependency (`vendor/local`) as a bare path carrying `name`/`version`,
/// and either may hold a root `node_modules/<name>` link record — a root
/// importer's own `file:./dep` is indistinguishable from a member by
/// shape alone. The manifest's `workspaces` patterns are the only real
/// source of truth, so the reader matches against them here rather than
/// guessing from the lockfile.
///
/// Matches as the discovery walk does for `package.json` patterns, through
/// [`member_glob`]: braces expand first, a `!` prefix negates, and a match
/// needs some positive pattern and no negative one.
pub fn matches_member_patterns(path: &str, patterns: &[String]) -> bool {
    // Both discovery branches skip `node_modules` outright, so no path
    // under one is ever a member however well it matches.
    if path.split('/').any(|component| component == "node_modules") {
        return false;
    }
    let mut matched = false;
    for raw in patterns {
        let raw = npm_member_pattern(raw);
        let (negated, pattern) = raw
            .strip_prefix('!')
            .map_or((false, raw.as_str()), |p| (true, p));
        for expanded in expand_braces(pattern) {
            let hit = member_glob(&expanded).is_ok_and(|g| member_glob_matches(&g, path, negated));
            if hit && negated {
                return false;
            } else if hit {
                matched = true;
            }
        }
    }
    matched
}

/// pnpm (micromatch over tinyglobby) and npm (glob) select a member by its manifest:
/// `<dir>/package.json` must match `<pattern>/package.json`, the pattern normalised
/// first. So a `**` matches no directory as well as many (`packages/**` names
/// `packages` itself, `packages/**/__tests__/**` a `__tests__` directory), a `*` stays
/// within one directory, and a wildcard skips dot directories, except in a negation,
/// which pnpm matches with `dot: true`. The `glob` crate needs a `**` to consume a
/// directory when it ends a pattern, which the appended manifest name sidesteps.
fn member_glob(pattern: &str) -> Result<glob::Pattern, glob::PatternError> {
    glob::Pattern::new(&manifest_path(&normalize_member_pattern(pattern)))
}

fn member_glob_matches(glob: &glob::Pattern, dir: &str, negated: bool) -> bool {
    glob.matches_with(
        &manifest_path(dir),
        glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: !negated,
        },
    )
}

fn manifest_path(dir: &str) -> String {
    if dir.is_empty() {
        "package.json".to_string()
    } else {
        format!("{dir}/package.json")
    }
}

/// `dir` as written from `project_dir`, `/`-separated: `packages/app`, or
/// `../sibling` for a member a parent-relative pattern reaches.
fn relative_key(dir: &Path, project_dir: &Path) -> String {
    pathdiff::diff_paths(dir, project_dir)
        .unwrap_or_else(|| dir.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}

/// Render a workspace pattern in the same frame as a lockfile importer
/// key: no `.` components, no empty ones, no trailing slash, and an
/// in-root `normal/..` pair collapsed.
///
/// pnpm runs `path.posix.normalize` over every pattern, negations included,
/// so `./packages/**` and `!./packages/skipped` mean what they say.
///
/// Splitting on `/` is safe for glob metacharacters: `.` and `..` are only
/// ever acted on as a WHOLE component, never inside one.
///
/// A LEADING `..` has nothing to pop and must survive. The two cases are
/// genuinely different frames rather than two spellings of one: npm
/// accepts `packages/../apps/*`, discovers `apps/a` and keys it `apps/a`,
/// so failing to collapse that dropped a real importer — while `../**`
/// deliberately reaches OUTSIDE the project, and the walk renders what it
/// finds there as `../sibling`. Collapsing the first and preserving the
/// second is what keeps both answers right.
///
/// A leading `/` survives too: pnpm reads an absolute pattern as the
/// directories at that absolute path, wherever the workspace root is.
/// npm's `package.json` patterns lose it first ([`npm_member_pattern`]).
fn normalize_member_pattern(pattern: &str) -> String {
    let absolute = pattern.starts_with('/');
    let mut components: Vec<&str> = Vec::new();
    for component in pattern.split('/') {
        match component {
            "" | "." => {}
            ".." if matches!(components.last(), Some(&last) if last != "..") => {
                components.pop();
            }
            other => components.push(other),
        }
    }
    let joined = components.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// `dir` in the frame `pattern` is written in: its absolute path for an
/// absolute pattern, else as written from `project_dir`.
fn member_key(dir: &Path, project_dir: &Path, pattern: &str) -> String {
    if Path::new(pattern).is_absolute() {
        normalize_member_pattern(&dir.to_string_lossy().replace('\\', "/"))
    } else {
        relative_key(dir, project_dir)
    }
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let mut depth = 0;
    let mut open = None;
    let mut commas = Vec::new();
    for (index, character) in pattern.char_indices() {
        match character {
            '{' => {
                if depth == 0 {
                    open = Some(index);
                    commas.clear();
                }
                depth += 1;
            }
            ',' if depth == 1 => commas.push(index),
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let Some(open_index) = open else {
                        continue;
                    };
                    if commas.is_empty() {
                        open = None;
                        continue;
                    }
                    let mut boundaries = Vec::with_capacity(commas.len() + 2);
                    boundaries.push(open_index + 1);
                    boundaries.extend(commas.iter().map(|comma| comma + 1));
                    boundaries.push(index + 1);
                    return boundaries
                        .windows(2)
                        .flat_map(|window| {
                            let end = window[1] - 1;
                            let expanded = format!(
                                "{}{}{}",
                                &pattern[..open_index],
                                &pattern[window[0]..end],
                                &pattern[index + 1..]
                            );
                            expand_braces(&expanded)
                        })
                        .collect();
                }
            }
            _ => {}
        }
    }
    vec![pattern.to_string()]
}

fn expand_workspace_pattern(
    project_dir: &Path,
    definition_path: &Path,
    pattern: &str,
) -> Result<Vec<PathBuf>, Error> {
    let matcher = member_glob(pattern)
        .map_err(|e| Error::Parse(definition_path.to_path_buf(), e.to_string()))?;
    let pattern = normalize_member_pattern(pattern);
    if !pattern.contains("**") {
        return Ok(glob_workspace_pattern(project_dir, &pattern));
    }

    // The project root is never a member through a pattern.
    let is_member = |dir: &Path| {
        !relative_key(dir, project_dir).is_empty()
            && member_glob_matches(&matcher, &member_key(dir, project_dir, &pattern), false)
            && dir.join("package.json").is_file()
    };
    let root = workspace_pattern_root(project_dir, &pattern);
    // A `**` matches no directory too, so the walk's own root can be a member.
    let mut packages: Vec<PathBuf> = std::iter::once(root.clone())
        .filter(|dir| is_member(dir))
        .collect();
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            if entry.file_name() == "node_modules" {
                continue;
            }
            // Parent-relative globs (`../**`) anchor the walk above
            // `project_dir`, so the recursion can sweep back into the
            // project itself via `parent/our-project`. Dedupe by
            // canonical path to guarantee each directory is visited
            // once even when symlinks or `..` rejoin it under a new
            // name. Failing to canonicalize (race / permissions)
            // falls back to the raw path — losing dedupe but not
            // correctness.
            let dedupe_key = path.canonicalize().unwrap_or_else(|_| path.clone());
            if !visited.insert(dedupe_key) {
                continue;
            }
            stack.push(path.clone());
            if is_member(&path) {
                packages.push(path);
            }
        }
    }
    Ok(packages)
}

fn glob_workspace_pattern(project_dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let full_pattern = project_dir.join(pattern).join("package.json");
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: true,
    };
    let mut packages = Vec::new();
    if let Ok(entries) = glob::glob_with(full_pattern.to_str().unwrap_or_default(), options) {
        for entry in entries.flatten() {
            if entry.components().any(|c| c.as_os_str() == "node_modules") {
                continue;
            }
            if let Some(parent) = entry.parent() {
                packages.push(parent.to_path_buf());
            }
        }
    }
    packages
}

fn workspace_pattern_root(project_dir: &Path, pattern: &str) -> PathBuf {
    let wildcard_idx = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    let literal_prefix = &pattern[..wildcard_idx];
    // Take only the dir portion before the wildcard — e.g.
    // `packages/prefix-*/**/*` → `packages/`, not `packages/prefix-`,
    // because `prefix-` is an incomplete name segment that would
    // break `read_dir`. For `../**` the dir portion is `../`. For
    // `packages/**` it's `packages/`. For `**` it's empty.
    let dir_prefix = literal_prefix
        .rfind('/')
        .map_or("", |idx| &literal_prefix[..idx]);
    // Lexically apply the dir prefix to `project_dir` so a
    // parent-relative pattern (`../packages/**`) anchors the walk
    // above the workspace root instead of starting from it. Without
    // this the recursion would never see the parent tree's siblings
    // and `../**` patterns would silently match nothing. Lexical
    // (not canonicalized) so symlinked workspace setups behave the
    // same way they do for in-tree patterns.
    let mut anchor = PathBuf::from(project_dir);
    for component in Path::new(dir_prefix).components() {
        match component {
            Component::ParentDir => {
                anchor.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => anchor.push(name),
            // A root or prefix component replaces the anchor, so an
            // absolute pattern walks from its own absolute base.
            other => anchor.push(other.as_os_str()),
        }
    }
    anchor
}

/// Read the `workspaces` field from `<project_dir>/package.json`. Returns
/// an empty vec if the file is missing or the field is absent — a bare
/// package.json without `workspaces` is a single-package project, not an
/// error. Parse errors propagate so typos surface instead of silently
/// yielding an empty workspace.
fn package_json_workspace_patterns(project_dir: &Path) -> Result<Vec<String>, Error> {
    let path = project_dir.join("package.json");
    if !path.is_file() {
        return Ok(vec![]);
    }
    let pkg = aube_manifest::PackageJson::from_path(&path).map_err(|e| match e {
        aube_manifest::Error::Io(p, e) => Error::Io(p, e),
        aube_manifest::Error::Parse(pe) => Error::ParseDiag(pe),
        aube_manifest::Error::YamlParse(p, e) | aube_manifest::Error::YamlEdit(p, e) => {
            Error::Parse(p, e)
        }
    })?;
    Ok(pkg
        .workspaces
        .as_ref()
        .map(|w| w.patterns().iter().map(|p| npm_member_pattern(p)).collect())
        .unwrap_or_default())
}

/// A `package.json` workspace pattern as npm reads it: `@npmcli/map-workspaces`
/// strips a leading `/` and reads the pattern from the project root, where
/// pnpm reads an absolute `pnpm-workspace.yaml` pattern as an absolute path.
fn npm_member_pattern(pattern: &str) -> String {
    let rest = pattern.trim_start_matches('!');
    let bangs = &pattern[..pattern.len() - rest.len()];
    format!("{bangs}{}", rest.trim_start_matches('/'))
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
        let cases: [(&[&str], &[&str]); 13] = [
            (&["packages/**"], all),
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
    /// What is pinned here is the pattern language: every discovery path
    /// matches through `MatchOptions::new()`, which is case-SENSITIVE.
    /// `MatchOptions` also derives `Default`, whose `case_sensitive` is
    /// `false` — the crate documents the mismatch as a FIXME — so a
    /// `..Default::default()` here silently made matching insensitive and
    /// kept a differently-cased path as a phantom importer.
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
            "a differently-cased pattern must not match, as `MatchOptions::new()` would not"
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
    fn negation_with_invalid_glob_errors() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '![bad'\n",
        );
        let err = find_workspace_packages(dir.path()).unwrap_err();
        assert!(
            matches!(err, Error::Parse(_, _)),
            "expected Error::Parse, got {err:?}"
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
    /// path, negations included. npm strips the leading `/` of a
    /// `package.json` pattern and reads it from the project root.
    #[test]
    fn a_leading_slash_is_absolute_for_pnpm_and_root_relative_for_npm() {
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

        let root = dir.path().join("npm");
        write(&root.join("packages/p/package.json"), "{}");
        write(
            &root.join("package.json"),
            r#"{"workspaces":["/packages/*"]}"#,
        );
        assert_eq!(
            names(find_workspace_packages(&root).unwrap()),
            ["p".to_string()].into_iter().collect()
        );
        assert!(matches_member_patterns(
            "packages/p",
            &["/packages/*".to_string()]
        ));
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
