//! `aube patch-commit <dir>` — diff a `aube patch` edit directory
//! against its frozen source snapshot, write the unified diff to the
//! package's declared patch path (or a new file under `patches-dir`),
//! record a new `patchedDependencies` entry when needed, and re-run
//! install so the patched files land in the linked tree.
//!
//! When the snapshot is the package's original files (the normal case,
//! see `patch`), the diff is the complete patch and REPLACES the patch
//! file, as `pnpm patch-commit` does.
//!
//! The patch format is git-compatible: each per-file hunk is wrapped
//! in `diff --git a/<rel> b/<rel>` so a generated patch round-trips
//! through `git apply` as well as aube's own applier in `aube-linker`.

use crate::commands::patch::{PatchState, read_state};
use crate::diagnostic::IntoDiagnostic;
use crate::patches::{is_safe_patch_rel, read_patched_dependencies, upsert_patched_dependency};
use miette::{Result, miette};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, usage_rs::Args)]
pub struct PatchCommitArgs {
    /// Directory that `aube patch` printed.
    #[usage(arg, name = "DIR")]
    pub edit_dir: PathBuf,

    /// Directory to write a new patch file to, relative to the project root.
    ///
    /// Ignored when the dependency already has a patch file, which is updated
    /// in place.
    #[usage(long, value_name = "DIR", default = "patches")]
    pub patches_dir: PathBuf,
}

pub async fn run(args: PatchCommitArgs) -> Result<()> {
    let state = read_state(&args.edit_dir)?;
    let cwd = match state.project.clone() {
        Some(project) => project,
        None => crate::dirs::project_root()?,
    };
    std::env::set_current_dir(&cwd)
        .into_diagnostic()
        .map_err(|e| miette!("failed to change directory to {}: {e}", cwd.display()))?;
    crate::dirs::set_cwd(&cwd)?;

    let patch = build_patch(&state)?;
    if patch.is_empty() {
        return Err(miette!(
            "no changes detected between {} and {}",
            state.source_dir.display(),
            state.user_dir.display()
        ));
    }

    let key = format!("{}@{}", state.name, state.version);
    let declared = read_patched_dependencies(&cwd)?;
    let existing_rel_path = declared.get(&key);
    let had_existing_patch = existing_rel_path.is_some();
    let rel_path = existing_rel_path.cloned().unwrap_or_else(|| {
        let safe_name = state.name.replace('/', "+");
        let file_name = format!("{safe_name}@{}.patch", state.version);
        format!(
            "{}/{file_name}",
            args.patches_dir.to_string_lossy().replace('\\', "/")
        )
    });
    if !is_safe_patch_rel(&rel_path) {
        return Err(miette!(
            "refusing unsafe patch path for {key}: {rel_path:?} (absolute, UNC, or contains `..`)"
        ));
    }
    let abs_path = cwd.join(&rel_path);
    let abs_dir = abs_path
        .parent()
        .ok_or_else(|| miette!("patch path {} has no parent", abs_path.display()))?;
    std::fs::create_dir_all(abs_dir)
        .into_diagnostic()
        .map_err(|e| miette!("failed to create {}: {e}", abs_dir.display()))?;

    // Snapshot any existing patch so a recommit can be rolled back to
    // the previous content if the manifest write fails. atomic_write
    // replaces unconditionally, so without the snapshot a re-patch
    // failure would leave the manifest pointing at a path that lost
    // its old content.
    let prior_patch = match std::fs::read(&abs_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !had_existing_patch => None,
        Err(e) => {
            return Err(miette!(
                "failed to read existing patch {}: {e}",
                abs_path.display()
            ));
        }
    };

    // Invalidate freshness before mutating the patch. Declared patch
    // paths can live outside the default patches/ directory covered by
    // the settings fingerprint, and an install failure before a
    // lockfile rewrite must not leave run/exec treating old linked
    // contents as current.
    crate::state::remove_state(&cwd).map_err(|e| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_PATCH_FAILED,
            "failed to invalidate install state before updating {}: {e}",
            abs_path.display()
        )
    })?;

    // A diff taken against the original files is the whole patch, so it
    // replaces the file, and retrying after a failed edit-snapshot
    // cleanup rewrites identical bytes. A diff taken against an
    // already-patched snapshot holds only the new edits: append it, and
    // skip a retry whose hunks are already the file's tail.
    let contents = match &prior_patch {
        Some(bytes) if had_existing_patch && !state.replaces_patch => {
            let mut combined = String::from_utf8(bytes.clone())
                .into_diagnostic()
                .map_err(|e| miette!("existing patch {} is not UTF-8: {e}", abs_path.display()))?;
            if combined.ends_with(&patch) {
                None
            } else {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&patch);
                Some(combined)
            }
        }
        _ => Some(patch),
    };
    if let Some(contents) = contents {
        aube_util::fs_atomic::atomic_write(&abs_path, contents.as_bytes())
            .into_diagnostic()
            .map_err(|e| miette!("failed to write {}: {e}", abs_path.display()))?;
    }

    // Manifest write failure means the patch on disk is not
    // referenced anywhere. Restore the prior patch if there was one
    // (re-patch path), else remove the orphan.
    let manifest_path = if had_existing_patch {
        None
    } else {
        match upsert_patched_dependency(&cwd, &key, &rel_path) {
            Ok(p) => Some(p),
            Err(e) => {
                match &prior_patch {
                    Some(bytes) => {
                        if let Err(restore_err) =
                            aube_util::fs_atomic::atomic_write(&abs_path, bytes)
                        {
                            eprintln!(
                                "warning: failed to restore prior patch {}: {restore_err}; \
                                 check the patch file and manifest manually",
                                abs_path.display()
                            );
                        }
                    }
                    None => {
                        if let Err(remove_err) = std::fs::remove_file(&abs_path)
                            && remove_err.kind() != std::io::ErrorKind::NotFound
                        {
                            eprintln!(
                                "warning: failed to remove orphaned patch {}: {remove_err}; \
                                 check the patch file and manifest manually",
                                abs_path.display()
                            );
                        }
                    }
                }
                return Err(e);
            }
        }
    };

    eprintln!("Wrote {}", abs_path.display());
    if let Some(manifest_path) = manifest_path {
        let manifest_label = manifest_path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| manifest_path.display().to_string());
        eprintln!("Recorded {key} -> {rel_path} in {manifest_label}");
    } else {
        eprintln!("Updated {key} at {rel_path}");
    }

    // The patch and declaration are now committed. Drop the edit
    // snapshot before relinking so an unrelated install failure cannot
    // lead the user to recommit the same diff.
    if state.owns_state_dir {
        let _ = std::fs::remove_dir_all(&state.state_dir);
    }

    // Re-run install so the new patch is applied. We deliberately
    // avoid touching the lockfile here — the patch only changes
    // file contents, not the resolved graph.
    let opts = crate::commands::install::InstallOptions::with_mode(
        crate::commands::install::FrozenMode::Prefer,
    );
    crate::commands::install::run(opts).await?;

    Ok(())
}

/// Walk the source and user dirs in lockstep, emitting a unified
/// diff for every file that differs (including pure additions and
/// deletions). The output is a single concatenated git-style patch.
fn build_patch(state: &PatchState) -> Result<String> {
    let [source_dir, user_dir] =
        [&state.source_dir, &state.user_dir].map(|dir| aube_util::path::with_literal_names(dir));
    let mut files: BTreeSet<PathBuf> = BTreeSet::new();
    collect_files(&source_dir, &source_dir, &mut files)?;
    collect_files(&user_dir, &user_dir, &mut files)?;

    let mut out = String::new();
    for rel in files {
        let src = source_dir.join(&rel);
        let dst = user_dir.join(&rel);
        let (Some(src_text), Some(dst_text)) = (read_or_empty(&src)?, read_or_empty(&dst)?) else {
            // Either side is binary — fall back to a byte comparison
            // and warn if it changed. We can't emit a unified diff for
            // binary content, but we also don't want to abort the whole
            // commit just because the package ships a `.node` addon.
            let src_bytes = std::fs::read(&src).unwrap_or_default();
            let dst_bytes = std::fs::read(&dst).unwrap_or_default();
            if src_bytes != dst_bytes {
                eprintln!(
                    "warning: {} differs but is binary — skipping (aube can't diff binary files)",
                    rel.display()
                );
            }
            continue;
        };
        if src_text == dst_text {
            continue;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let patch = diffy::create_patch(&src_text, &dst_text);
        // Strip diffy's default `--- original` / `+++ modified` lines
        // and replace them with `a/<rel>` / `b/<rel>` so the result
        // matches git's format. Do it textually because diffy's API
        // doesn't expose header rewriting directly.
        let body = patch.to_string();
        let body = strip_default_headers(&body);
        // Match git's convention for added/deleted files: `--- /dev/null`
        // for an addition, `+++ /dev/null` for a deletion, each under a
        // `new file mode` / `deleted file mode` header. pnpm's applier
        // rejects a whole-file addition or deletion that lacks the
        // header, and the mode carries an executable bit through.
        let src_missing = !src.exists();
        let dst_missing = !dst.exists();
        let from_header = if src_missing {
            "--- /dev/null".to_string()
        } else {
            format!("--- a/{rel_str}")
        };
        let to_header = if dst_missing {
            "+++ /dev/null".to_string()
        } else {
            format!("+++ b/{rel_str}")
        };
        out.push_str(&format!("diff --git a/{rel_str} b/{rel_str}\n"));
        if src_missing {
            out.push_str(&format!("new file mode {}\n", git_file_mode(&dst)));
        } else if dst_missing {
            out.push_str(&format!("deleted file mode {}\n", git_file_mode(&src)));
        }
        out.push_str(&from_header);
        out.push('\n');
        out.push_str(&to_header);
        out.push('\n');
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// The mode git records a file with: `100755` when it is executable.
fn git_file_mode(path: &Path) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0) {
            return "100755";
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    "100644"
}

/// Read a file as UTF-8 text. Returns `Ok(Some(""))` for missing files
/// (so additions and deletions diff cleanly against an empty side),
/// `Ok(None)` for binary files (which the caller falls back to a byte
/// comparison + warning), and a hard error only for genuine I/O
/// failures the user should see.
fn read_or_empty(p: &Path) -> Result<Option<String>> {
    if !p.exists() {
        return Ok(Some(String::new()));
    }
    match std::fs::read_to_string(p) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Ok(None),
        Err(e) => Err(miette!("failed to read {}: {e}", p.display())),
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)
        .into_diagnostic()
        .map_err(|e| miette!("failed to read {}: {e}", dir.display()))?
    {
        let entry = entry
            .into_diagnostic()
            .map_err(|e| miette!("failed to read entry: {e}"))?;
        let path = entry.path();
        let ty = entry
            .file_type()
            .into_diagnostic()
            .map_err(|e| miette!("failed to stat {}: {e}", path.display()))?;
        if ty.is_symlink() {
            continue;
        }
        if ty.is_dir() {
            // Skip nested node_modules — packages may install their
            // own deps for ergonomics, and we don't want to drag those
            // into the patch.
            if path.file_name().is_some_and(|n| n == "node_modules") {
                continue;
            }
            collect_files(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.insert(rel.to_path_buf());
        }
    }
    Ok(())
}

/// Drop diffy's first two header lines (`--- original\n+++ modified\n`)
/// so we can prepend our own `a/<rel>` / `b/<rel>` headers. Diffy
/// always emits exactly those two lines first, so a simple split is
/// safe and avoids pulling in a unified-diff parser just for this.
fn strip_default_headers(s: &str) -> &str {
    let mut iter = s.splitn(3, '\n');
    let _ = iter.next();
    let _ = iter.next();
    iter.next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows opens the device `CON` for `con.js`, and `dot` for `dot.`.
    #[test]
    fn an_edit_in_a_file_that_windows_has_no_plain_name_for_is_in_the_patch() {
        let dir = tempfile::tempdir().unwrap();
        let [source_dir, user_dir] = ["source", "user"].map(|name| dir.path().join(name));
        let write = |dir: &Path, text: &str| {
            let dir = aube_util::path::with_literal_names(dir);
            std::fs::create_dir_all(dir.join("dot.")).unwrap();
            for file in ["con.js", "dot./index.js"] {
                std::fs::write(dir.join(file), text).unwrap();
            }
        };
        write(&source_dir, "old\n");
        write(&user_dir, "new\n");
        let patch = build_patch(&PatchState {
            name: "pkg".into(),
            version: "1.0.0".into(),
            project: None,
            source_dir,
            user_dir,
            state_dir: dir.path().to_path_buf(),
            owns_state_dir: true,
            replaces_patch: true,
        })
        .unwrap();
        for file in ["con.js", "dot./index.js"] {
            let header = format!("--- a/{file}\n+++ b/{file}\n@@ -1 +1 @@\n-old\n+new\n");
            assert!(patch.contains(&header), "{patch}");
        }
    }

    #[test]
    fn whole_file_additions_and_deletions_carry_git_mode_headers_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (source, user) = (dir.path().join("source"), dir.path().join("user"));
        for root in [&source, &user] {
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::write(root.join("index.js"), "module.exports = 1;\n").unwrap();
        }
        std::fs::write(source.join("gone.js"), "old\n").unwrap();
        std::fs::write(user.join("bin/cli.js"), "#!/usr/bin/env node\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(user.join("bin/cli.js"), exec).unwrap();
        }
        let state = PatchState {
            name: "pkg".into(),
            version: "1.0.0".into(),
            project: None,
            source_dir: source.clone(),
            user_dir: user.clone(),
            state_dir: dir.path().to_path_buf(),
            owns_state_dir: true,
            replaces_patch: true,
        };
        let patch = build_patch(&state).unwrap();

        let new_mode = if cfg!(unix) { "100755" } else { "100644" };
        assert!(
            patch.contains(&format!(
                "diff --git a/bin/cli.js b/bin/cli.js\nnew file mode {new_mode}\n--- /dev/null\n"
            )),
            "{patch}"
        );
        assert!(
            patch.contains(
                "diff --git a/gone.js b/gone.js\ndeleted file mode 100644\n--- a/gone.js\n"
            ),
            "{patch}"
        );

        aube_linker::apply_multi_file_patch(&source, &patch).unwrap();
        assert!(!source.join("gone.js").exists());
        assert_eq!(
            std::fs::read_to_string(source.join("bin/cli.js")).unwrap(),
            "#!/usr/bin/env node\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(source.join("bin/cli.js"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }
}
