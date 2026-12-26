//! In-place editor for `.npmrc` files.
//!
//! `aube login` / `aube logout` need to set or remove single keys in the
//! user's `~/.npmrc` without disturbing the rest of the file. The registry
//! crate already has a *reader* (`NpmConfig::load`) which collapses the
//! file into a typed struct — that's lossy for rewriting (comments,
//! ordering, env-var placeholders all get thrown away). This module keeps
//! the raw lines verbatim and only mutates matching `key=value` entries.
//!
//! Lines are read and written through [`aube_npmrc`], the same grammar every
//! reader applies, so a value that holds `#`, `;` or `=` reads back as set.

use crate::diagnostic::IntoDiagnostic;
use aube_registry::config::{NpmConfig, normalize_registry_url_pub, registry_uri_key_pub};
use miette::{Context, miette};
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
    /// the original `~/.npmrc` intact rather than truncated (which
    /// would silently wipe every stored auth token).
    pub fn save(&self, path: &Path) -> miette::Result<()> {
        // The user file holds settings and credentials for every project, so it
        // is a persistent user location the host guard sees; a project's own
        // `.npmrc` is not.
        if user_npmrc_path().is_ok_and(|user| user == path) {
            aube_util::host_guard::check_persistent_write(path, "user .npmrc")
                .map_err(|refusal| miette!("{refusal}"))?;
        }
        let write_path = symlink_target_or_self(path).into_diagnostic()?;
        aube_util::fs_atomic::atomic_write(&write_path, self.render().as_bytes())
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to write {}", write_path.display()))?;
        // .npmrc commonly holds _authToken values. Default umask
        // leaves the file at 0644 after the rename, readable by every
        // other user on a shared host. Force 0600 so only the owner
        // can read the token back.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) =
                std::fs::set_permissions(&write_path, std::fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_TOKEN_CHMOD_FAILED,
                    "failed to chmod 0600 {}: {e}. File may be world-readable, check filesystem permissions",
                    write_path.display()
                );
            }
        }
        Ok(())
    }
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

/// `~/.npmrc`, or an error if we can't locate the user's home directory.
///
/// Reads HOME first (every Unix, and POSIX-compat Windows toolchains
/// that set it). Falls back to USERPROFILE on Windows since vanilla
/// Windows does not set HOME. Old code was HOME-only, so `aube login`
/// on a native Windows shell errored out with "$HOME is not set"
/// instead of using C:\Users\<user>\.npmrc. Same issue would make
/// `aube logout` fail and `aube config` never find the user file.
pub fn user_npmrc_path() -> miette::Result<PathBuf> {
    let home = read_home_env().ok_or_else(|| {
        miette!("could not locate home directory. set HOME or USERPROFILE to point at ~/.npmrc")
    })?;
    Ok(home.join(".npmrc"))
}

fn read_home_env() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("HOME") {
        return Some(PathBuf::from(h));
    }
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("USERPROFILE") {
            return Some(PathBuf::from(p));
        }
    }
    None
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
