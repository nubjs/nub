//! `aube cache` — inspect and manage the on-disk packument metadata cache.
//!
//! Mirrors `pnpm cache`'s subcommand surface (`list`, `delete`, `view`,
//! `list-registries`) over aube's two packument cache directories:
//!
//! - `~/.cache/aube/packuments-v1/`      — abbreviated (corgi) packuments
//!   used by the resolver
//! - `~/.cache/aube/packuments-full-v1/` — full packuments used by
//!   `aube view`
//!
//! Each holds one directory per registry (`origin-<hash>`), with a file per
//! package: `<safe_name>.json`, where `/` in scoped names is replaced by
//! `__`. Its shape is `{ etag, last_modified, fetched_at, packument }`, where
//! `packument` is either a parsed `Packument` (corgi cache) or raw JSON (full
//! cache).
//!
//! This is a read-only / file-deletion command — no project lock,
//! no lockfile, no node_modules.

use crate::diagnostic::IntoDiagnostic;
use glob::Pattern;
use miette::miette;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, usage_rs::Args)]
pub struct CacheArgs {
    #[usage(subcommand)]
    pub command: CacheCommand,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum CacheCommand {
    /// Delete packages' cached metadata.
    ///
    /// Supports glob patterns; matches against the package name (e.g.
    /// `lodash`, `@babel/*`).
    Delete(DeleteArgs),
    /// List the packages with cached metadata.
    ///
    /// Optional glob filters narrow the result; with no filter every
    /// cached package is listed.
    List(ListArgs),
    /// List the registries this project uses.
    ///
    /// These are the registries that are configured now, not the ones whose
    /// metadata is in the cache.
    ListRegistries,
    /// Print the cache's directory.
    Path,
    /// Delete files that older versions left in the metadata cache.
    Prune(PruneArgs),
    /// Show a package's cached metadata.
    ///
    /// Prints a summary (versions, dist-tags, ETag, fetched-at) by
    /// default; `--json` prints everything the cache holds.
    View(ViewArgs),
}

#[derive(Debug, usage_rs::Args)]
pub struct DeleteArgs {
    /// Package names or globs, such as `react` or `@babel/*`.
    ///
    /// Glob metacharacters (`*`, `?`, `[...]`) are supported.
    #[usage(arg, required, name = "PATTERN")]
    pub patterns: Vec<String>,
}

#[derive(Debug, usage_rs::Args)]
pub struct ListArgs {
    /// Show only packages matching these names or globs.
    ///
    /// With no patterns, every cached package is printed.
    #[usage(arg, name = "PATTERN")]
    pub patterns: Vec<String>,
}

#[derive(Debug, usage_rs::Args)]
pub struct ViewArgs {
    /// Package to show.
    pub name: String,
    /// Print the package's cache files as one JSON object, by path.
    #[usage(long)]
    pub json: bool,
}

#[derive(Debug, usage_rs::Args)]
pub struct PruneArgs {
    /// Delete files older than this many days.
    #[usage(long, default_value_t = 30, default = "30")]
    pub age_days: u64,
    /// Print what would be deleted without deleting it.
    #[usage(long)]
    pub dry_run: bool,
}

pub async fn run(args: CacheArgs) -> miette::Result<()> {
    match args.command {
        CacheCommand::List(a) => list(a),
        CacheCommand::Delete(a) => delete(a),
        CacheCommand::Prune(a) => prune(a),
        CacheCommand::View(a) => view(a),
        CacheCommand::ListRegistries => list_registries(),
        CacheCommand::Path => path(),
    }
}

fn path() -> miette::Result<()> {
    let cwd = super::metadata_cache_anchor()?;
    println!("{}", super::resolved_cache_dir(&cwd).display());
    Ok(())
}

/// Both packument cache directories. Returned in a fixed order so
/// list/delete output is deterministic. Either or both may be missing
/// if the user has never run a command that populates them.
fn cache_dirs() -> Vec<(&'static str, PathBuf)> {
    vec![
        ("corgi", super::packument_cache_dir()),
        ("full", super::packument_full_cache_dir()),
    ]
}

/// Reverse the `safe_name` encoding used when writing cache files:
/// `/` is mapped to `__` in non-scoped names, but only the first `__`
/// of a scoped name is the scope/pkg separator (see `find_hash::split_stem`
/// for the same trick on a different filename shape).
fn decode_safe_name(stem: &str) -> String {
    if let Some(rest) = stem.strip_prefix('@')
        && let Some(sep) = rest.find("__")
    {
        return format!("@{}/{}", &rest[..sep], &rest[sep + 2..]);
    }
    stem.to_string()
}

/// Every cached package in `dir`, by name, with its file: one for each registry
/// that answered for it. A missing dir is an unprimed cache.
fn cached_files(dir: &Path) -> miette::Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    for path in dir_entries(dir)? {
        if path.is_dir() {
            files.extend(dir_entries(&path)?);
        } else {
            files.push(path);
        }
    }
    let mut named: Vec<_> = files
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| Some((decode_safe_name(path.file_stem()?.to_str()?), path)))
        .collect();
    named.sort();
    Ok(named)
}

fn dir_entries(dir: &Path) -> miette::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(miette!("failed to read {}: {e}", dir.display())),
    };
    entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|e| miette!("failed to read {}: {e}", dir.display()))
}

fn compile_patterns(raw: &[String]) -> miette::Result<Vec<Pattern>> {
    raw.iter()
        .map(|p| {
            Pattern::new(p)
                .into_diagnostic()
                .map_err(|e| miette!("invalid pattern `{p}`: {e}"))
        })
        .collect()
}

fn matches_any(name: &str, patterns: &[Pattern]) -> bool {
    patterns.is_empty() || patterns.iter().any(|p| p.matches(name))
}

fn list(args: ListArgs) -> miette::Result<()> {
    let patterns = compile_patterns(&args.patterns)?;
    let mut all = BTreeSet::new();
    for (_, dir) in cache_dirs() {
        all.extend(cached_files(&dir)?.into_iter().map(|(name, _)| name));
    }
    for name in all.iter().filter(|n| matches_any(n, &patterns)) {
        println!("{name}");
    }
    Ok(())
}

fn delete(args: DeleteArgs) -> miette::Result<()> {
    let patterns = compile_patterns(&args.patterns)?;
    let mut deleted = 0usize;
    for (_, dir) in cache_dirs() {
        for (name, path) in cached_files(&dir)? {
            if !matches_any(&name, &patterns) {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    println!("removed {}", path.display());
                    deleted += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(miette!("failed to remove {}: {e}", path.display()));
                }
            }
        }
    }
    if deleted == 0 {
        return Err(miette!("no cached packages matched the given pattern(s)"));
    }
    Ok(())
}

fn prune(args: PruneArgs) -> miette::Result<()> {
    let age = Duration::from_secs(args.age_days.saturating_mul(24 * 60 * 60));
    let (files, bytes) = match unpacked_metadata_dir() {
        Some(dir) => prune_unpacked_metadata(&dir, age, args.dry_run)
            .into_diagnostic()
            .map_err(|e| miette!("failed to prune {}: {e}", dir.display()))?,
        None => (0, 0),
    };
    let label = if args.dry_run {
        "would prune"
    } else {
        "pruned"
    };
    println!("{label} {files} file(s), {bytes} byte(s)");
    Ok(())
}

/// Where older versions unpacked the registry metadata that came with the
/// binary, one large file per release.
fn unpacked_metadata_dir() -> Option<PathBuf> {
    // They read no `cacheDir` from `.npmrc` here.
    aube_util::env::config_env("CACHE_DIR")
        .map(PathBuf::from)
        .or_else(aube_store::dirs::cache_dir)
        .map(|dir| dir.join("primer"))
}

/// Remove what older versions unpacked once it is a month old, as they did
/// themselves. One that is still in use unpacks its file again.
pub(crate) fn tidy_unpacked_metadata() {
    if let Some(dir) = unpacked_metadata_dir()
        && let Err(e) = prune_unpacked_metadata(&dir, Duration::from_secs(30 * 24 * 60 * 60), false)
    {
        tracing::debug!("failed to prune {}: {e}", dir.display());
    }
}

/// The number of files older than `age` in `dir`, and their size.
fn prune_unpacked_metadata(
    dir: &Path,
    age: Duration,
    dry_run: bool,
) -> std::io::Result<(u64, u64)> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        entries => entries?,
    };
    let (mut files, mut bytes) = (0, 0);
    for entry in entries {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if entry.path().extension().is_none_or(|ext| ext != "rkyv")
            || metadata.modified()?.elapsed().unwrap_or_default() <= age
        {
            continue;
        }
        if !dry_run {
            std::fs::remove_file(entry.path())?;
        }
        files += 1;
        bytes += metadata.len();
    }
    Ok((files, bytes))
}

fn view(args: ViewArgs) -> miette::Result<()> {
    let mut files = Vec::new();
    for (kind, dir) in cache_dirs() {
        let cached = cached_files(&dir)?.into_iter();
        let named = cached.filter(|(name, _)| *name == args.name);
        files.extend(named.map(|(_, path)| (kind, path)));
    }
    if files.is_empty() {
        return Err(miette!(
            "no cached metadata for `{}`\nhelp: run `{} {}` or `{}` first to populate the cache",
            args.name,
            aube_util::cmd("view"),
            args.name,
            aube_util::cmd("install"),
        ));
    }

    let mut entries = serde_json::Map::new();
    for (kind, path) in &files {
        let bytes = std::fs::read(path)
            .into_diagnostic()
            .map_err(|e| miette!("failed to read {}: {e}", path.display()))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .into_diagnostic()
            .map_err(|e| miette!("failed to parse {}: {e}", path.display()))?;
        if args.json {
            entries.insert(path.display().to_string(), value);
        } else {
            print_summary(&args.name, kind, path, &value);
        }
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).into_diagnostic()?
        );
    }
    Ok(())
}

/// Print a small human-readable digest of a cache entry. Both cache
/// shapes share the outer `{ etag, last_modified, fetched_at, packument }`
/// envelope, so the wrapping fields render the same way; only the
/// inner `packument` shape differs.
fn print_summary(name: &str, kind: &str, path: &Path, value: &serde_json::Value) {
    println!("{name} ({kind})");
    println!("  path:          {}", path.display());
    if let Some(etag) = value.get("etag").and_then(|v| v.as_str()) {
        println!("  etag:          {etag}");
    }
    if let Some(lm) = value.get("last_modified").and_then(|v| v.as_str()) {
        println!("  last-modified: {lm}");
    }
    if let Some(ts) = value.get("fetched_at").and_then(|v| v.as_u64()) {
        println!("  fetched-at:    {ts} (unix seconds)");
    }
    let pack = value.get("packument");
    if let Some(versions) = pack
        .and_then(|p| p.get("versions"))
        .and_then(|v| v.as_object())
    {
        println!("  versions:      {}", versions.len());
        if let Some(highest) = highest_semver(versions.keys().map(String::as_str)) {
            println!("  highest:       {highest}");
        }
    }
    if let Some(tags) = pack
        .and_then(|p| p.get("dist-tags").or_else(|| p.get("dist_tags")))
        .and_then(|v| v.as_object())
    {
        println!("  dist-tags:");
        for (tag, ver) in tags {
            if let Some(s) = ver.as_str() {
                println!("    {tag}: {s}");
            }
        }
    }
}

/// Pick the highest version from an iterator of version strings using
/// semver ordering — *not* the lexicographic order that BTreeMap key
/// iteration would give us, which incorrectly ranks `"9.0.0"` above
/// `"10.0.0"`. Versions that fail to parse are skipped; if none parse,
/// we fall back to the lexicographic max so we still print *something*
/// useful for unusual registries (e.g. date-stamped pre-releases).
fn highest_semver<'a, I: IntoIterator<Item = &'a str>>(versions: I) -> Option<String> {
    let all: Vec<&str> = versions.into_iter().collect();
    let parsed_max = all
        .iter()
        .filter_map(|v| node_semver::Version::parse(v).ok().map(|p| (p, *v)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, s)| s.to_string());
    parsed_max.or_else(|| all.iter().max().map(|s| s.to_string()))
}

fn list_registries() -> miette::Result<()> {
    let cwd = crate::dirs::project_root_or_cwd()?;
    let config = aube_registry::config::NpmConfig::load(&cwd);
    println!("default: {}", config.registry);
    for (scope, url) in &config.scoped_registries {
        println!("{scope}: {url}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cached_file_is_named_after_its_package() {
        for name in ["lodash", "@babel/core"] {
            let encoded = aube_store::validate_and_encode_name(name).unwrap();
            assert_eq!(decode_safe_name(&encoded), name);
        }
    }

    #[test]
    fn safe_name_preserves_double_underscore_in_unscoped() {
        // Non-scoped names can legitimately contain `__`; the encoding
        // only collides for scoped names, where the first `__` is the
        // scope/pkg separator.
        assert_eq!(decode_safe_name("foo__bar"), "foo__bar");
    }

    #[test]
    fn unpacked_metadata_is_pruned_by_age() {
        let tmp = tempfile::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        for (name, days) in [("old.rkyv", 40), ("new.rkyv", 20), (".auto_prune", 40)] {
            let file = std::fs::File::create(tmp.path().join(name)).unwrap();
            file.set_len(5).unwrap();
            file.set_modified(std::time::SystemTime::now() - day * days)
                .unwrap();
        }
        let prune = |dry_run| prune_unpacked_metadata(tmp.path(), day * 30, dry_run).unwrap();
        assert_eq!(prune(true), (1, 5));
        assert_eq!(prune(false), (1, 5), "a dry run removes nothing");
        assert_eq!(prune(false), (0, 0));
        assert!(tmp.path().join("new.rkyv").exists());
        let missing = tmp.path().join("missing");
        assert_eq!(
            prune_unpacked_metadata(&missing, day, false).unwrap(),
            (0, 0)
        );
    }

    #[test]
    fn matches_any_no_patterns_matches_everything() {
        assert!(matches_any("anything", &[]));
    }

    #[test]
    fn highest_semver_beats_lexicographic_order() {
        // Regression: BTreeMap key iteration sorts lexicographically,
        // which puts "9.0.0" *after* "10.0.0". The summary needs to
        // report the actual semver max.
        let v = ["1.0.0", "9.0.0", "10.0.0", "2.5.3"];
        assert_eq!(highest_semver(v.iter().copied()), Some("10.0.0".into()));
    }

    #[test]
    fn highest_semver_falls_back_when_nothing_parses() {
        let v = ["not-semver-a", "not-semver-b"];
        assert_eq!(
            highest_semver(v.iter().copied()),
            Some("not-semver-b".into())
        );
    }

    #[test]
    fn matches_any_glob() {
        let pats = compile_patterns(&["@babel/*".into()]).unwrap();
        assert!(matches_any("@babel/core", &pats));
        assert!(!matches_any("lodash", &pats));
    }
}
