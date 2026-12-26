//! Cross-crate path normalization helpers.

use std::borrow::Cow;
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

/// `name`, a file name from an archive, in the spelling that Windows can store.
///
/// Windows has no `:`, `?`, `*`, `"`, `<`, `>`, `|` or control character in a name. Each
/// becomes its stand-in in the private use area, as in npm, Bun, Cygwin and WSL. That
/// also keeps `index.js:x` from being a hidden stream of `index.js`.
// @lat: [[research/windows-file-names#File names that Windows has no room for]]
pub fn windows_file_name(name: &str) -> Cow<'_, str> {
    let forbidden = |c: char| {
        matches!(
            c,
            '\u{1}'..='\u{1f}' | ':' | '?' | '*' | '"' | '<' | '>' | '|'
        )
    };
    if !name.contains(forbidden) {
        return Cow::Borrowed(name);
    }
    let stored = |c| match char::from_u32(0xf000 + c as u32) {
        Some(stand_in) if forbidden(c) => stand_in,
        _ => c,
    };
    Cow::Owned(name.chars().map(stored).collect())
}

/// Whether Windows opens something else for `path`, which is relative and has forward
/// slashes: the device `AUX` for `lib/aux.js`, and `lib` for `lib.`.
fn windows_rewrites(path: &str) -> bool {
    path.split('/').any(|name| {
        let stem = name.split('.').next().unwrap_or(name).trim_end();
        let is = |device: &str| stem.eq_ignore_ascii_case(device);
        let port = stem.split_at_checked(3).is_some_and(|(kind, number)| {
            let mut number = number.chars();
            ["com", "lpt"].iter().any(|k| kind.eq_ignore_ascii_case(k))
                && matches!(
                    number.next(),
                    Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
                )
                && number.next().is_none()
        });
        name.ends_with(['.', ' '])
            || port
            || ["con", "prn", "aux", "nul", "conin$", "conout$"]
                .into_iter()
                .any(is)
    })
}

/// `dir` in the spelling under which Windows takes every name as it is (`\\?\C:\…`).
///
/// For code that walks the files of a package, which can be called `aux.js` or `lib.`.
/// Other systems take every name as it is anyway.
pub fn with_literal_names(dir: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Ok(full) = std::path::absolute(dir) {
        use std::ffi::OsString;
        use std::path::Prefix;

        let mut parts = full.components();
        let prefix = match parts.next() {
            Some(Component::Prefix(prefix)) => Some(prefix.kind()),
            _ => None,
        };
        match prefix {
            Some(Prefix::Disk(_)) => {
                let mut literal = OsString::from(r"\\?\");
                literal.push(&full);
                return Cow::Owned(literal.into());
            }
            Some(Prefix::UNC(server, share)) => {
                let mut literal = OsString::from(r"\\?\UNC\");
                literal.push(server);
                literal.push(r"\");
                literal.push(share);
                literal.push(parts.as_path());
                return Cow::Owned(literal.into());
            }
            _ => {}
        }
    }
    Cow::Borrowed(dir)
}

/// The spelling of `dir` to write the files `names` under, which are relative and have
/// forward slashes: [`with_literal_names`] where one of them needs it.
pub fn dir_for_files<'a, 'n>(
    dir: &'a Path,
    names: impl IntoIterator<Item = &'n String>,
) -> Cow<'a, Path> {
    if cfg!(windows) && names.into_iter().any(|name| windows_rewrites(name)) {
        with_literal_names(dir)
    } else {
        Cow::Borrowed(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_windows_forbids_gets_the_stand_ins_of_npm_and_bun() {
        assert_eq!(
            windows_file_name("package-json:v.d.ts"),
            "package-json\u{f03a}v.d.ts"
        );
        assert_eq!(
            windows_file_name("\t\"*<>?|"),
            "\u{f009}\u{f022}\u{f02a}\u{f03c}\u{f03e}\u{f03f}\u{f07c}"
        );
        assert!(matches!(
            windows_file_name("größe [id] 100%.js"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn device_names_and_names_ending_in_a_dot_or_space_need_a_literal_path() {
        for path in [
            "aux",
            "lib/aux.js",
            "AUX/a.js",
            "con.d.ts",
            "nul .txt",
            "com1.js",
            "LPT9",
            "com\u{b2}.js",
            "conin$",
            "lib./a.js",
            "a ",
        ] {
            assert!(windows_rewrites(path), "{path}");
        }
        for path in [
            "auxiliary.js",
            "lib/com.js",
            "com10.js",
            "console.js",
            "a.aux",
            ".nul",
            "x\u{b2}",
        ] {
            assert!(!windows_rewrites(path), "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_literal_path_keeps_the_place() {
        for (dir, literal) in [
            (r"C:\Users\me", r"\\?\C:\Users\me"),
            ("C:/Users/me/../you", r"\\?\C:\Users\you"),
            (r"\\server\share\app", r"\\?\UNC\server\share\app"),
            (r"\\?\C:\Users\me", r"\\?\C:\Users\me"),
        ] {
            assert_eq!(with_literal_names(Path::new(dir)).as_os_str(), literal);
        }
    }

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
