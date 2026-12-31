//! `aube cat-file <hash>` — print the contents of a file from the global store.
//!
//! Takes the BLAKE3 hash the store files a file under, in hex. Writes the
//! file's bytes directly to stdout without any encoding or framing, matching
//! `pnpm cat-file`'s behavior — so piping into `cat`, `less`, `file`, or `jq`
//! works the same way.
//!
//! This is a read-only introspection command: no lockfile, no node_modules,
//! no project lock.

use crate::diagnostic::IntoDiagnostic;
use miette::miette;
use std::io::Write;

use crate::commands::open_store;

#[derive(Debug, usage_rs::Args)]
pub struct CatFileArgs {
    /// Hash of the file in hex, as `aube cat-index` prints it.
    pub hash: String,
}

pub async fn run(args: CatFileArgs) -> miette::Result<()> {
    let cwd = crate::dirs::project_root_or_cwd()?;
    let store = open_store(&cwd)?;

    let path = store.file_path_from_hex(&hex_hash(&args.hash)?);

    if !path.exists() {
        return Err(miette!(
            "no file with hash {} in store\nhelp: install the owning package first, or check the hash against `{}`",
            args.hash,
            aube_util::cmd("store path")
        ));
    }

    // `tokio::fs::read` off-loads to the blocking pool so a large store
    // file (big JS bundle, sourcemap, etc.) doesn't pin the async worker
    // thread for the duration of the read.
    let bytes = tokio::fs::read(&path)
        .await
        .into_diagnostic()
        .map_err(|e| miette!("failed to read {}: {e}", path.display()))?;

    // Write raw bytes — no line conversion, no trailing newline.
    nub_output::stdout()
        .write_all(&bytes)
        .into_diagnostic()
        .map_err(|e| miette!("failed to write to stdout: {e}"))?;

    Ok(())
}

/// The hash of a file in the store, checked before it becomes part of a path:
/// hex only, so that it can't leave the store, and long enough for the shard
/// directory. The store's names are lowercase.
pub(super) fn hex_hash(typed: &str) -> miette::Result<String> {
    if typed.starts_with(aube_store::SHA512_INTEGRITY_PREFIX) {
        return Err(miette!(
            "invalid hash: {typed}\nhelp: the store names its files by their BLAKE3 hash; `{}` prints the ones of a package",
            aube_util::cmd("cat-index")
        ));
    }
    if typed.len() < 2 || !typed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(miette!(
            "invalid hash: {typed}\nhelp: expected a hash in hex, as `{}` prints it",
            aube_util::cmd("cat-index")
        ));
    }
    Ok(typed.to_ascii_lowercase())
}
