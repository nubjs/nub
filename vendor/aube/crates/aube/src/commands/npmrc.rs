//! In-place editor for `.npmrc` files.
//!
//! `aube login` / `aube logout` need to set or remove single keys in the
//! user's `.npmrc` without disturbing the rest of the file. The registry
//! crate already has a *reader* (`NpmConfig::load`) which collapses the
//! file into a typed struct — that's lossy for rewriting (comments,
//! ordering, env-var placeholders all get thrown away). This module keeps
//! the raw lines verbatim and only mutates matching `key=value` entries.
//!
//! Lines are read and written through [`aube_npmrc`], the same grammar every
//! reader applies, so a value that holds `#`, `;` or `=` reads back as set.

use crate::diagnostic::IntoDiagnostic;
use aube_registry::config::{NpmConfig, normalize_registry_url_pub, registry_uri_key_pub};
use aube_util::fs_atomic::{atomic_write, atomic_write_private};
use miette::{Context, miette};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// Re-export of [`registry_uri_key_pub`] under the name used elsewhere
/// in aube. `login` and `logout` call this to build the
/// `//host[:port]/path/` prefix that keys `.npmrc` auth entries; the
/// canonical implementation lives in `aube-registry` so both the
/// registry client and the npmrc editor agree on the shape of the key.
pub fn registry_host_key(url: &str) -> String {
    registry_uri_key_pub(url)
}

/// Parsed-ish view of a `.npmrc`: every line is kept as written, and an
/// assignment also carries its key as npm reads it, so `set` / `remove` can
/// address it. Comments, blanks, and everything from the first `[section]`
/// header on pass through untouched: no reader takes a key there as a
/// setting, so a new one goes above it.
pub struct NpmrcEdit {
    lines: Vec<Line>,
}

enum Line {
    Raw(String),
    Entry { key: String, line: String },
}

impl Line {
    fn text(&self) -> &str {
        match self {
            Line::Raw(line) | Line::Entry { line, .. } => line,
        }
    }
}

impl NpmrcEdit {
    pub fn load(path: &Path) -> miette::Result<Self> {
        let content = if path.exists() {
            std::fs::read_to_string(path)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read {}", path.display()))?
        } else {
            String::new()
        };
        let mut in_section = false;
        let lines = aube_npmrc::lines(&content)
            .map(|line| {
                in_section |= aube_npmrc::is_section_header(line);
                match aube_npmrc::entries(line).as_slice() {
                    [(key, _)] if !in_section => Line::Entry {
                        key: key.clone(),
                        line: line.to_string(),
                    },
                    _ => Line::Raw(line.to_string()),
                }
            })
            .collect();
        Ok(Self { lines })
    }

    fn entry(key: &str, value: &str) -> Line {
        Line::Entry {
            key: key.to_string(),
            line: format!("{}={}", aube_npmrc::encode(key), aube_npmrc::encode(value)),
        }
    }

    /// Where [`Self::set`] puts a new line: above the first `[section]`.
    fn insert_index(&self) -> usize {
        let lines: Vec<&str> = self.lines.iter().map(Line::text).collect();
        aube_npmrc::setting_insert_index(&lines)
    }

    /// Set `key=value`, removing every existing entry for `key` first and
    /// adding the new one after the other settings. Removing all duplicates
    /// (rather than updating just the first) matters because `NpmConfig::apply` is
    /// last-write-wins at parse time — a stale trailing duplicate would
    /// otherwise silently override the value we just set, and a leftover
    /// `key[]=` line would turn it back into a list.
    pub fn set(&mut self, key: &str, value: &str) {
        self.remove(key);
        let at = self.insert_index();
        self.lines.insert(at, Self::entry(key, value));
    }

    /// Replace `key` with one `key[]=` line per item, the list form npm's `ini`
    /// and every pnpm major read without splitting an item on its commas.
    pub fn set_list(&mut self, key: &str, items: &[String]) {
        self.remove(key);
        let at = self.insert_index();
        let lines = items
            .iter()
            .map(|item| Self::entry(&format!("{key}[]"), item));
        self.lines.splice(at..at, lines);
    }

    /// Return every `key=value` entry in file order, decoded as every reader
    /// decodes it, with a list setting's `key[]=` lines folded into one
    /// `key[]` entry. Used by `config list` to enumerate the file, and by
    /// callers that merge into a value before [`Self::set`] replaces it.
    pub fn entries(&self) -> Vec<(String, String)> {
        aube_settings::values::fold_npmrc_lists(aube_npmrc::entries(&self.render()))
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            out.push_str(line.text());
            out.push('\n');
        }
        out
    }

    /// Remove all entries matching `key`, its `key[]=` list lines included.
    /// Returns `true` if any were removed.
    pub fn remove(&mut self, key: &str) -> bool {
        self.remove_matching(|k| k == key || aube_settings::npmrc_base_key(k) == key)
    }

    /// Remove all entries whose key satisfies `predicate`. Returns
    /// `true` if any were removed.
    pub fn remove_matching(&mut self, predicate: impl Fn(&str) -> bool) -> bool {
        let before = self.lines.len();
        self.lines.retain(|line| match line {
            Line::Entry { key: k, .. } => !predicate(k),
            Line::Raw(_) => true,
        });
        before != self.lines.len()
    }

    /// Atomically replace `path` with the current contents, following
    /// the final component when `path` is a symlink. Writes into a
    /// sibling temp file and `rename`s over the real target — on POSIX
    /// the rename is atomic, so a crash/OOM/disk-full mid-write leaves
    /// the original file intact rather than truncated (which
    /// would silently wipe every stored auth token). Only the file's
    /// owner can read it, by [`write_npmrc`].
    pub fn save(&self, path: &Path) -> miette::Result<()> {
        // The user file holds settings and credentials for every project, so it
        // is a persistent user location the host guard sees; a project's own
        // `.npmrc` is not.
        if user_npmrc_path().is_ok_and(|user| user == path) {
            aube_util::host_guard::check_persistent_write(path, "user .npmrc")
                .map_err(|refusal| miette!("{refusal}"))?;
        }
        let write_path = symlink_target_or_self(path).into_diagnostic()?;
        write_npmrc(&write_path, &self.render())?;
        aube_registry::config::reread_npmrc();
        Ok(())
    }
}

/// Write an `.npmrc` so that only its owner can read it. Where other users could read it all
/// the same, it's written as npm does, with a warning if it holds a login.
pub(super) fn write_npmrc(path: &Path, content: &str) -> miette::Result<()> {
    let written = match atomic_write_private(path, content.as_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            let entries = aube_npmrc::entries(content);
            if entries.iter().any(|(key, value)| is_login(key, value)) {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_TOKEN_CHMOD_FAILED,
                    "{} holds a login, but {e}",
                    path.display()
                );
            }
            atomic_write(path, content.as_bytes())
        }
        written => written,
    };
    // The reason goes into the message, as `nub config set` shows only that.
    written.map_err(|e| miette!("failed to write {}: {e}", path.display()))
}

/// Whether an entry holds a login: under a key of its own, or in an address.
fn is_login(key: &str, value: &str) -> bool {
    super::config::is_protected_key(key)
        || matches!(aube_util::url::without_login(value), Cow::Owned(_))
}

pub(crate) fn symlink_target_or_self(path: &Path) -> std::io::Result<PathBuf> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(path.to_path_buf());
    };
    if !meta.file_type().is_symlink() {
        return Ok(path.to_path_buf());
    }
    std::fs::canonicalize(path)
}

/// Resolve the registry URL that `login` / `logout` should act on.
/// Precedence:
/// 1. `--registry` flag.
/// 2. `--scope` → the scope's registry from merged `.npmrc` (if set).
/// 3. The default `registry` from merged `.npmrc` (falls back to npmjs).
///
/// Lives here rather than in either command module so both sides pick up
/// any future change (env-var support, `--prefix`, etc) without drifting.
pub fn resolve_registry(flag: Option<&str>, scope: Option<&str>) -> miette::Result<String> {
    if let Some(r) = flag {
        return Ok(normalize_registry_url_pub(r));
    }
    let cwd = crate::dirs::project_root_or_cwd().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let config = NpmConfig::load(&cwd);
    if let Some(scope) = scope
        && let Some(url) = config.scoped_registries.get(scope)
    {
        return Ok(url.clone());
    }
    Ok(config.registry)
}

/// The user's `.npmrc`, which is the one that the reader takes, or an error if we can't
/// locate the user's home directory.
pub fn user_npmrc_path() -> miette::Result<PathBuf> {
    aube_registry::config::user_npmrc_path().ok_or_else(|| {
        miette!("could not locate home directory. set HOME or USERPROFILE to point at ~/.npmrc")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_replaces_existing_and_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(
            &path,
            "# top comment\n\
             registry=https://registry.npmjs.org/\n\
             //registry.npmjs.org/:_authToken=old\n\
             ; trailing\n",
        )
        .unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        edit.set("//registry.npmjs.org/:_authToken", "new");
        edit.save(&path).unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# top comment"));
        assert!(after.contains("registry=https://registry.npmjs.org/"));
        assert!(after.contains("//registry.npmjs.org/:_authToken=new"));
        assert!(!after.contains("=old"));
        assert!(after.contains("; trailing"));
    }

    #[test]
    fn a_lone_carriage_return_ends_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(&path, "cafile=/old\rregistry=https://r/\r").unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        assert!(edit.remove("cafile"));
        edit.save(&path).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "registry=https://r/\n"
        );
    }

    #[test]
    fn set_and_remove_cover_the_keys_list_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(
            &path,
            "public-hoist-pattern[]=*eslint*\n\
             ca[]=pem\n\
             public-hoist-pattern[]=*prettier*\n",
        )
        .unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        edit.set("public-hoist-pattern", "*jest*");
        assert_eq!(
            edit.entries(),
            vec![
                ("ca[]".to_string(), "pem".to_string()),
                ("public-hoist-pattern".to_string(), "*jest*".to_string()),
            ]
        );
        assert!(edit.remove("ca"));
        assert_eq!(edit.entries().len(), 1);
    }

    #[test]
    fn a_set_value_reads_back_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(&path, "tag=a # note\nflag\n").unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        assert!(edit.remove("flag"));
        edit.set("registry", "https://r.example.com/#frag;x");
        edit.set("_auth", "dXNlcjpwYXNz==");
        edit.save(&path).unwrap();

        let reread = NpmrcEdit::load(&path).unwrap().entries();
        let pairs = [
            ("tag", "a"),
            ("registry", "https://r.example.com/#frag;x"),
            ("_auth", "dXNlcjpwYXNz=="),
        ];
        assert_eq!(reread, pairs.map(|(k, v)| (k.to_string(), v.to_string())));
    }

    #[test]
    fn a_setting_is_written_above_a_section_and_the_section_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(&path, "registry=https://a.example/\n[meta]\nregistry=x\n").unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        edit.set("registry", "https://b.example/");
        edit.set_list("ca", &["pem".to_string()]);
        edit.save(&path).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "registry=https://b.example/\nca[]=pem\n[meta]\nregistry=x\n"
        );
    }

    #[test]
    fn set_appends_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(&path, "registry=https://r.example.com/\n").unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        edit.set("//r.example.com/:_authToken", "tok");
        edit.save(&path).unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("//r.example.com/:_authToken=tok"));
    }

    #[test]
    fn remove_drops_matching_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(
            &path,
            "registry=https://r.example.com/\n\
             //r.example.com/:_authToken=tok\n",
        )
        .unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        assert!(edit.remove("//r.example.com/:_authToken"));
        edit.save(&path).unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("registry=https://r.example.com/"));
        assert!(!after.contains("_authToken"));
    }

    /// Saves until another thread has seen the file that a save writes first.
    #[cfg(unix)]
    #[test]
    fn nobody_else_can_open_a_login_while_it_is_saved() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(&path, format!("# {}\n", "-".repeat(8 << 20))).unwrap();
        let mut edit = NpmrcEdit::load(&path).unwrap();
        edit.set("//r.example.com/:_authToken", "tok");

        let is_over = AtomicBool::new(false);
        let mode_seen = || {
            while !is_over.load(Relaxed) {
                let files = std::fs::read_dir(dir.path()).unwrap().flatten();
                let staged = files.filter(|it| it.file_name() != ".npmrc");
                if let Some(meta) = staged.filter_map(|it| it.metadata().ok()).next() {
                    return Some(meta.permissions().mode() & 0o777);
                }
            }
            None
        };
        let seen = std::thread::scope(|scope| {
            let watcher = scope.spawn(mode_seen);
            let mut saved = Ok(());
            while saved.is_ok() && !watcher.is_finished() {
                saved = edit.save(&path);
            }
            is_over.store(true, Relaxed);
            saved.unwrap();
            watcher.join().unwrap()
        });
        assert_eq!(seen, Some(0o600));
    }

    /// `nub config set` shows the message alone, without the errors behind it.
    #[test]
    fn a_refused_save_says_why_in_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let path = file.join(".npmrc");
        let message = write_npmrc(&path, "a=b\n").unwrap_err().to_string();
        let reason = message.strip_prefix(&format!("failed to write {}: ", path.display()));
        assert!(reason.is_some_and(|it| !it.is_empty()), "{message}");
    }

    #[test]
    fn a_login_is_an_auth_key_or_an_address_with_one() {
        for (key, value, expected) in [
            ("//r.example.com/:_authToken", "tok", true),
            ("_auth", "dXNlcjpwYXNz", true),
            ("registry", "https://user:pass@r.example.com/", true),
            ("registry", "https://r.example.com/", false),
            ("minimum-release-age-exclude", "@acme/*", false),
        ] {
            assert_eq!(is_login(key, value), expected, "{key}={value}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_preserves_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-npmrc");
        let link = dir.path().join(".npmrc");
        std::fs::write(&target, "registry=https://r.example.com/\n").unwrap();
        std::os::unix::fs::symlink("real-npmrc", &link).unwrap();

        let mut edit = NpmrcEdit::load(&link).unwrap();
        edit.set("minimumReleaseAge", "2880");
        edit.save(&link).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let after = std::fs::read_to_string(&target).unwrap();
        assert!(after.contains("minimumReleaseAge=2880"));
    }

    #[cfg(unix)]
    #[test]
    fn save_preserves_symlink_chain() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-npmrc");
        let mid = dir.path().join("dotfiles-npmrc");
        let link = dir.path().join(".npmrc");
        std::fs::write(&target, "registry=https://r.example.com/\n").unwrap();
        std::os::unix::fs::symlink("real-npmrc", &mid).unwrap();
        std::os::unix::fs::symlink("dotfiles-npmrc", &link).unwrap();

        let mut edit = NpmrcEdit::load(&link).unwrap();
        edit.set("minimumReleaseAge", "2880");
        edit.save(&link).unwrap();

        for path in [&link, &mid] {
            assert!(
                std::fs::symlink_metadata(path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        let after = std::fs::read_to_string(&target).unwrap();
        assert!(after.contains("minimumReleaseAge=2880"));
    }

    #[test]
    fn remove_missing_key_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".npmrc");
        std::fs::write(&path, "registry=https://r.example.com/\n").unwrap();

        let mut edit = NpmrcEdit::load(&path).unwrap();
        assert!(!edit.remove("//r.example.com/:_authToken"));
    }

    #[test]
    fn load_nonexistent_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.npmrc");
        let mut edit = NpmrcEdit::load(&path).unwrap();
        edit.set("foo", "bar");
        edit.save(&path).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "foo=bar\n");
    }

    #[test]
    fn registry_host_key_strips_scheme() {
        assert_eq!(
            registry_host_key("https://registry.npmjs.org/"),
            "//registry.npmjs.org/"
        );
        assert_eq!(
            registry_host_key("http://localhost:4873/"),
            "//localhost:4873/"
        );
    }
}
