//! Cross-crate path normalization helpers.

use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

static STANDALONE_ROOTS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// Mark `root`, an existing directory, as a project that belongs to no other:
/// a [`project_ancestors`] search from inside it does not look above it. For
/// the projects a command makes for itself (a global install, a dlx scratch
/// project), which sit wherever the user's data or temp directory is, perhaps
/// inside a workspace.
pub fn mark_standalone_root(root: &Path) {
    let canonical = std::fs::canonicalize(root).map(|path| strip_verbatim_prefix(&path));
    let mut roots = STANDALONE_ROOTS.write().expect("roots lock poisoned");
    for path in std::iter::once(root.to_path_buf()).chain(canonical) {
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
}

/// `start` and its ancestors, nearest first, as far as a search for the
/// project or workspace around `start` may look. The last one is the home
/// directory, so a command in a scratch directory never attaches to a project
/// above it, or a root marked with [`mark_standalone_root`].
///
/// Every such search goes through here. One with its own stopping rule finds
/// a different project than the rest of the command.
pub fn project_ancestors(start: &Path) -> impl Iterator<Item = &Path> {
    ancestors_through(start, crate::home::user_home())
}

/// [`project_ancestors`] with no stop at home, for config a package manager
/// reads from every directory above a project (Yarn's `.yarnrc.yml`).
pub fn config_ancestors(start: &Path) -> impl Iterator<Item = &Path> {
    ancestors_through(start, None)
}

fn ancestors_through(start: &Path, last: Option<PathBuf>) -> impl Iterator<Item = &Path> {
    let mut boundaries = STANDALONE_ROOTS
        .read()
        .expect("roots lock poisoned")
        .clone();
    boundaries.extend(last);
    let mut ended = false;
    start.ancestors().take_while(move |dir| {
        let within = !ended;
        ended = boundaries.iter().any(|boundary| boundary == dir);
        within
    })
}

/// Collapse `.` and resolvable `..` components without touching the
/// filesystem.
///
/// Unlike `canonicalize`, this does not require the path to exist and
/// does not follow symlinks. Leading `..` components that cannot be
/// collapsed are preserved.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                let prev_is_normal = out
                    .components()
                    .next_back()
                    .is_some_and(|c| matches!(c, Component::Normal(_)));
                if prev_is_normal {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// What becomes of `ch` in the name of a package's entry in a virtual store. No
/// file system takes the characters that `+` stands for.
pub fn entry_name_char(ch: char) -> char {
    match ch {
        '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '#' => '+',
        other => other,
    }
}

/// Whether `path` names something under `dir`. `path` itself is not followed, and
/// can be missing.
///
/// The folders above it are compared with `dir` as what they are, not as they
/// are spelled: one reached through a link (macOS's `/tmp`, a relocated home) or
/// by its short Windows name (`RUNNER~1`) has two spellings.
pub fn lies_under(path: &Path, dir: &Path) -> bool {
    let (path, dir) = (normalize_lexical(path), normalize_lexical(dir));
    if path.starts_with(&dir) {
        return true;
    }
    let Ok(dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    path.ancestors()
        .skip(1)
        .any(|folder| std::fs::canonicalize(folder).is_ok_and(|folder| folder == dir))
}

/// The path a dependency's specifier names, where npm and pnpm read a leading
/// `~/` as the home directory. `None` when that is unknown.
pub fn expand_home(path: &str) -> Option<PathBuf> {
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => Some(crate::home::user_home()?.join(rest)),
        None => Some(PathBuf::from(path)),
    }
}

/// A local dependency path in the form pnpm records it: forward slashes,
/// lexically normalized (`./dep`, `unused/../dep` -> `dep`), and `.` for the
/// project itself. Two spellings of one path give the same string.
pub fn normalize_dep_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    // `PathBuf` joins with `\` on Windows, so the separators are fixed after
    // normalizing as well as before.
    let path = normalize_lexical(Path::new(&path))
        .to_string_lossy()
        .replace('\\', "/");
    if path.is_empty() { ".".to_string() } else { path }
}

/// Strip a Windows `\\?\` verbatim drive prefix from `path` so callers
/// that interpolate it into a path-concatenating template (`%~dp0\{rel}`
/// in the bin-shim generator, `starts_with` ownership checks in
/// `scan_packages` / `remove_package`, `CreateDirectoryW` calls in the
/// linker) all see the plain `C:\…` form.
///
/// `\\?\UNC\server\share\…` identifies a real network share and has no
/// non-verbatim equivalent — callers that strip it would produce an
/// unresolvable drive-rooted path, so leave UNC verbatim prefixes
/// intact.
///
/// No-op on non-Windows.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\")
            && !rest.starts_with("UNC\\")
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_normalization_collapses_internal_parent_dirs() {
        assert_eq!(
            normalize_lexical(Path::new("packages/app/../../vendor")),
            PathBuf::from("vendor")
        );
    }

    #[test]
    fn lexical_normalization_preserves_leading_parent_dirs() {
        assert_eq!(
            normalize_lexical(Path::new("../vendor")),
            PathBuf::from("../vendor")
        );
    }

    #[test]
    fn a_project_search_from_a_standalone_root_stays_inside_it() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("global/install");
        let inside = root.join("node_modules/dep");
        std::fs::create_dir_all(&inside).unwrap();
        assert!(project_ancestors(&inside).any(|dir| dir == outer.path()));

        mark_standalone_root(&root);

        assert_eq!(
            project_ancestors(&inside).collect::<Vec<_>>(),
            [&inside, &root.join("node_modules"), &root]
        );
        // A caller may hold the resolved spelling of the same directory.
        let resolved = strip_verbatim_prefix(&std::fs::canonicalize(&root).unwrap());
        assert_eq!(
            project_ancestors(&resolved).collect::<Vec<_>>(),
            [&resolved]
        );
        assert_eq!(config_ancestors(&root).collect::<Vec<_>>(), [&root]);
        // Its neighbors are not affected.
        assert!(project_ancestors(&outer.path().join("global")).any(|dir| dir == outer.path()));
    }

    #[test]
    fn lexical_normalization_ignores_current_dirs() {
        assert_eq!(
            normalize_lexical(Path::new("./vendor/./pkg")),
            PathBuf::from("vendor/pkg")
        );
    }

    #[cfg(windows)]
    #[test]
    fn strips_verbatim_drive_prefix() {
        let p = Path::new(r"\\?\C:\Users\foo");
        assert_eq!(strip_verbatim_prefix(p), PathBuf::from(r"C:\Users\foo"));
    }

    #[cfg(windows)]
    #[test]
    fn preserves_verbatim_unc_share() {
        let p = Path::new(r"\\?\UNC\server\share\foo");
        assert_eq!(
            strip_verbatim_prefix(p),
            PathBuf::from(r"\\?\UNC\server\share\foo")
        );
    }

    #[cfg(windows)]
    #[test]
    fn leaves_plain_drive_path_unchanged() {
        let p = Path::new(r"C:\Users\foo");
        assert_eq!(strip_verbatim_prefix(p), PathBuf::from(r"C:\Users\foo"));
    }

    #[cfg(not(windows))]
    #[test]
    fn is_noop_on_unix() {
        let p = Path::new("/home/foo");
        assert_eq!(strip_verbatim_prefix(p), PathBuf::from("/home/foo"));
    }
}
