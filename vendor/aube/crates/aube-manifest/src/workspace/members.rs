//! Which projects a workspace is made of, by its patterns.

use super::WorkspaceRule;
use aube_util::path_glob::{Dots, PathGlob, expand_braces};
use std::path::Path;

/// The workspace's package patterns, from `pnpm-workspace.yaml` (or its
/// aube equivalent) when one exists, else `package.json#workspaces`.
pub fn workspace_patterns(root: &Path) -> Result<Vec<String>, crate::Error> {
    match WorkspaceRule::reading() {
        rule if rule.is_ignored() => Ok(Vec::new()),
        rule => rule.patterns(root),
    }
}

impl WorkspaceRule {
    fn patterns(self, root: &Path) -> Result<Vec<String>, crate::Error> {
        if let Some(yaml) = self.yaml(root) {
            return super::config::packages_in(root, yaml);
        }
        let path = root.join("package.json");
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let workspaces = crate::PackageJson::from_path(&path)?.workspaces;
        let patterns = workspaces.as_ref().map_or(&[][..], |it| it.patterns());
        Ok(match self.exclusions {
            true => patterns.to_vec(),
            false => yarn_1_patterns(patterns),
        })
    }

    /// Whether the workspace at `root` lists the project at `project`, a directory
    /// inside it. `package.json` files that can't be read say nothing, and whatever
    /// loads them for their content reports them.
    pub(super) fn lists_project(self, root: &Path, project: &Path) -> bool {
        let Ok(patterns) = self.patterns(root) else {
            return true;
        };
        let path = relative_key(project, root);
        if path.split('/').any(|component| component == "node_modules") {
            return false;
        }
        let patterns: Vec<_> = patterns
            .iter()
            .flat_map(|raw| member_patterns(raw))
            .collect();
        let named_by = |negated: bool| {
            let mut patterns = patterns.iter().filter(|it| it.negated == negated);
            patterns.any(|it| it.names(project, root))
        };
        named_by(false) && !named_by(true)
    }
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
/// Matches as the discovery walk does, through [`MemberPattern`]: braces
/// expand first, a `!` prefix negates, and a match needs some positive
/// pattern and no negative one.
pub fn matches_member_patterns(path: &str, patterns: &[String]) -> bool {
    // The walk never enters a `node_modules`, so no path under one is ever a
    // member however well it matches.
    if path.split('/').any(|component| component == "node_modules") {
        return false;
    }
    let mut matched = false;
    for pattern in patterns.iter().flat_map(|raw| member_patterns(raw)) {
        if !pattern.matches(path) {
            continue;
        }
        if pattern.negated {
            return false;
        }
        matched = true;
    }
    matched
}

/// One member pattern: a `workspaces` or `packages:` entry, its `!` taken off
/// and one of its brace alternatives normalized.
///
/// pnpm (micromatch over tinyglobby) and npm (glob) select a member by its
/// manifest, `<pattern>/package.json`, so a `**` matches no directory as well
/// as many (`packages/**` names `packages` itself, `packages/**/__tests__/**`
/// a `__tests__` directory). A wildcard skips dot directories, except in a
/// negation, which pnpm matches with `dot: true`.
pub struct MemberPattern {
    pub negated: bool,
    /// Written from the filesystem root rather than from the workspace's.
    pub absolute: bool,
    /// The alternative as written, before it was normalized.
    pub written: String,
    pub glob: PathGlob,
}

/// Whether a member pattern takes packages out: `!(a|b)` opens an extended glob, and
/// is no negation.
fn excludes(pattern: &str) -> bool {
    pattern.starts_with('!') && !pattern.starts_with("!(")
}

/// The member patterns Yarn 1 goes by. It reads no exclusion: the packages that one
/// takes out for every other package manager are projects to it.
pub fn yarn_1_patterns(patterns: &[String]) -> Vec<String> {
    let kept = patterns.iter().filter(|pattern| !excludes(pattern));
    kept.cloned().collect()
}

pub fn member_patterns(raw: &str) -> impl Iterator<Item = MemberPattern> {
    let negated = excludes(raw);
    let pattern = &raw[usize::from(negated)..];
    // npm reads `packages\*` as `packages/*`, on every system. pnpm names no
    // member by it, which no workspace can mean. Both read `[!a]` as `[^a]`,
    // which a `--filter` does not.
    expand_braces(&pattern.replace('\\', "/").replace("[!", "[^"))
        .into_iter()
        .map(move |written| MemberPattern {
            negated,
            // On Windows `/a` is absolute to Node, and so to pnpm, but not to
            // `Path::is_absolute`.
            absolute: Path::new(&written).has_root(),
            glob: PathGlob::new(&normalize_member_pattern(&written)),
            written,
        })
}

impl MemberPattern {
    /// Whether this pattern matches `path`, written in the pattern's own frame.
    fn matches(&self, path: &str) -> bool {
        let dots = if self.negated {
            Dots::Match
        } else {
            Dots::Spelled
        };
        self.glob.is_match(path, dots)
    }

    /// Whether this pattern matches the directory `dir`: its absolute path for
    /// an absolute pattern, else as written from `project_dir`.
    pub fn names(&self, dir: &Path, project_dir: &Path) -> bool {
        self.matches(&if self.absolute {
            normalize_member_pattern(&dir.to_string_lossy().replace('\\', "/"))
        } else {
            relative_key(dir, project_dir)
        })
    }
}

/// `dir` as written from `project_dir`, `/`-separated: `packages/app`, or
/// `../sibling` for a member a parent-relative pattern reaches.
pub fn relative_key(dir: &Path, project_dir: &Path) -> String {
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
/// A leading `/` survives too: pnpm and Yarn read an absolute pattern as
/// the directories at that absolute path, wherever the workspace root is.
/// (npm alone strips it and reads the rest from the root; the
/// `package.json` patterns npm, Yarn and Bun share follow Yarn here.)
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
