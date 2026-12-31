//! `aube pack` — build a publishable `.tgz` tarball from the current project.
//!
//! Mirrors `pnpm pack` / `npm pack`: the tarball entry names are rooted at
//! `package/`, every entry has a fixed mtime (1985-10-26 08:15:00 UTC) so
//! identical inputs produce byte-identical archives, and the default
//! output path is `<sanitized-name>-<version>.tgz` in the current directory.
//!
//! File selection follows npm's rules. One walk reads the package and one of
//! two things decides which of its files are packed:
//!   1. the `files` field in package.json, whose entries are globs from the
//!      project dir and `!` exclusions ([`FilesEntry`]);
//!   2. without it, everything but the npm standard-ignore list (`.git/`,
//!      `node_modules/`, CI dotfiles, etc.).
//!
//! A directory's `.npmignore`, or its `.gitignore` when it has none, applies
//! to what is under it ([`ignore_rules`]). The project dir's own is not read
//! when there is a `files` field.
//!
//! In both cases `package.json`, `README*`, `LICENSE*`/`LICENCE*`, `COPYING*`
//! and the `main` entry are always included — matching npm's "always-on" list.
//! `CHANGELOG*` is intentionally excluded (npm dropped it in
//! npm/npm-packlist#61): changelogs grow forever and few consumers read
//! them out of `node_modules`. Users who want it shipped can list it in
//! the `files` field.
//!
//! The packages that `bundleDependencies` names are packed too, under the
//! tarball's `node_modules` ([`bundle`]).

mod bundle;
mod glob;
mod ignore_rules;

use self::bundle::BundledPackage;
use self::glob::Glob;
use self::ignore_rules::IgnoreRules;
use super::LifecycleScripts;
use crate::diagnostic::IntoDiagnostic;
use aube_manifest::PackageJson;
use aube_manifest::catalogs::catalog_range;
use aube_util::PackJson;
use flate2::Compression;
use flate2::write::GzEncoder;
use miette::{Context, miette};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, usage_rs::Args)]
pub struct PackArgs {
    /// List what would be packed without writing the tarball.
    #[usage(long)]
    pub dry_run: bool,
    /// Skip pack lifecycle scripts.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,
    /// Print JSON.
    #[usage(long)]
    pub json: bool,
    /// Path to write the tarball to, with `%s` for the package's name and `%v` for its version.
    #[usage(long, value_name = "PATH", conflicts = "--pack-destination")]
    pub out: Option<String>,
    /// Directory to write the tarball to. Defaults to the current one.
    #[usage(long, value_name = "DIR")]
    pub pack_destination: Option<PathBuf>,
    #[usage(flatten)]
    pub network: crate::cli_args::HiddenNetworkArgs,
}

#[derive(Debug, Serialize)]
struct PackResult {
    name: String,
    version: String,
    filename: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<usize>,
    files: Vec<FileEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct FileEntry {
    path: String,
}

pub async fn run(
    args: PackArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    args.network.install_overrides();
    let cwd = crate::dirs::cwd()?;
    if filter.is_empty() {
        let packed = pack_project(&args, &crate::dirs::project_root()?, &cwd, false).await?;
        return report(&args, &[packed]);
    }

    let root =
        crate::dirs::find_install_root(&cwd).ok_or_else(|| crate::dirs::no_root_error(&cwd))?;
    let projects = aube_workspace::find_workspace_packages(&root)
        .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
    let selection = super::select_workspace(&root, &projects, &filter, "pack")?;
    if selection.selected().is_empty() {
        return super::no_projects_matched(&root, &filter, super::NoMatchReport::Notice);
    }
    let mut packed = Vec::new();
    for project in selection.into_ordered() {
        if project.name.is_some() && project.version.is_some() {
            packed.push(pack_project(&args, &project.dir, &cwd, true).await?);
        }
    }
    if packed.is_empty() {
        eprintln!("There are no packages that should be packed");
        return Ok(());
    }
    report(&args, &packed)
}

/// Pack the project at `project_dir`. The tarball of one that a workspace filter `selected`
/// goes to `cwd` like any other.
async fn pack_project(
    args: &PackArgs,
    project_dir: &Path,
    cwd: &Path,
    selected: bool,
) -> miette::Result<PackResult> {
    let scripts = LifecycleScripts::for_cwd(project_dir, args.ignore_scripts);
    run_pack_lifecycle_pre(scripts, project_dir).await?;
    let packed_dir = packed_dir(project_dir)?;
    let (archive, manifest) = build_pack_archive(&packed_dir)?;
    run_pack_lifecycle_post(scripts, project_dir).await?;

    // pnpm puts the tarball of a published directory into that directory.
    let base = if selected || packed_dir == project_dir {
        cwd
    } else {
        &packed_dir
    };
    let (dest_dir, filename) = destination(args, base, &archive)?;
    let dest_path = dest_dir.join(&filename);

    if !args.dry_run {
        std::fs::create_dir_all(&dest_dir)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to create {}", dest_dir.display()))?;
        std::fs::write(&dest_path, &archive.tarball)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to write {}", dest_path.display()))?;
    }

    let at_hand = if selected { project_dir } else { cwd };
    let files = archive.files.into_iter();
    // npm reports the archive of a dry run too, and never says where one is.
    let is_like_npm = args.json && aube_util::engine_context().pack_json != PackJson::OneOrList;
    let has_archive = is_like_npm || !args.dry_run;
    Ok(PackResult {
        name: archive.name,
        version: archive.version,
        filename: if is_like_npm || dest_dir == at_hand {
            filename
        } else {
            dest_path.display().to_string()
        },
        integrity: has_archive.then(|| aube_store::sha512_integrity(&archive.tarball)),
        size: has_archive.then_some(archive.tarball.len()),
        files: files.map(|path| FileEntry { path }).collect(),
        manifest: (!is_like_npm).then_some(manifest),
    })
}

/// The directory and the name of the tarball that `archive` is written to. A relative one
/// starts at `base`.
fn destination(
    args: &PackArgs,
    base: &Path,
    archive: &BuiltArchive,
) -> miette::Result<(PathBuf, String)> {
    let (dir, filename) = match &args.out {
        None => (args.pack_destination.clone(), archive.filename.clone()),
        Some(out) => {
            let path = out
                .replace("%s", &sanitized_name(&archive.name))
                .replace("%v", &archive.version);
            let path = Path::new(&path);
            let Some(name) = path.file_name() else {
                return Err(miette!("`--out {out}` names no file"));
            };
            let name = name.to_string_lossy().into_owned();
            (path.parent().map(Path::to_path_buf), name)
        }
    };
    let dir = dir.map_or_else(|| base.to_path_buf(), |dir| base.join(dir));
    // Without the `.` in `./dist`.
    Ok((dir.components().collect(), filename))
}

fn report(args: &PackArgs, packed: &[PackResult]) -> miette::Result<()> {
    if args.json {
        let json = as_json(aube_util::engine_context().pack_json, packed).into_diagnostic()?;
        println!("{json}");
        return Ok(());
    }
    for (index, package) in packed.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("package: {}@{}", package.name, package.version);
        println!("Tarball Contents");
        for file in &package.files {
            println!("  {}", file.path);
        }
        println!("Tarball Details");
        println!("  {}", package.filename);
    }
    Ok(())
}

fn as_json(shape: PackJson, packed: &[PackResult]) -> serde_json::Result<String> {
    match (shape, packed) {
        (PackJson::OneOrList, [package]) => serde_json::to_string_pretty(package),
        (PackJson::OneOrList | PackJson::List, _) => serde_json::to_string_pretty(packed),
        (PackJson::ByName, _) => {
            let by_name = packed.iter().map(|package| (&package.name, package));
            serde_json::to_string_pretty(&by_name.collect::<BTreeMap<_, _>>())
        }
    }
}

/// Run `prepack` then `prepare` against the root manifest, in npm's
/// documented order. No-op when scripts are ignored, and silently
/// skips scripts that aren't defined. Shared with `aube publish` so
/// the two commands can't drift on the pack-time lifecycle. The
/// manifest is read once here so callers that chain multiple hooks
/// don't re-parse `package.json` on every call.
pub(crate) async fn run_pack_lifecycle_pre(
    scripts: LifecycleScripts,
    project_root: &Path,
) -> miette::Result<()> {
    if scripts.ignored() {
        return Ok(());
    }
    let manifest = read_root_manifest(project_root)?;
    run_root_lifecycle_script(scripts, project_root, &manifest, "prepack").await?;
    run_root_lifecycle_script(scripts, project_root, &manifest, "prepare").await?;
    Ok(())
}

/// Run `postpack` against the root manifest. No-op when scripts are
/// ignored. Symmetric with [`run_pack_lifecycle_pre`].
pub(crate) async fn run_pack_lifecycle_post(
    scripts: LifecycleScripts,
    project_root: &Path,
) -> miette::Result<()> {
    if scripts.ignored() {
        return Ok(());
    }
    let manifest = read_root_manifest(project_root)?;
    run_root_lifecycle_script(scripts, project_root, &manifest, "postpack").await?;
    Ok(())
}

/// The directory that the project at `project_dir` is packed from, which has the
/// `package.json` that is published. In a pnpm project it can be another than the
/// project's own, whose scripts build it.
pub(crate) fn packed_dir(project_dir: &Path) -> miette::Result<PathBuf> {
    let manifest = read_root_manifest(project_dir)?;
    let directory = manifest
        .publish_directory()
        .filter(|_| aube_util::engine_context().read_branded_pnpm_config);
    let Some(directory) = directory else {
        return Ok(project_dir.to_path_buf());
    };
    if Path::new(directory).has_root() {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_INVALID_PUBLISH_DIRECTORY,
            help = "write it from the directory of the package.json, as in \"dist\"",
            "`publishConfig.directory` in {} is an absolute path: {directory}",
            project_dir.join("package.json").display(),
        ));
    }
    Ok(aube_util::path::normalize_lexical(
        &project_dir.join(directory),
    ))
}

/// The `package.json` in [`packed_dir`], which is the one that is published. Where it
/// names no registry, the project's own says which: a build that leaves out
/// `publishConfig` must not send a private package to the default registry.
pub(crate) fn published_manifest(project_dir: &Path) -> miette::Result<PackageJson> {
    let packed_dir = packed_dir(project_dir)?;
    let mut manifest = read_root_manifest(&packed_dir)?;
    if packed_dir != project_dir && registries(&manifest).is_empty() {
        let named = registries(&read_root_manifest(project_dir)?);
        let config = manifest.extra.entry("publishConfig".to_string());
        if let serde_json::Value::Object(config) = config.or_insert_with(|| serde_json::json!({})) {
            config.extend(named);
        }
    }
    Ok(manifest)
}

/// The registries in the `publishConfig` of `manifest`: `registry` and those of a scope.
fn registries(manifest: &PackageJson) -> serde_json::Map<String, serde_json::Value> {
    let config = manifest.extra.get("publishConfig");
    let entries = config
        .and_then(|config| config.as_object())
        .into_iter()
        .flatten();
    entries
        .filter(|(key, _)| *key == "registry" || key.ends_with(":registry"))
        .filter(|(_, url)| url.as_str().is_some_and(|url| !url.is_empty()))
        .map(|(key, url)| (key.clone(), url.clone()))
        .collect()
}

/// Read and parse the root `package.json`. Shared helper so the
/// lifecycle paths (pack/publish/version) all surface the same error
/// context when the manifest is missing or malformed.
pub(crate) fn read_root_manifest(project_root: &Path) -> miette::Result<PackageJson> {
    PackageJson::from_path(&project_root.join("package.json"))
        .map_err(miette::Report::new)
        .wrap_err("failed to read package.json")
}

/// Run a single named root-package lifecycle script. Wraps
/// `aube_scripts::run_root_script_by_name` with our standard
/// `modulesDir` + error mapping, and ensures the process-wide
/// `ScriptSettings` are populated from the project's npmrc/workspace
/// config before we spawn. The manifest is passed in so callers that
/// chain multiple hooks can share a single parse.
pub(crate) async fn run_root_lifecycle_script(
    scripts: LifecycleScripts,
    project_root: &Path,
    manifest: &PackageJson,
    script_name: &str,
) -> miette::Result<()> {
    if scripts.ignored() || !manifest.scripts.contains_key(script_name) {
        return Ok(());
    }
    super::configure_script_settings_for_cwd(project_root, Some("pack"))?;
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(project_root);
    tracing::debug!("lifecycle: {script_name}");
    aube_scripts::run_root_script_by_name(project_root, &modules_dir_name, manifest, script_name)
        .await
        .wrap_err_with(|| format!("root `{script_name}` script failed"))?;
    Ok(())
}

/// Sanitize a package name into the tarball filename stem.
/// `@scope/foo` -> `scope-foo`, `foo` -> `foo`.
pub(crate) fn tarball_filename(name: &str, version: &str) -> String {
    format!("{}-{version}.tgz", sanitized_name(name))
}

fn sanitized_name(name: &str) -> String {
    name.replace('@', "").replace('/', "-")
}

/// What a package's files are chosen for.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Purpose {
    /// A tarball for others. Nub leaves some files out that npm would pack:
    /// [`is_left_out`] and [`IgnoreRules::leaves_out_directory_of`].
    Publish,
    /// A dependency from a directory or a git repository, or an installed one
    /// that is bundled. What it needs can have any name, so npm's rules alone
    /// decide.
    Install,
}

#[derive(Debug)]
struct PackedFile {
    /// Absolute path on disk.
    abs: PathBuf,
    /// Forward-slash path relative to the project root. Becomes the
    /// tarball entry name (prefixed with `package/` at write time).
    rel: String,
    /// File size captured while collecting the packlist.
    size: u64,
    /// Optional in-memory content of a package.json that is exported.
    data_override: Option<Vec<u8>>,
}

/// In-memory result of packing a project. Reused by `aube publish`,
/// which needs the tarball bytes to hash and upload.
#[derive(Debug)]
pub(crate) struct BuiltArchive {
    pub name: String,
    pub version: String,
    /// Default tarball filename (`<sanitized-name>-<version>.tgz`).
    pub filename: String,
    /// Forward-slash project-relative paths included in the tarball.
    pub files: Vec<String>,
    /// Sum of unpacked file sizes. Only read by `aube publish` (upload
    /// metadata); dead when the `publish` feature is disabled.
    #[cfg_attr(not(feature = "publish"), allow(dead_code))]
    pub unpacked_size: u64,
    /// Gzipped tar bytes, ready to write to disk or POST to a registry.
    pub tarball: Vec<u8>,
}

/// Build a tarball for `project_dir` entirely in memory, rewriting only
/// `catalog:` specs. Used for a prepared git dependency, which is packed
/// outside its workspace; `aube pack` uses [`build_pack_archive`].
pub(crate) fn build_archive(project_dir: &Path) -> miette::Result<BuiltArchive> {
    let (package_json, _) = rewritten_package_json(project_dir, rewrite_catalog_dependencies)?;
    build_archive_with_package_json(project_dir, package_json, Purpose::Install)
}

/// Build the `aube pack` tarball: the packed `package.json` is the same
/// exported manifest `aube publish` uploads (`workspace:` / `catalog:`
/// resolved, `publishConfig` overrides applied), and a `publishConfig.name`
/// renames the artifact, as in pnpm. The packed manifest comes with it.
fn build_pack_archive(project_dir: &Path) -> miette::Result<(BuiltArchive, serde_json::Value)> {
    let (package_json, manifest_json) =
        rewritten_package_json(project_dir, super::exportable_manifest::export_manifest)?;
    let mut archive = build_archive_with_package_json(project_dir, package_json, Purpose::Publish)?;
    if let Some(name) = manifest_json.get("name").and_then(|v| v.as_str())
        && name != archive.name
    {
        archive.name = name.to_string();
        archive.filename = tarball_filename(&archive.name, &archive.version);
    }
    Ok((archive, manifest_json))
}

/// Return an in-memory `package.json` after `rewrite`, preserving the source
/// file's indent and line endings, alongside its JSON. The source
/// manifest stays untouched. `None` means `rewrite` changed nothing, so the
/// archive can copy the original bytes without reformatting them.
fn rewritten_package_json(
    project_dir: &Path,
    rewrite: impl FnOnce(&Path, &mut serde_json::Value) -> miette::Result<bool>,
) -> miette::Result<(Option<Vec<u8>>, serde_json::Value)> {
    let manifest_path = project_dir.join("package.json");
    let raw = aube_util::package_json::read(&manifest_path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", manifest_path.display()))?;
    let mut manifest_json: serde_json::Value =
        aube_manifest::parse_json(&manifest_path, raw.clone()).map_err(miette::Report::new)?;
    if !rewrite(project_dir, &mut manifest_json)? {
        return Ok((None, manifest_json));
    }

    let indent = aube_manifest::detect_json_indent(&raw);
    let mut rewritten = aube_manifest::serialize_json_with_indent(&manifest_json, indent)
        .into_diagnostic()
        .wrap_err("failed to serialize packed package.json")?;
    let line_ending = raw
        .find('\n')
        .map(|index| {
            if index > 0 && raw.as_bytes()[index - 1] == b'\r' {
                "\r\n"
            } else {
                "\n"
            }
        })
        .unwrap_or("\n");
    if line_ending == "\r\n" {
        rewritten = rewritten.replace('\n', "\r\n");
    }
    if raw.ends_with(line_ending) {
        rewritten.push_str(line_ending);
    }
    Ok((Some(rewritten.into_bytes()), manifest_json))
}

/// Rewrite `catalog:` / `catalog:<name>` references in every dependency field
/// pnpm exports. Shared with directory-based publish so the two archive paths
/// cannot drift. Catalog discovery is deliberately lazy: packages without
/// catalog references keep packing even if an unrelated ancestor workspace
/// manifest is malformed.
pub(crate) fn rewrite_catalog_dependencies(
    project_dir: &Path,
    manifest_json: &mut serde_json::Value,
) -> miette::Result<bool> {
    const DEP_FIELDS: &[&str] = &[
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];

    let Some(root) = manifest_json.as_object() else {
        return Ok(false);
    };
    let has_catalog_refs = DEP_FIELDS.iter().any(|field| {
        root.get(*field)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|deps| {
                deps.values()
                    .any(|spec| spec.as_str().is_some_and(aube_util::pkg::is_catalog_spec))
            })
    });
    if !has_catalog_refs {
        return Ok(false);
    }

    let catalogs = super::catalog_discovery::discover_catalogs(project_dir)?;
    let manifest_path = project_dir.join("package.json");
    let root = manifest_json
        .as_object_mut()
        .ok_or_else(|| miette!("{} is not a JSON object", manifest_path.display()))?;
    for field in DEP_FIELDS {
        let Some(deps) = root
            .get_mut(*field)
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        for (package, spec_value) in deps {
            let Some(spec) = spec_value.as_str() else {
                continue;
            };
            let Some(catalog_name) = aube_util::pkg::catalog_name(spec) else {
                continue;
            };
            if !catalogs.contains_key(catalog_name) {
                return Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_UNKNOWN_CATALOG,
                    help = "define the catalog in `pnpm-workspace.yaml` or under `pnpm.catalog` / `workspaces.catalog` in `package.json`",
                    "{} declares `{package}: {spec}` but catalog `{catalog_name}` is not defined",
                    manifest_path.display(),
                ));
            }
            let Some(resolved) = catalog_range(spec, package, &catalogs) else {
                return Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_UNKNOWN_CATALOG_ENTRY,
                    "{} declares `{package}: {spec}` but catalog `{catalog_name}` has no entry for {package:?}",
                    manifest_path.display(),
                ));
            };
            if aube_util::pkg::is_catalog_spec(resolved) {
                return Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_UNKNOWN_CATALOG_ENTRY,
                    "catalog `{catalog_name}` entry for {package:?} is itself a catalog reference ({resolved:?}); catalogs cannot chain",
                ));
            }
            *spec_value = serde_json::Value::String(resolved.to_string());
        }
    }
    Ok(true)
}

/// `package_json` replaces the packed `package.json` bytes. When given, it is
/// also the manifest file selection reads, as in npm-packlist / pnpm: a
/// `publishConfig.main` that moves the entry point must pack the new entry.
pub(crate) fn build_archive_with_package_json(
    project_dir: &Path,
    package_json: Option<Vec<u8>>,
    purpose: Purpose,
) -> miette::Result<BuiltArchive> {
    let manifest = match &package_json {
        Some(bytes) => PackageJson::from_slice(bytes)
            .into_diagnostic()
            .wrap_err("failed to parse the packed package.json")?,
        None => PackageJson::from_path(&project_dir.join("package.json"))
            .map_err(miette::Report::new)
            .wrap_err("failed to read package.json")?,
    };
    let name = manifest
        .name
        .as_deref()
        .ok_or_else(|| miette!("pack: package.json has no `name` field"))?
        .to_string();
    let version = manifest
        .version
        .as_deref()
        .ok_or_else(|| miette!("pack: package.json has no `version` field"))?
        .to_string();

    let mut bundled = bundle::bundled_packages(project_dir, &manifest, purpose)?;
    let mut exported: BTreeMap<String, Vec<u8>> = bundled
        .iter_mut()
        .filter_map(|p| Some((format!("{}/package.json", p.rel), p.package_json.take()?)))
        .chain(package_json.map(|bytes| ("package.json".to_string(), bytes)))
        .collect();
    let mut files = Vec::new();
    for (rel, abs) in collect_files(project_dir, &manifest, purpose, &bundled)? {
        let data_override = exported.remove(&rel);
        let size = match &data_override {
            Some(data) => data.len() as u64,
            None => std::fs::metadata(&abs)
                .into_diagnostic()
                .wrap_err_with(|| format!("pack: stat {}", abs.display()))?
                .len(),
        };
        files.push(PackedFile {
            abs,
            rel,
            size,
            data_override,
        });
    }
    let filename = tarball_filename(&name, &version);
    let unpacked_size = files.iter().map(|f| f.size).sum();

    let mut buf: Vec<u8> = Vec::new();
    write_tarball(&files, &mut buf)?;

    Ok(BuiltArchive {
        name,
        version,
        filename,
        files: files.into_iter().map(|f| f.rel).collect(),
        unpacked_size,
        tarball: buf,
    })
}

/// Public-to-crate wrapper around `collect_files` that returns the
/// `(abs, forward-slash rel)` entries to install. Used by the injected
/// workspace dep materializer (`commands::inject`) so a packed snapshot
/// of a workspace package can be copied into `.aube/` without
/// round-tripping through an actual tarball.
pub(crate) fn collect_package_files(
    project_dir: &Path,
    manifest: &PackageJson,
) -> miette::Result<Vec<(PathBuf, String)>> {
    let bundled = bundle::bundled_packages(project_dir, manifest, Purpose::Install)?;
    let files = collect_files(project_dir, manifest, Purpose::Install, &bundled)?;
    Ok(files.into_iter().map(|(rel, abs)| (abs, rel)).collect())
}

/// The files to pack, by their path in the package with forward slashes.
fn collect_files(
    project_dir: &Path,
    manifest: &PackageJson,
    purpose: Purpose,
    bundled: &[BundledPackage],
) -> miette::Result<BTreeMap<String, PathBuf>> {
    let project_dir = &aube_util::path::with_literal_names(project_dir);
    let own = own_files(project_dir, manifest, purpose)?.into_iter();
    let mut files: BTreeMap<_, _> = own
        .map(|rel| (rel.clone(), project_dir.join(rel)))
        .collect();
    let bundled = files_of(bundled)?.into_iter();
    files.extend(bundled.map(|(abs, rel)| (rel, abs)));
    Ok(files)
}

/// The files to install of the packages that a package bundles, by their path
/// in it. Whatever reads a package directory without choosing its files skips
/// `node_modules`, and has to add these.
pub(crate) fn bundled_files(
    project_dir: &Path,
    manifest: &PackageJson,
) -> miette::Result<Vec<(PathBuf, String)>> {
    files_of(&bundle::bundled_packages(
        project_dir,
        manifest,
        Purpose::Install,
    )?)
}

fn files_of(bundled: &[BundledPackage]) -> miette::Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    for package in bundled {
        let dir = &aube_util::path::with_literal_names(&package.dir);
        let own = own_files(dir, &package.manifest, package.purpose)?.into_iter();
        files.extend(own.map(|rel| (dir.join(&rel), format!("{}/{rel}", package.rel))));
    }
    Ok(files)
}

/// The manifest of a package directory, which a `file:` dependency may lack.
pub(crate) fn manifest_or_default(dir: &Path) -> miette::Result<PackageJson> {
    let path = dir.join("package.json");
    if !path.is_file() {
        return Ok(PackageJson::default());
    }
    PackageJson::from_path(&path).map_err(miette::Report::new)
}

/// The files of one package, without those of the packages it bundles.
fn own_files(
    project_dir: &Path,
    manifest: &PackageJson,
    purpose: Purpose,
) -> miette::Result<BTreeSet<String>> {
    let mut keep = match manifest.extra.get("files").and_then(|f| f.as_array()) {
        Some(entries) => files_field_selection(project_dir, entries, purpose)?,
        None => Walk::run(project_dir, None, purpose)?,
    };

    // Always-on entries: npm/pnpm include these regardless of `files`
    // or ignore rules. Skip silently when missing.
    for always in always_included_files(project_dir, manifest) {
        if project_dir.join(&always).is_file() {
            keep.extend(contained_rel(project_dir, Path::new(&always)));
        }
    }
    Ok(keep)
}

fn canonical_root(project_dir: &Path) -> miette::Result<PathBuf> {
    project_dir
        .canonicalize()
        .into_diagnostic()
        .wrap_err_with(|| format!("pack: resolve {}", project_dir.display()))
}

/// The forward-slash, package-relative form of `rel`, a path from the
/// manifest, when it may be packed: still inside the package after `.` / `..`
/// are resolved lexically, and still inside it once symlinks are followed.
/// `None` for an absolute path, a `..` escape, or a symlink out of the
/// package, the paths npm-packlist, and so pnpm, skips without a warning.
/// Packing one would put a file from outside the package into the published
/// tarball. [`Walk`] keeps to the package by itself.
fn contained_rel(project_dir: &Path, rel: &Path) -> Option<String> {
    use std::path::Component;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let rel: PathBuf = parts.into_iter().collect();
    if rel.as_os_str().is_empty() {
        return None;
    }
    let resolved = project_dir.join(&rel).canonicalize().ok()?;
    let root = project_dir.canonicalize().ok()?;
    resolved.starts_with(root).then(|| normalize_rel(&rel))
}

/// The files the `files` field selects, by the rules npm and pnpm share.
fn files_field_selection(
    project_dir: &Path,
    entries: &[serde_json::Value],
    purpose: Purpose,
) -> miette::Result<BTreeSet<String>> {
    let mut patterns = Vec::new();
    let mut named_files = Vec::new();
    let entries = entries.iter().filter_map(|entry| entry.as_str());
    for entry in entries.filter_map(FilesEntry::parse) {
        if !entry.only_contents && project_dir.join(&entry.path).is_file() {
            named_files.push(entry);
        } else {
            patterns.push(entry);
        }
    }

    let candidates = Walk::run(project_dir, Some(&patterns), purpose)?;
    let mut keep: BTreeSet<String> = BTreeSet::new();
    // The last entry that matches a file decides, except that npm gives an
    // entry naming one file priority over directories and globs.
    for entry in patterns {
        if entry.exclude {
            keep.retain(|rel| entry.names_below(rel).is_none());
            continue;
        }
        for rel in &candidates {
            let Some(below) = entry.names_below(rel) else {
                continue;
            };
            // An entry for the project dir itself stands for the names a
            // package without a `files` field would publish from it.
            let left_out = purpose == Purpose::Publish
                && (below.split('/').any(is_env_or_key)
                    || entry.path.is_empty()
                        && rel.split('/').next().is_some_and(|name| {
                            is_left_out(name, purpose) || ignore_rules::is_left_out_by_default(name)
                        }));
            if !left_out {
                keep.insert(rel.clone());
            }
        }
    }
    for entry in named_files {
        if entry.exclude {
            keep.retain(|rel| entry.names_below(rel).is_none());
        } else if !is_never_packed(&entry.path) {
            keep.extend(contained_rel(project_dir, Path::new(&entry.path)));
        }
    }
    Ok(keep)
}

/// One entry of the `files` field.
struct FilesEntry {
    /// `!entry` leaves out what it matches. Two of them cancel each other out.
    exclude: bool,
    /// The entry relative to the project dir, without `.`, `..` or a leading,
    /// trailing or doubled slash. Empty for the project dir itself.
    path: String,
    glob: Glob,
    /// `dir/**` stands for everything in `dir`, not for a file with that name.
    only_contents: bool,
}

impl FilesEntry {
    /// `None` for an entry that leads out of the package.
    fn parse(entry: &str) -> Option<Self> {
        let pattern = entry.trim_start_matches('!');
        let exclude = (entry.len() - pattern.len()) % 2 == 1;
        let mut parts = Vec::new();
        for part in pattern.split(std::path::is_separator) {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                _ => parts.push(part),
            }
        }
        let only_contents = parts.last() == Some(&"**");
        while parts.last() == Some(&"**") {
            parts.pop();
        }
        let path = parts.join("/");
        // As in an ignore file, an exclusion without a slash applies at any
        // depth. A selection never does: `*.js` is the project dir's own.
        let anchored = pattern
            .trim_end_matches(std::path::is_separator)
            .contains(std::path::is_separator);
        let glob = if exclude && !anchored && !path.is_empty() {
            format!("**/{path}")
        } else {
            path.clone()
        };
        Some(Self {
            exclude,
            path,
            glob: Glob::new(&glob),
            only_contents,
        })
    }

    /// When this entry matches the file `rel` or a directory it is in, the
    /// rest of its path below that. Empty when it matches the file itself.
    fn names_below<'a>(&self, rel: &'a str) -> Option<&'a str> {
        let mut matched = rel;
        while !self.glob.is_match(matched) || self.only_contents && matched == rel {
            if matched.is_empty() {
                return None;
            }
            matched = matched.rsplit_once('/').map_or("", |(dir, _)| dir);
        }
        Some(rel[matched.len()..].trim_start_matches('/'))
    }
}

/// Reads the package's files, minus what its ignore files leave out.
struct Walk<'a> {
    /// The project dir with symlinks resolved.
    root: PathBuf,
    /// The entries of the `files` field, which say where to look and replace
    /// both the rules for the project dir itself and [`is_left_out`].
    entries: Option<&'a [FilesEntry]>,
    purpose: Purpose,
    ignores: IgnoreRules,
    out: BTreeSet<String>,
}

impl<'a> Walk<'a> {
    fn run(
        project_dir: &Path,
        entries: Option<&'a [FilesEntry]>,
        purpose: Purpose,
    ) -> miette::Result<BTreeSet<String>> {
        let mut walk = Self {
            root: canonical_root(project_dir)?,
            entries,
            purpose,
            ignores: IgnoreRules::default(),
            out: BTreeSet::new(),
        };
        if entries.is_none() {
            walk.ignores.enter(project_dir, "");
        }
        walk.read(project_dir, "")?;
        Ok(walk.out)
    }

    fn read(&mut self, dir: &Path, rel_dir: &str) -> miette::Result<()> {
        let entries = std::fs::read_dir(dir)
            .map_err(|e| miette!("pack: read_dir({}) failed: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read {}", dir.display()))?;
            // The rest goes by paths as strings, which this name can't be in.
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            if is_never_packed(&rel)
                || aube_util::fs_atomic::is_own_sibling(&name)
                || (self.entries.is_none() && is_left_out(&name, self.purpose))
            {
                continue;
            }
            let path = entry.path();
            let file_type = entry
                .file_type()
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to stat {}", path.display()))?;
            // A symlink that leads out of the package is skipped, whether to a
            // file or to a directory, which can be the whole disk. Any other
            // symlinked file stands for the one it points to. As in pnpm, an
            // install gets all of them. A published package only gets those
            // that an entry matches itself.
            let is_symlink = file_type.is_symlink();
            if file_type.is_dir() || is_symlink && path.is_dir() {
                if !self.reaches(&rel, is_symlink)
                    || !self.ignores.leads_into(&rel)
                    || is_symlink && !self.is_inside(&path)
                {
                    continue;
                }
                self.ignores.enter(&path, &rel);
                self.read(&path, &rel)?;
                self.ignores.leave();
            } else if (file_type.is_file()
                || is_symlink
                    && (self.purpose == Purpose::Install || self.matches(&rel))
                    && self.is_inside(&path)
                    && path.is_file())
                && self.ignores.keeps_file(&rel)
                && (self.purpose == Purpose::Install || !self.ignores.leaves_out_directory_of(&rel))
            {
                self.out.insert(rel);
            }
        }
        Ok(())
    }

    fn reaches(&self, rel: &str, is_symlink: bool) -> bool {
        match self.entries {
            None => !is_symlink,
            Some(entries) => entries
                .iter()
                .any(|entry| !entry.exclude && entry.glob.reaches(rel, is_symlink)),
        }
    }

    fn matches(&self, rel: &str) -> bool {
        self.entries
            .into_iter()
            .flatten()
            .any(|entry| !entry.exclude && entry.names_below(rel) == Some(""))
    }

    fn is_inside(&self, path: &Path) -> bool {
        path.canonicalize()
            .is_ok_and(|resolved| resolved.starts_with(&self.root))
    }
}

/// What npm leaves out even when `files` names it.
fn is_never_packed(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or(rel);
    first == "node_modules"
        || is_lockfile(first)
        || rel.split('/').any(|name| matches!(name, ".git" | ".npmrc"))
}

fn is_lockfile(name: &str) -> bool {
    let embedder = aube_util::embedder();
    name == embedder.lockfile_basename
        || embedder.lockfile_legacy_basenames.contains(&name)
        || matches!(
            name,
            "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" | "bun.lock" | "bun.lockb"
        )
}

/// What a package without a `files` field leaves out at any depth, besides
/// npm's own list.
fn is_left_out(name: &str, purpose: Purpose) -> bool {
    name == "node_modules"
        || purpose == Purpose::Publish
            && (is_lockfile(name) || name.ends_with(".tgz") || is_env_or_key(name))
}

/// What an `.env` file is called that shows which variables to set, last in its
/// name: `.env.example`, `.env.local.example`.
const ENV_EXAMPLES: [&str; 9] = [
    "default", "defaults", "dist", "example", "sample", "schema", "template", "tmpl", "tpl",
];

/// `.env` files and keys, which npm and pnpm pack. Nub leaves them out of a
/// directory it is told to publish, and packs one that an entry matches itself.
/// [`ENV_EXAMPLES`] are packed: they are written to be shared, and a template
/// package that lost its own would be broken without a message. `nub compile` asks the same
/// of a file the program names.
pub fn is_env_or_key(name: &str) -> bool {
    let last_part = name.rsplit('.').next().unwrap_or(name);
    matches!(
        name,
        ".env"
            | ".envrc"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
    ) || name.starts_with(".env.") && !ENV_EXAMPLES.contains(&last_part)
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
}

fn always_included_files(project_dir: &Path, manifest: &PackageJson) -> Vec<String> {
    let mut out = vec!["package.json".to_string()];

    // CHANGELOG is intentionally omitted to match npm's behavior
    // (npm/npm-packlist#61).
    let Ok(entries) = std::fs::read_dir(project_dir) else {
        return out;
    };
    let names = entries.flatten().map(|entry| entry.file_name());
    out.extend(
        names
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| ignore_rules::is_always_packed(name)),
    );

    // npm-packlist's required entries: `main`, a string `browser`, and every
    // `bin` target. Strip any leading `./` so the path matches the walker's
    // normalized form — otherwise `"./index.js"` becomes a second BTreeSet
    // key alongside `"index.js"` and the file is packed twice (as
    // `package/./index.js` and `package/index.js`).
    let mut entries: Vec<&str> = ["main", "browser"]
        .iter()
        .filter_map(|field| manifest.extra.get(*field).and_then(|v| v.as_str()))
        .collect();
    match manifest.extra.get("bin") {
        Some(serde_json::Value::String(bin)) => entries.push(bin),
        Some(serde_json::Value::Object(bins)) => {
            entries.extend(bins.values().filter_map(|v| v.as_str()));
        }
        _ => {}
    }
    for entry in entries {
        let cleaned = entry.trim_start_matches("./");
        if !cleaned.is_empty() {
            out.push(cleaned.to_string());
        }
    }

    out
}

fn normalize_rel(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// Write every packed file into `writer` as a gzipped tar with
/// `package/<rel>` entries. All mtimes are pinned for reproducibility,
/// matching pnpm/npm.
fn write_tarball<W: Write>(files: &[PackedFile], writer: W) -> miette::Result<()> {
    const REPRODUCIBLE_MTIME: u64 = 499_162_500; // 1985-10-26 08:15:00 UTC

    let gz = GzEncoder::new(writer, Compression::default());
    let mut builder = tar::Builder::new(gz);

    for packed in files {
        let data = match &packed.data_override {
            Some(data) => data.clone(),
            None => std::fs::read(&packed.abs)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read {}", packed.abs.display()))?,
        };
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(file_mode(&packed.abs));
        header.set_mtime(REPRODUCIBLE_MTIME);
        header.set_uid(0);
        header.set_gid(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        let entry_name = format!("package/{}", packed.rel);
        builder
            .append_data(&mut header, &entry_name, data.as_slice())
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to add {entry_name} to tarball"))?;
    }

    let gz = builder
        .into_inner()
        .into_diagnostic()
        .wrap_err("failed to finalize tar builder")?;
    gz.finish()
        .into_diagnostic()
        .wrap_err("failed to finalize gzip stream")?;
    Ok(())
}

/// Preserve the source file's executable bit so packages with `bin`
/// scripts stay runnable after install: the store reads exec-ness from
/// the tarball header (`mode & 0o111`), and the linker only chmods the
/// symlink target when that bit is set.
fn file_mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::metadata(path)
            .map(|m| m.permissions().mode())
            .unwrap_or(0o644);
        if perms & 0o111 != 0 { 0o755 } else { 0o644 }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0o644
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archived_package_json_bytes(archive: &BuiltArchive) -> Vec<u8> {
        archived_bytes(archive, "package.json")
    }

    fn archived_bytes(archive: &BuiltArchive, rel: &str) -> Vec<u8> {
        let gz = flate2::read::GzDecoder::new(archive.tarball.as_slice());
        let mut tar = tar::Archive::new(gz);
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap() == Path::new("package").join(rel) {
                let mut contents = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
                return contents;
            }
        }
        panic!("{rel} missing from archive");
    }

    fn archived_package_json(archive: &BuiltArchive) -> serde_json::Value {
        serde_json::from_slice(&archived_package_json_bytes(archive)).unwrap()
    }

    #[test]
    fn tarball_filename_unscoped() {
        assert_eq!(tarball_filename("lodash", "4.17.21"), "lodash-4.17.21.tgz");
    }

    #[test]
    fn tarball_filename_scoped() {
        assert_eq!(
            tarball_filename("@babel/core", "7.24.0"),
            "babel-core-7.24.0.tgz"
        );
    }

    #[test]
    fn only_a_published_package_loses_nested_lockfiles_archives_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let kept = [
            ".env.example",
            ".env.local.sample",
            "COPYING",
            "README.md",
            "README.pt-BR.md",
            "certs/ca.pem",
            "template/.env",
            "template/.env.example.local",
            "template/.env.production",
            "template/aube-lock.yaml",
            "template/files.tgz",
        ];
        write_tree(dir.path(), &kept);
        write_tree(
            dir.path(),
            &[
                ".DS_Store",
                "aube-lock.yaml",
                "lib/.git/config",
                "lib/a.js.orig",
                "lib/node_modules/dep/index.js",
            ],
        );
        let files = |purpose| {
            let files = collect_files(dir.path(), &PackageJson::default(), purpose, &[]).unwrap();
            Vec::from_iter(files.into_keys())
        };

        assert_eq!(files(Purpose::Publish), kept[..5]);
        assert_eq!(files(Purpose::Install), kept);
    }

    #[test]
    fn pack_archive_rewrites_default_and_named_catalog_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{
  "name": "catalog-pack",
  "version": "1.0.0",
  "dependencies": {"regular": "catalog:"},
  "devDependencies": {"development": "catalog:"},
  "optionalDependencies": {"optional": "catalog:tools"},
  "peerDependencies": {"peer": "catalog:peers"}
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "catalog:\n  regular: ^1.2.3\n  development: 4.5.6\ncatalogs:\n  tools:\n    optional: ~7.8.9\n  peers:\n    peer: '>=10'\n",
        )
        .unwrap();

        let (archive, _) = build_pack_archive(dir.path()).unwrap();
        let package_json = archived_package_json(&archive);

        assert_eq!(package_json["dependencies"]["regular"], "^1.2.3");
        assert_eq!(package_json["devDependencies"]["development"], "4.5.6");
        assert_eq!(package_json["optionalDependencies"]["optional"], "~7.8.9");
        assert_eq!(package_json["peerDependencies"]["peer"], ">=10");

        let on_disk = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(on_disk.contains("catalog:peers"));
    }

    #[test]
    fn pack_archive_resolves_workspace_dependencies_and_publish_config_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        let app = dir.path().join("packages/app");
        let lib = dir.path().join("packages/lib");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.join("package.json"),
            r#"{"name":"lib","version":"1.2.3"}"#,
        )
        .unwrap();
        std::fs::write(
            app.join("package.json"),
            r#"{"name":"app","version":"1.0.0","dependencies":{"lib":"workspace:*"},"publishConfig":{"name":"@acme/app"}}"#,
        )
        .unwrap();

        let (archive, _) = build_pack_archive(&app).unwrap();
        let package_json = archived_package_json(&archive);

        assert_eq!(package_json["dependencies"]["lib"], "1.2.3");
        assert_eq!(package_json["name"], "@acme/app");
        assert_eq!(archive.filename, "acme-app-1.0.0.tgz");
    }

    /// `config` has no version, so `ui` itself could not be published with its
    /// `devDependencies`.
    #[test]
    fn a_bundled_workspace_member_has_the_manifest_it_would_be_published_with() {
        let dir = tempfile::tempdir().unwrap();
        for (path, contents) in [
            (
                "pnpm-workspace.yaml",
                "packages:\n  - packages/*\ncatalog:\n  is-number: ^7.0.0\n",
            ),
            (
                "packages/app/package.json",
                r#"{"name":"app","version":"1.0.0","dependencies":{"ui":"workspace:*"},"bundleDependencies":["ui"]}"#,
            ),
            (
                "packages/ui/package.json",
                r#"{"name":"ui","version":"1.2.0","main":"src/index.ts","files":["*.md"],"dependencies":{"leaf":"workspace:^","is-number":"catalog:"},"devDependencies":{"config":"workspace:*"},"publishConfig":{"main":"dist/index.js"}}"#,
            ),
            ("packages/ui/src/index.ts", ""),
            ("packages/ui/dist/index.js", ""),
            (
                "packages/leaf/package.json",
                r#"{"name":"leaf","version":"3.1.0"}"#,
            ),
            ("packages/config/package.json", r#"{"name":"config"}"#),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let app = dir.path().join("packages/app");
        std::fs::create_dir_all(app.join("node_modules")).unwrap();
        aube_linker::create_dir_link(
            &dir.path().join("packages/ui"),
            &app.join("node_modules/ui"),
        )
        .unwrap();

        let (archive, _) = build_pack_archive(&app).unwrap();
        let ui = archived_bytes(&archive, "node_modules/ui/package.json");

        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ui).unwrap(),
            serde_json::json!({
                "name": "ui",
                "version": "1.2.0",
                "main": "dist/index.js",
                "files": ["*.md"],
                "dependencies": { "leaf": "^3.1.0", "is-number": "^7.0.0" },
            })
        );
        assert_eq!(
            archive.files,
            [
                "node_modules/ui/dist/index.js",
                "node_modules/ui/package.json",
                "package.json"
            ]
        );
    }

    #[test]
    fn pack_selects_files_by_the_published_manifest() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                "README.md",
                "src/index.js",
                "dist/index.js",
                "bin/local.js",
                "bin/pub.js",
            ],
        );
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"entry","version":"1.0.0","main":"src/index.js","bin":{"x":"bin/local.js"},"files":["README.md"],"publishConfig":{"main":"dist/index.js","bin":{"x":"bin/pub.js"}}}"#,
        )
        .unwrap();

        let (archive, _) = build_pack_archive(dir.path()).unwrap();

        assert_eq!(
            archive.files,
            ["README.md", "bin/pub.js", "dist/index.js", "package.json"]
        );
    }

    /// Every row is what npm 11 and pnpm 11 pack for the same tree, apart from
    /// `lib/.env` and `template/.env.local`, which Nub leaves out of a directory
    /// it is told to pack.
    #[test]
    fn files_field_selects_what_npm_and_pnpm_pack() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                "archived-packages/old.js",
                "index.js",
                "lib/.env",
                "lib/a.js",
                "lib/a.test.js",
                "lib/node_modules/dep/index.js",
                "lib/sub/c.js",
                "lib/sub/c.js.orig",
                "lib/sub/c.test.js",
                "src/lib/deep.js",
                "template/.env.local",
                "template/.env.local.example",
            ],
        );
        let (archived, deep) = ("archived-packages/old.js", "src/lib/deep.js");
        let example = "template/.env.local.example";
        let dep = "lib/node_modules/dep/index.js";
        let (a, a_test) = ("lib/a.js", "lib/a.test.js");
        let (c, c_test) = ("lib/sub/c.js", "lib/sub/c.test.js");
        let lib = [a, a_test, dep, c, c_test];
        let cases: &[(&[&str], &[&str])] = &[
            // One directory, however it is spelled.
            (&["lib"], &lib),
            (&["/lib"], &lib),
            (&["./lib/"], &lib),
            (&["//lib"], &lib),
            (&["lib/**"], &lib),
            (&["template"], &[example]),
            // Globs start at the package root.
            (&["*.js"], &["index.js"]),
            (&["/lib/*.js"], &[a, a_test]),
            (&["lib/a{,.test}.js"], &[a, a_test]),
            (&["lib/**/!(*.test).js"], &[a, dep, c]),
            (&["lib/.*"], &["lib/.env"]),
            (
                &["**"],
                &[
                    archived, "index.js", a, a_test, dep, c, c_test, deep, example,
                ],
            ),
            (&["**/{c,deep}.js"], &[c, deep]),
            // A leftover is packed only by its name.
            (&["lib/sub/c.*"], &[c, c_test]),
            (&["lib/sub/c.js.orig"], &["lib/sub/c.js.orig"]),
            // The last match decides, except that a file named by itself wins.
            (&["lib", "!lib/sub/"], &[a, a_test, dep]),
            (&["/lib", "!/lib/sub"], &[a, a_test, dep]),
            (&["lib", "!**/*.test.js"], &[a, dep, c]),
            (&["lib", "!*.test.js"], &[a, dep, c]),
            (&["!lib/sub", "lib"], &lib),
            (&["!lib/a.test.js", "lib"], &[a, dep, c, c_test]),
            (&["lib", "!lib/sub", "lib/sub/c.js"], &[a, a_test, dep, c]),
            (&["src", "!lib"], &[]),
            (&["lib", "!lib/**"], &[]),
            (&["lib", "!**"], &[]),
            (&["*/**", "!*/*/**"], &[archived, a, a_test, example]),
            (&["*.js", "lib/sub", "!*/**"], &["index.js"]),
            (&["lib", "!!(lib)"], &lib),
            (&["lib", "!!lib/sub"], &lib),
            (&["!lib"], &[]),
        ];
        for (files, expected) in cases {
            assert_eq!(packed(dir.path(), files), *expected, "files: {files:?}");
        }
    }

    #[test]
    fn a_files_entry_that_is_no_valid_glob_is_read_literally() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &["[a/1.js", "lib/[a/2.js", "lib/{a/3.js", "lib/a}/4.js"],
        );
        let cases: &[(&[&str], &[&str])] = &[
            (&["[a"], &["[a/1.js"]),
            (&["lib/{a"], &["lib/{a/3.js"]),
            (&["lib/a}"], &["lib/a}/4.js"]),
            (&["*/{a"], &["lib/{a/3.js"]),
            (&["lib", "![a", "!lib/{a"], &["lib/a}/4.js"]),
        ];
        for (files, expected) in cases {
            assert_eq!(packed(dir.path(), files), *expected, "files: {files:?}");
        }
    }

    #[test]
    fn files_field_cannot_add_what_npm_always_leaves_out() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                ".git/config",
                ".npmrc",
                "index.js",
                "node_modules/dep/index.js",
                "template/.git/config",
                "template/.npmrc",
                "template/yarn.lock",
                "yarn.lock",
            ],
        );
        for files in [
            &["*"][..],
            &["**/*"],
            &["**"],
            &["/"],
            &[
                "index.js",
                ".git",
                ".npmrc",
                "node_modules",
                "node_modules/dep/index.js",
                "yarn.lock",
                "template",
                "template/.npmrc",
            ],
        ] {
            assert_eq!(
                packed(dir.path(), files),
                ["index.js", "template/yarn.lock"],
                "files: {files:?}"
            );
        }
    }

    #[test]
    fn a_directorys_own_ignore_file_applies_with_and_without_a_files_field() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &["lib/a.js", "lib/b.js", "lib/sub/b.js", "lib/sub/c.js"],
        );
        // The root's own is only read without a `files` field.
        std::fs::write(dir.path().join(".npmignore"), "lib/a.js\n").unwrap();
        std::fs::write(dir.path().join("lib/.gitignore"), "b.js\n").unwrap();
        std::fs::write(dir.path().join("lib/sub/.npmignore"), "!b.js\nc.js\n").unwrap();

        assert!(collected(dir.path()).iter().eq(["lib/sub/b.js"]));
        assert_eq!(packed(dir.path(), &["lib"]), ["lib/a.js", "lib/sub/b.js"]);
        assert_eq!(
            packed(dir.path(), &["lib/**/*.js", "lib/b.js"]),
            ["lib/a.js", "lib/b.js", "lib/sub/b.js"]
        );
    }

    #[test]
    fn a_file_in_an_ignored_directory_is_published_only_by_a_rule_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let all = ["lib/a.js", "lib/sub/b.js", "lib/sub/deep/c.js"];
        write_tree(dir.path(), &all);
        // The ignore file, what is published and what is installed.
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("lib\n!lib/a.js", &all[..1], &all),
            ("lib/\n!/lib/sub/b.js", &all[1..2], &all),
            ("lib/*\n!lib/a.js", &all[..1], &all[..1]),
            ("lib\n!lib/sub", &all[1..], &all),
            ("*\n!lib/**", &all, &all),
            ("*\n!lib/**/*.js", &all, &all),
            ("/*\n!/lib", &all, &all),
            ("*\n!*/\n!*.js\nsub", &all[..1], &all[..1]),
            ("*\n!lib/**\nlib/sub\n!lib/sub/b.js", &all[..2], &all),
            ("sub\n!sub/deep/", &all[..1], &all[..1]),
        ];
        for (rules, published, installed) in cases {
            std::fs::write(dir.path().join(".npmignore"), rules).unwrap();
            for (purpose, expected) in
                [(Purpose::Publish, published), (Purpose::Install, installed)]
            {
                let files = Walk::run(dir.path(), None, purpose).unwrap();
                assert!(files.iter().eq(*expected), "{rules:?} packs {files:?}");
            }
        }

        // As `lib` itself stays out, its own ignore file can't bring back more.
        std::fs::write(dir.path().join(".npmignore"), "lib\n!lib/a.js").unwrap();
        std::fs::write(dir.path().join("lib/.npmignore"), "!b.js").unwrap();
        assert!(collected(dir.path()).iter().eq(&all[..1]));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_back_up_the_tree_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &["lib/a.js"]);
        std::os::unix::fs::symlink("..", dir.path().join("lib/up")).unwrap();
        std::os::unix::fs::symlink("lib", dir.path().join("linked")).unwrap();

        assert_eq!(packed(dir.path(), &["lib", "**/*.js"]), ["lib/a.js"]);
        assert_eq!(packed(dir.path(), &["linked"]), ["linked/a.js"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_is_published_only_by_an_entry_that_matches_it() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &[".env", ".npmrc", "lib/a.js", "lib/b.js"]);
        for (link, target) in [("env", "../.env"), ("npmrc", "../.npmrc"), ("c.js", "b.js")] {
            std::os::unix::fs::symlink(target, dir.path().join("lib").join(link)).unwrap();
        }
        let own = ["lib/a.js", "lib/b.js"];
        let with_link = ["lib/a.js", "lib/b.js", "lib/c.js"];

        assert!(collected(dir.path()).iter().eq(&own));
        let installed = Walk::run(dir.path(), None, Purpose::Install).unwrap();
        assert!(installed.iter().any(|file| file == "lib/c.js"));
        assert_eq!(packed(dir.path(), &["lib"]), own);
        assert_eq!(packed(dir.path(), &["lib/**"]), own);
        assert_eq!(packed(dir.path(), &["lib/*.js"]), with_link);
        assert_eq!(packed(dir.path(), &["lib", "lib/c.js"]), with_link);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_outside_the_package_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        write_tree(tmp.path(), &["outside/a.js", "pkg/lib/a.js"]);
        for (link, target) in [("out", "../outside"), ("up", ".."), ("in", "lib")] {
            std::os::unix::fs::symlink(target, pkg.join(link)).unwrap();
        }
        let entries = ["out", "up", "in"].map(|entry| FilesEntry::parse(entry).unwrap());

        let read = Walk::run(&pkg, Some(&entries), Purpose::Publish).unwrap();

        assert_eq!(read, BTreeSet::from(["in/a.js".to_string()]));
    }

    #[cfg(unix)]
    #[test]
    fn pack_never_packs_a_file_from_outside_the_package() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        let pkg = tmp.path().join("pkg");
        write_tree(&pkg, &["README.md"]);
        std::os::unix::fs::symlink("../outside.txt", pkg.join("linked.js")).unwrap();
        let manifest = serde_json::json!({
            "name": "escape",
            "version": "1.0.0",
            "files": ["README.md", "../outside.txt"],
            "main": outside.to_str().unwrap(),
            "browser": "linked.js",
            "bin": {"a": "linked.js", "b": "../outside.txt"},
        });
        std::fs::write(pkg.join("package.json"), manifest.to_string()).unwrap();

        let (archive, _) = build_pack_archive(&pkg).unwrap();

        assert_eq!(archive.files, ["README.md", "package.json"]);
    }

    #[test]
    fn pack_archive_preserves_crlf_in_rewritten_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\r\n  \"name\": \"catalog-pack\",\r\n  \"version\": \"1.0.0\",\r\n  \"dependencies\": {\"foo\": \"catalog:\"}\r\n}\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "catalog:\n  foo: ^1.2.3\n",
        )
        .unwrap();

        let (archive, _) = build_pack_archive(dir.path()).unwrap();
        let packed = String::from_utf8(archived_package_json_bytes(&archive)).unwrap();

        assert!(packed.ends_with("\r\n"));
        assert!(packed.contains("\r\n  \"dependencies\""));
        assert!(!packed.replace("\r\n", "").contains('\n'));
    }

    fn write_tree(root: &Path, files: &[&str]) {
        for rel in files {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, b"x").unwrap();
        }
    }

    /// What a package with this `files` field packs besides package.json.
    fn packed(root: &Path, files: &[&str]) -> Vec<String> {
        let manifest = serde_json::json!({"name": "x", "version": "1.0.0", "files": files});
        std::fs::write(root.join("package.json"), manifest.to_string()).unwrap();
        let mut packed = build_pack_archive(root).unwrap().0.files;
        packed.retain(|rel| rel != "package.json");
        packed
    }

    fn collected(root: &Path) -> BTreeSet<String> {
        Walk::run(root, None, Purpose::Publish).unwrap()
    }

    #[test]
    fn npmignore_directory_pattern_excludes_subtree() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                "src/main.js",
                "dist/bundle.js",
                "dist/nested/x.js",
                "keep.js",
            ],
        );
        std::fs::write(dir.path().join(".npmignore"), "dist/\n").unwrap();
        let got = collected(dir.path());
        assert!(got.contains("src/main.js"));
        assert!(got.contains("keep.js"));
        assert!(!got.contains("dist/bundle.js"));
        assert!(!got.contains("dist/nested/x.js"));
    }

    #[test]
    fn npmignore_glob_pattern() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &["a.log", "nested/b.log", "keep.txt"]);
        std::fs::write(dir.path().join(".npmignore"), "*.log\n").unwrap();
        let got = collected(dir.path());
        assert!(got.contains("keep.txt"));
        assert!(!got.contains("a.log"));
        assert!(!got.contains("nested/b.log"));
    }

    #[test]
    fn npmignore_negation_re_includes() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &["build/a.js", "build/keep.js", "build/c.js"]);
        std::fs::write(
            dir.path().join(".npmignore"),
            "build/*.js\n!build/keep.js\n",
        )
        .unwrap();
        let got = collected(dir.path());
        assert!(got.contains("build/keep.js"));
        assert!(!got.contains("build/a.js"));
        assert!(!got.contains("build/c.js"));
    }

    #[test]
    fn npmignore_anchored_pattern_only_matches_root() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &["dist/a.js", "vendor/dist/b.js"]);
        std::fs::write(dir.path().join(".npmignore"), "/dist/\n").unwrap();
        let got = collected(dir.path());
        assert!(!got.contains("dist/a.js"));
        assert!(got.contains("vendor/dist/b.js"));
    }

    #[test]
    fn npmignore_double_star_matches_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &["a/__tests__/x.js", "a/b/__tests__/y.js", "a/keep.js"],
        );
        std::fs::write(dir.path().join(".npmignore"), "**/__tests__/\n").unwrap();
        let got = collected(dir.path());
        assert!(got.contains("a/keep.js"));
        assert!(!got.contains("a/__tests__/x.js"));
        assert!(!got.contains("a/b/__tests__/y.js"));
    }

    #[test]
    fn gitignore_used_when_no_npmignore() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &["a.tmp", "keep.js"]);
        std::fs::write(dir.path().join(".gitignore"), "*.tmp\n").unwrap();
        let got = collected(dir.path());
        assert!(got.contains("keep.js"));
        assert!(!got.contains("a.tmp"));
    }

    #[test]
    fn npmignore_takes_precedence_over_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &["a.tmp", "b.bak"]);
        // .gitignore would block *.bak; .npmignore should win and only block *.tmp.
        std::fs::write(dir.path().join(".gitignore"), "*.bak\n").unwrap();
        std::fs::write(dir.path().join(".npmignore"), "*.tmp\n").unwrap();
        let got = collected(dir.path());
        assert!(got.contains("b.bak"));
        assert!(!got.contains("a.tmp"));
    }
}
