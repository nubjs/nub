use miette::{Context, IntoDiagnostic, miette};

#[derive(Debug, usage_rs::Args)]
pub struct ImportArgs {
    /// Overwrite an existing aube-lock.yaml
    #[usage(long)]
    pub force: bool,
    /// Skip lifecycle scripts when the follow-up install runs.
    ///
    /// Accepted for compatibility — `aube import` today only writes the
    /// lockfile and does not chain into install, so this is a
    /// no-op, kept so wrappers that already pass it keep working.
    #[usage(
        long,
        hide,
        value_name = "BOOL",
        require_equals,
        default_missing = "true"
    )]
    pub ignore_scripts: Option<bool>,
    /// Write only the converted lockfile and skip linking
    /// `node_modules` afterwards.
    ///
    /// `aube import` already exits without touching `node_modules`
    /// today, so this flag is a no-op kept for compatibility — CI
    /// scripts that pass `--lockfile-only` keep working without
    /// complaint.
    #[usage(long)]
    pub lockfile_only: bool,
}

/// Convert an existing supported lockfile into aube-lock.yaml.
///
/// Detects `pnpm-lock.yaml`, `bun.lock`, `yarn.lock`,
/// `npm-shrinkwrap.json`, or `package-lock.json` in the current project
/// and writes an equivalent `aube-lock.yaml`. Normal `aube install`
/// already reads and updates supported existing lockfiles in place, so
/// `import` is only needed when a project intentionally wants to switch
/// to `aube-lock.yaml`.
pub async fn run(args: ImportArgs) -> miette::Result<()> {
    let _ = args.ignore_scripts; // parity no-op: import doesn't chain into install yet
    let _ = args.lockfile_only; // parity no-op: import already only writes the lockfile
    let cwd = crate::dirs::project_root()?;
    let _lock = crate::commands::take_project_lock(&cwd)?;

    let manifest = super::load_manifest(&cwd.join("package.json"))?;

    // Honor `gitBranchLockfile`: the destination is whichever aube
    // lockfile this branch would actually write through, so the
    // existence check matches what `write_lockfile` will produce.
    let aube_lock_name = aube_lockfile::aube_lock_filename(&cwd);
    let aube_lock = cwd.join(&aube_lock_name);
    if aube_lock.exists() && !args.force {
        return Err(miette!(
            "{aube_lock_name} already exists\n\
             Remove it first, or pass --force to overwrite"
        ));
    }

    let (mut graph, kind) = match aube_lockfile::parse_for_import(&cwd, &manifest) {
        Ok(pair) => pair,
        Err(aube_lockfile::Error::NotFound(_)) => {
            return Err(miette!(
                "no source lockfile found\n\
                 Expected one of: pnpm-lock.yaml, bun.lock, yarn.lock, npm-shrinkwrap.json, package-lock.json"
            ));
        }
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to parse source lockfile");
        }
    };

    let target = aube_lockfile::LockfileKind::Aube;
    super::install::backfill_imported_graph(&mut graph, kind, target, &cwd).await?;

    // install treats aube-lock.yaml as an already peer-resolved incumbent, so a
    // suffix-less source (npm / bun) has to be contextualized here or the
    // written lockfile is missing peer edges nothing downstream restores (#453).
    let graph = aube_resolver::peer_pass_for_import(graph, kind, &cwd, false)
        .map_err(|e| miette!("peer-context pass failed: {e}"))?;

    let pkg_count = graph.packages.len();
    aube_lockfile::write_lockfile(&cwd, &graph, &manifest)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to write {aube_lock_name}"))?;

    eprintln!(
        "Imported {pkg_count} packages from {} to {aube_lock_name}",
        kind.filename()
    );

    Ok(())
}
