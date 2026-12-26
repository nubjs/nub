//! `aube fetch` — populate the global store from a lockfile without linking.
//!
//! Mirrors pnpm's `pnpm fetch`: reads `pnpm-lock.yaml` (or any other
//! supported lockfile) and downloads every tarball into the global
//! content-addressable store. It does **not** create `node_modules/`,
//! and it does **not** require `package.json` to exist. The primary use
//! case is Docker builds that want to cache dependencies in an early
//! layer keyed only on the lockfile.

use super::locked_versions::{LockedGate, LockedPolicy};
use super::{install, make_client};
use crate::diagnostic::IntoDiagnostic;
use aube_lockfile::LockedPackage;
use aube_util::engine_context;
use miette::{Context, miette};
use std::collections::BTreeMap;

#[derive(Debug, usage_rs::Args)]
pub struct FetchArgs {
    /// Download only `devDependencies`.
    #[usage(long, short = 'D', conflicts = "--prod")]
    pub dev: bool,

    /// Skip `devDependencies`.
    #[usage(long, short = 'P', conflicts = "--dev")]
    pub prod: bool,

    // A fetch reads no pnpmfile and runs no script, so there is nothing for these to turn off.
    /// Use no pnpmfile.
    #[usage(
        long,
        hide,
        value_name = "BOOL",
        require_equals,
        default_missing = "true"
    )]
    pub ignore_pnpmfile: Option<bool>,

    /// Skip lifecycle scripts.
    #[usage(
        long,
        hide,
        value_name = "BOOL",
        require_equals,
        default_missing = "true"
    )]
    pub ignore_scripts: Option<bool>,

    /// Skip `optionalDependencies`.
    #[usage(long)]
    pub no_optional: bool,
    #[usage(flatten)]
    pub cache: crate::cli_args::OfflineArgs,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::HiddenLockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

pub async fn run(args: FetchArgs) -> miette::Result<()> {
    args.cache.install_overrides();
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    let cwd = super::lockfile_project_dir(&crate::dirs::project_root_or_cwd()?);
    let _lock = super::take_project_lock(&cwd)?;
    let start = std::time::Instant::now();

    // package.json is optional — aube fetch is meant to run in a directory
    // that only has a lockfile (Docker cache-warming layer). When present,
    // it's needed so yarn.lock can classify direct deps; for pnpm-lock.yaml
    // the manifest is effectively unused by the parser.
    let manifest_path = cwd.join("package.json");
    let manifest = if manifest_path.exists() {
        super::load_manifest(&manifest_path)?
    } else {
        // Minimal empty manifest so parse_lockfile_with_kind's signature is happy.
        serde_json::from_str::<aube_manifest::PackageJson>("{}").into_diagnostic()?
    };

    let (mut graph, kind) = match aube_lockfile::parse_lockfile_with_kind(&cwd, &manifest) {
        Ok(pair) => pair,
        Err(aube_lockfile::Error::NotFound(_)) => {
            return Err(miette!(
                "no lockfile found — {} requires a lockfile \
                 (pnpm-lock.yaml, yarn.lock, package-lock.json, npm-shrinkwrap.json, or bun.lock)",
                aube_util::cmd("fetch")
            ));
        }
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile");
        }
    };

    // pnpm took the option before that and fetched them anyway.
    let no_optional = args.no_optional && engine_context().pnpm_reaches((11, 28, 1));
    let is_partial = args.prod || args.dev || no_optional;
    // yarn.lock and bun.lock don't record dep type on their own entries —
    // classification is derived from package.json at parse time. Without a
    // manifest, a partial fetch would silently fetch zero packages because no
    // project has a dependency. Error loudly instead.
    if is_partial
        && !manifest_path.exists()
        && matches!(
            kind,
            aube_lockfile::LockfileKind::Yarn
                | aube_lockfile::LockfileKind::YarnBerry
                | aube_lockfile::LockfileKind::Bun
        )
    {
        return Err(miette!(
            "--prod, --dev, and --no-optional need a package.json when reading {}\n\
             help: add package.json (even an empty `{{}}` with dependencies), \
             or omit the flag to fetch all packages",
            kind.filename()
        ));
    }

    let network_mode = super::global_network_mode();
    super::refuse_misplaced_packages(&cwd, &graph, network_mode).await?;

    let total_packages = graph.packages.len();

    let files = crate::commands::FileSources::load(&cwd);
    let raw_workspace = crate::commands::workspace_yaml_settings(&cwd);
    let env = aube_settings::values::process_env();
    let ctx = files.ctx(&raw_workspace, env, &[]);
    let sources = install::allowed_sources(&ctx)?;
    if sources != aube_util::AllowedSources::default() {
        // An optional package that isn't allowed is left out, as in an install.
        let filter = aube_resolver::OptionalFilter {
            supported: aube_resolver::SupportedArchitectures {
                accept_all: true,
                ..Default::default()
            },
            sources,
            ..Default::default()
        };
        aube_resolver::platform::filter_graph(&mut graph, &filter);
    }

    // Default: everything in the lockfile.
    let filtered: BTreeMap<String, LockedPackage> = if is_partial {
        let filter = super::DepFilter::from_flags(args.prod, args.dev);
        super::collect_dep_closure(&graph, filter, no_optional)
            .into_iter()
            .map(|(dep_path, pkg)| (dep_path, pkg.clone()))
            .collect()
    } else {
        graph.packages.clone()
    };
    aube_resolver::refuse_locked_sources(&filtered, &graph.importers, &sources)?;

    eprintln!(
        "Fetching {} of {} from {}",
        filtered.len(),
        pluralizer::pluralize("package", total_packages as isize, true),
        kind.filename()
    );

    let store = std::sync::Arc::new(super::open_store(&cwd)?);
    let client = std::sync::Arc::new(make_client(&cwd));

    // `aube fetch` is a prefetch-only operation: the user is asking
    // us to populate the global store without running any scripts
    // against their tree, so git deps
    // with a `prepare` script get imported as-is instead of
    // triggering a nested install inside the clone.
    //
    // `git_shallow_hosts` is resolved from the project's `.npmrc` /
    // `pnpm-workspace.yaml` here before we hand the list off to
    // `fetch_packages`, so callers that invoke `aube fetch` from
    // inside a project pick up that project's configuration without
    // any extra CLI plumbing.
    let git_shallow_hosts = aube_settings::resolved::git_shallow_hosts(&ctx);
    let mut locked_gate = LockedGate::start(
        &LockedPolicy::resolve(&ctx)?,
        &cwd,
        &ctx,
        network_mode,
        Some(&graph),
        |_| {
            let packages = filtered.clone();
            let fetched = aube_lockfile::LockfileGraph {
                packages,
                ..Default::default()
            };
            Some((store.clone(), fetched))
        },
    );
    let (_indices, cached, fetched) = install::fetch_packages(
        &filtered,
        &store,
        client,
        None,
        super::LifecycleScripts::OFF,
        /*git_prepare_depth=*/ 0,
        git_shallow_hosts,
    )
    .await?;
    locked_gate.pass(None).await?;

    eprintln!(
        "Fetched {} package{} ({cached} cached, {fetched} downloaded) in {:.0?}",
        filtered.len(),
        if filtered.len() == 1 { "" } else { "s" },
        start.elapsed()
    );

    Ok(())
}
