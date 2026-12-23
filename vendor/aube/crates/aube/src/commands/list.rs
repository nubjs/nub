//! `aube list` / `ls` — print the resolved dependency tree.
//!
//! Reads `package.json` and the lockfile, walks the resolved graph, and
//! prints the root importer's direct deps (and optionally their transitive
//! subtrees) grouped by dependency type. Mirrors `pnpm list` / `npm ls`
//! closely enough that existing tooling regexes keep working.
//!
//! No state changes — this is a pure read. Doesn't touch `node_modules/`,
//! doesn't hit the network, doesn't take the project lock.

use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};
use aube_util::named_registry::plain_version;
use miette::{Context, IntoDiagnostic, miette};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::package_query::{NamePatterns, PackageQuery, Search};
use aube_workspace::selector::EffectiveFilter;

pub const AFTER_LONG_HELP: &str = "\
Examples:

  $ aube list
  my-app@1.0.0 /home/user/project

  dependencies:
  ├── express 4.19.2
  ├── lodash 4.17.21
  └── zod 3.23.8

  devDependencies:
  ├── typescript 5.4.5
  └── vitest 1.6.0

  # Show the full transitive tree
  $ aube list --depth Infinity
  my-app@1.0.0 /home/user/project

  dependencies:
  ├─┬ express 4.19.2
  │ ├── accepts 1.3.8
  │ ├── body-parser 1.20.2
  │ └── ...

  # Only direct production deps
  $ aube list --prod

  # Machine-readable: one path per line (real store locations)
  $ aube list --parseable
  /home/user/project
  /home/user/project/node_modules/.aube/express@4.19.2/node_modules/express
  /home/user/project/node_modules/.aube/lodash@4.17.21/node_modules/lodash

  # Show some packages, by name, glob or version
  $ aube list express '@types/*' zod@3

  # Show what leads to a package
  $ aube list accepts --depth 1

  # In a workspace, the root lists every project. Show the root's own packages
  $ aube list --filter .
";

#[derive(Debug, usage_rs::Args)]
pub struct ListArgs {
    /// Show only these packages (`react`, `@babel/*`, `react@18`)
    pub packages: Vec<String>,

    /// Show only devDependencies
    #[usage(short = 'D', long, conflicts = "--prod")]
    pub dev: bool,

    /// List globally-installed packages instead of the project's dependency tree
    #[usage(short = 'g', long)]
    pub global: bool,

    /// Show only production dependencies (skip devDependencies)
    #[usage(short = 'P', long, long = "production", conflicts = "--dev")]
    pub prod: bool,

    /// How deep to render the transitive tree.
    ///
    /// `0` (default) shows only the top-level direct deps. Pass
    /// `9999` (or any large number) for the full graph;
    /// `--depth=Infinity` is accepted for pnpm/npm compat.
    /// `--depth=-1` (pnpm spelling) lists project headers only —
    /// no direct or transitive deps.
    #[usage(long, default = "0", allow_negative_numbers)]
    pub depth: Depth,

    /// Output format: one of `default`, `json`, or `parseable`
    #[usage(long, value_enum, default_value_t = ListFormat::Default, default = "default")]
    pub format: ListFormat,

    /// Shortcut for `--format json`.
    ///
    /// Emit a JSON array of package entries.
    #[usage(long, conflicts = "--format")]
    pub json: bool,

    // Compatibility flag: aube already reads exclusively from the canonical lockfile.
    /// List packages from the lockfile only, without checking node_modules.
    #[usage(long)]
    pub lockfile_only: bool,

    /// Show version and path for each entry.
    ///
    /// Default output is already name + version; `--long` adds the
    /// store path for debugging.
    #[usage(long)]
    pub long: bool,

    /// Shortcut for `--format parseable`.
    ///
    /// Emit one tab-separated line per package.
    #[usage(long, conflicts("--format", "--json"))]
    pub parseable: bool,
}

#[derive(Debug, usage_rs::Args)]
pub struct LaArgs {
    #[usage(flatten)]
    pub args: ListArgs,
}

#[derive(Debug, usage_rs::Args)]
pub struct LlArgs {
    #[usage(flatten)]
    pub args: ListArgs,
}

/// Parsed `--depth` value. `include_direct=false` is the pnpm
/// `--depth=-1` shape: list project headers only, no deps. The `max`
/// field caps transitive expansion (0 = direct only, `usize::MAX` for
/// `--depth=Infinity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Depth {
    pub include_direct: bool,
    pub max: usize,
}

impl Depth {
    /// Whether to recurse past the direct-deps layer.
    fn includes_transitive(self) -> bool {
        self.include_direct && self.max >= 1
    }
}

/// `--depth=Infinity` is what pnpm/npm accept for "all the way down".
/// Map it to a very large number so we never actually stop walking.
/// `-1` is pnpm's spelling for "no deps at all" and disables even the
/// direct-deps layer (project header only) — distinct from `0`, which
/// shows direct deps and stops there.
fn parse_depth(s: &str) -> Result<Depth, String> {
    if s.eq_ignore_ascii_case("infinity") || s == "inf" {
        return Ok(Depth {
            include_direct: true,
            max: usize::MAX,
        });
    }
    if s == "-1" {
        return Ok(Depth {
            include_direct: false,
            max: 0,
        });
    }
    let max = s
        .parse::<usize>()
        .map_err(|e| format!("invalid depth {s:?}: {e}"))?;
    Ok(Depth {
        include_direct: true,
        max,
    })
}

impl std::str::FromStr for Depth {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_depth(value)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum, strum::Display, strum::EnumString,
)]
#[strum(serialize_all = "kebab-case")]
pub enum ListFormat {
    Default,
    Json,
    Parseable,
}

pub async fn run(args: ListArgs, filter: EffectiveFilter) -> miette::Result<()> {
    let _ = args.lockfile_only;

    if args.global {
        return run_global(&args);
    }
    let queries = PackageQuery::parse_all(&args.packages)?;

    // Workspace root wins over the nearest project root so `aube list`
    // run from inside `packages/foo/` reads the lockfile + manifest at
    // the workspace root instead of the subpackage (which has no
    // lockfile of its own). Plain single-project trees fall back to
    // the project root for free.
    let cwd = crate::dirs::workspace_or_project_root()?;

    // The effective output format, from `--format` or the `--parseable` /
    // `--json` shortcut flags.
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    let filter = if filter.is_empty() {
        default_filter(&cwd)?
    } else {
        filter
    };

    // When a workspace filter is set, resolve workspace + selectors
    // first so a no-match case exits before we try to read the
    // lockfile: silently with 0, as pnpm 12 does, or with an error
    // under `--fail-if-no-match`. The result is threaded into
    // `run_filtered` so we don't re-walk the workspace on the match
    // path.
    let selected = if !filter.is_empty() {
        let workspace_pkgs = aube_workspace::find_workspace_packages(&cwd)
            .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
        if workspace_pkgs.is_empty() {
            return Err(miette!(
                "{}: --filter requires a workspace root ({}, or package.json with a `workspaces` field) at or above {}",
                aube_util::cmd("list"),
                aube_util::workspace_markers(),
                cwd.display()
            ));
        }
        let mut selected = super::select_projects(&cwd, &workspace_pkgs, &filter, "list")?;
        if selected.is_empty() {
            return super::no_projects_matched(&cwd, &filter, super::NoMatchReport::Quiet);
        }
        // By folder, as pnpm lists them, which puts the root first.
        selected.sort_by(|a, b| a.dir.cmp(&b.dir));
        Some(selected)
    } else {
        None
    };

    // Read manifest (needed even for `list` — we print the project name/version
    // at the top, and the lockfile parser needs it for non-pnpm formats).
    // Pure-coordinator workspaces (pnpm-workspace.yaml at the root, no root
    // package.json) read as a default manifest so the lockfile parser still
    // gets the same shape it expects.
    let manifest = super::load_manifest_or_default(&cwd)?;

    // Lockfile may be absent in a brand-new project — treat that as "nothing
    // installed yet" rather than a hard error, and print an empty tree.
    let graph = match super::install::parse_installed_graph(&cwd, &manifest, false) {
        Ok(g) => g,
        // The projects themselves need no lockfile.
        Err(aube_lockfile::Error::NotFound(_))
            if format == ListFormat::Json || !args.depth.include_direct =>
        {
            LockfileGraph::default()
        }
        Err(aube_lockfile::Error::NotFound(_)) => {
            eprintln!(
                "No lockfile found. Run `{}` to populate node_modules.",
                aube_util::cmd("install")
            );
            return Ok(());
        }
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile");
        }
    };

    let dep_filter = DepFilter::from_flags(args.prod, args.dev);
    let search = Search::new(&graph, queries, args.depth.max);

    // Resolve `virtualStoreDirMaxLength` once so `--long` mode prints
    // the same `.aube/<name>` filename the linker actually wrote.
    // Passing the default would mis-report long dep_paths on projects
    // that customize the cap via `.npmrc`. `cwd` is the workspace root
    // when one exists, so subpackages inherit the root's settings
    // instead of falling back to defaults.
    let vstore_max_len = super::resolve_virtual_store_dir_max_length_for_cwd(&cwd);
    // Resolve `virtualStoreDir` too — without this, `--long` would
    // always print `./node_modules/.aube/...` even when the user has
    // relocated the virtual store (e.g. `virtualStoreDir=node_modules/vstore`
    // or an out-of-tree absolute path), pointing at a path that
    // doesn't exist.
    let vstore_prefix = super::format_virtual_store_display_prefix(
        &super::resolve_virtual_store_dir_for_cwd(&cwd),
        &cwd,
    );

    if let Some(selected) = selected {
        return run_filtered(
            &cwd,
            &manifest,
            &graph,
            &search,
            &args,
            dep_filter,
            &selected,
            vstore_max_len,
            &vstore_prefix,
        );
    }

    match format {
        ListFormat::Default => render_default(
            &cwd,
            &manifest,
            &graph,
            &search,
            &args,
            dep_filter,
            vstore_max_len,
            &vstore_prefix,
        )?,
        ListFormat::Json => render_json(&cwd, &manifest, &graph, &search, &args, dep_filter)?,
        ListFormat::Parseable => render_parseable(&graph, &search, &args, dep_filter)?,
    }

    Ok(())
}

use super::DepFilter;

/// What a `list` with no selector covers, as in pnpm: the project it runs in, or at
/// the root of a workspace every project. pnpm 10 lists the root alone there.
fn default_filter(workspace_root: &std::path::Path) -> miette::Result<EffectiveFilter> {
    let project = crate::dirs::find_project_root(&crate::dirs::cwd()?)
        .filter(|project| project.starts_with(workspace_root));
    let members = aube_workspace::find_workspace_packages(workspace_root).unwrap_or_default();
    Ok(match project {
        Some(project) if project != workspace_root => {
            if members.contains(&project) {
                EffectiveFilter::from_filters(["."])
            } else {
                EffectiveFilter::default()
            }
        }
        // A root that is its own only member is one project.
        _ if members.iter().any(|member| member != workspace_root)
            && aube_util::engine_context().list_covers_workspace =>
        {
            EffectiveFilter {
                recursive: true,
                ..EffectiveFilter::from_filters(["*"])
            }
        }
        _ => EffectiveFilter::default(),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_filtered(
    root: &std::path::Path,
    root_manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    dep_filter: DepFilter,
    selected: &[aube_workspace::selector::SelectedPackage],
    vstore_max_len: usize,
    vstore_prefix: &str,
) -> miette::Result<()> {
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    match format {
        ListFormat::Json => {
            let mut values = Vec::new();
            for pkg in selected {
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                values.push(json_importer_value(
                    &pkg.dir,
                    &pkg.manifest,
                    graph,
                    search,
                    args,
                    dep_filter,
                    &importer,
                ));
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Array(values))
                    .into_diagnostic()
                    .wrap_err("failed to serialize list output")?
            );
        }
        ListFormat::Default => {
            let mut printed = false;
            for pkg in selected {
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                if !is_listed(graph, search, args, dep_filter, &importer) {
                    continue;
                }
                if printed {
                    println!();
                }
                printed = true;
                render_default_for_importer(
                    &pkg.dir,
                    &pkg.manifest,
                    graph,
                    search,
                    args,
                    dep_filter,
                    &importer,
                    vstore_max_len,
                    vstore_prefix,
                )?;
            }
        }
        ListFormat::Parseable => {
            for pkg in selected {
                // Lead with the package's directory so consumers can
                // find each filtered project on its own line — this is
                // the pnpm `list --filter … --parseable` shape, and
                // works correctly with `--depth=-1` when no deps are
                // listed. The unfiltered `render_parseable` path keeps
                // the legacy deps-only format that other tools depend
                // on (test/list.bats asserts 3-field tab-separated
                // lines).
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                if !is_listed(graph, search, args, dep_filter, &importer) {
                    continue;
                }
                println!("{}", pkg.dir.display());
                render_parseable_for_importer(graph, search, args, dep_filter, &importer)?;
            }
        }
    }

    // Keep root_manifest intentionally referenced so future refactors do not
    // accidentally move the root lockfile parse below selection.
    let _ = root_manifest;
    Ok(())
}

/// `aube list -g` — enumerate globally-installed packages. Works entirely
/// off the global directory; no project, no lockfile, no network.
fn run_global(args: &ListArgs) -> miette::Result<()> {
    let layout = super::global::GlobalLayout::resolve()?;
    let mut packages = super::global::scan_packages(&layout.pkg_dir);
    packages.sort_by(|a, b| a.aliases.first().cmp(&b.aliases.first()));

    // For each alias, read its installed version from the install dir's
    // node_modules/<alias>/package.json.
    let patterns = NamePatterns::new(&args.packages);
    let mut rows: Vec<(String, String, std::path::PathBuf)> = Vec::new();
    for pkg in &packages {
        for alias in &pkg.aliases {
            if !patterns.matches(alias) {
                continue;
            }
            // Match what `global::link_bins` wrote: each per-package
            // install dir honors the user's `modulesDir` setting, so
            // reading back from `node_modules/` hardcoded would miss
            // everything `aube add -g` put in a custom outer dir.
            let manifest = super::project_modules_dir(&pkg.install_dir)
                .join(alias)
                .join("package.json");
            let version = aube_util::package_json::load::<serde_json::Value>(&manifest)
                .ok()
                .and_then(|v| {
                    v.get("version")
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "?".to_string());
            rows.push((alias.clone(), version, pkg.install_dir.clone()));
        }
    }

    // Resolve format the same way the local path does so `--format json`
    // / `--format parseable` work in addition to the `--json`/`--parseable`
    // shortcut flags.
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    match format {
        ListFormat::Json => {
            let entries: Vec<serde_json::Value> = rows
                .iter()
                .map(|(name, version, path)| {
                    serde_json::json!({
                        "name": name,
                        "version": version,
                        "path": path.to_string_lossy(),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&entries)
                    .into_diagnostic()
                    .wrap_err("failed to serialize JSON output")?
            );
        }
        ListFormat::Parseable => {
            for (name, version, path) in &rows {
                println!("{}\t{name}\t{version}", path.display());
            }
        }
        ListFormat::Default => {
            if packages.is_empty() {
                eprintln!("(no global packages installed)");
                return Ok(());
            }
            if rows.is_empty() {
                eprintln!("(no matching global packages)");
                return Ok(());
            }
            println!("{}", layout.pkg_dir.display());
            let last_idx = rows.len().saturating_sub(1);
            for (i, (name, version, path)) in rows.iter().enumerate() {
                let name = aube_util::terminal::sanitize_inline(name);
                let version = aube_util::terminal::sanitize_inline(version);
                let connector = if i == last_idx {
                    "└── "
                } else {
                    "├── "
                };
                if args.long {
                    println!("{connector}{name} {version} ({})", path.display());
                } else {
                    println!("{connector}{name} {version}");
                }
            }
        }
    }
    Ok(())
}

/// Whether the text formats list a project at all. pnpm leaves out one that holds
/// none of the packages named.
fn is_listed(
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
) -> bool {
    if !search.is_active() || !args.depth.include_direct {
        return true;
    }
    let roots = group_roots(graph, importer, filter, search);
    !(roots.prod.is_empty() && roots.dev.is_empty() && roots.optional.is_empty())
}

/// Default tree output, pnpm-style.
#[allow(clippy::too_many_arguments)]
fn render_default(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
    vstore_max_len: usize,
    vstore_prefix: &str,
) -> miette::Result<()> {
    if !is_listed(graph, search, args, filter, ".") {
        return Ok(());
    }
    render_default_for_importer(
        cwd,
        manifest,
        graph,
        search,
        args,
        filter,
        ".",
        vstore_max_len,
        vstore_prefix,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_default_for_importer(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
    vstore_max_len: usize,
    vstore_prefix: &str,
) -> miette::Result<()> {
    let project_name = manifest.name.as_deref().unwrap_or("(unnamed)");
    let project_version = manifest.version.as_deref().unwrap_or("");
    let project_name = aube_util::terminal::sanitize_inline(project_name);
    let project_version = aube_util::terminal::sanitize_inline(project_version);
    let project_path = cwd.display();
    println!("{project_name}@{project_version} {project_path}");
    println!();

    // `--depth=-1` lists project headers only — skip dep enumeration
    // entirely. Pnpm's spelling for this case is to suppress everything
    // beyond the project line.
    if !args.depth.include_direct {
        return Ok(());
    }

    let grouped = group_roots(graph, importer, filter, search);
    let sanitize_tree = graph_needs_terminal_sanitization(graph);
    if grouped.prod.is_empty() && grouped.dev.is_empty() && grouped.optional.is_empty() {
        println!("(no dependencies)");
        return Ok(());
    }

    if !grouped.prod.is_empty() {
        println!("dependencies:");
        render_section(
            graph,
            search,
            &grouped.prod,
            args,
            importer,
            vstore_max_len,
            vstore_prefix,
            sanitize_tree,
        )?;
    }
    if !grouped.optional.is_empty() {
        if !grouped.prod.is_empty() {
            println!();
        }
        println!("optionalDependencies:");
        render_section(
            graph,
            search,
            &grouped.optional,
            args,
            importer,
            vstore_max_len,
            vstore_prefix,
            sanitize_tree,
        )?;
    }
    if !grouped.dev.is_empty() {
        if !grouped.prod.is_empty() || !grouped.optional.is_empty() {
            println!();
        }
        println!("devDependencies:");
        render_section(
            graph,
            search,
            &grouped.dev,
            args,
            importer,
            vstore_max_len,
            vstore_prefix,
            sanitize_tree,
        )?;
    }

    Ok(())
}

struct GroupedRoots<'g> {
    prod: Vec<&'g DirectDep>,
    dev: Vec<&'g DirectDep>,
    optional: Vec<&'g DirectDep>,
}

fn group_roots<'g>(
    graph: &'g LockfileGraph,
    importer: &str,
    filter: DepFilter,
    search: &Search,
) -> GroupedRoots<'g> {
    let mut prod = Vec::new();
    let mut dev = Vec::new();
    let mut optional = Vec::new();
    for dep in graph
        .importers
        .get(importer)
        .map(|v| v.as_slice())
        .unwrap_or(&[])
    {
        if !filter.keeps(graph, importer, dep) {
            continue;
        }
        if !search.shows(&dep.name, &dep.dep_path, 0, &mut BTreeSet::new()) {
            continue;
        }
        match dep.dep_type {
            DepType::Production => prod.push(dep),
            DepType::Dev => dev.push(dep),
            DepType::Optional => optional.push(dep),
        }
    }
    prod.sort_by(|a, b| a.name.cmp(&b.name));
    dev.sort_by(|a, b| a.name.cmp(&b.name));
    optional.sort_by(|a, b| a.name.cmp(&b.name));
    GroupedRoots {
        prod,
        dev,
        optional,
    }
}

/// Print one section (dependencies / devDependencies / optionalDependencies)
/// as a tree, honoring `--depth` for transitive expansion.
#[allow(clippy::too_many_arguments)]
fn render_section(
    graph: &LockfileGraph,
    search: &Search,
    roots: &[&DirectDep],
    args: &ListArgs,
    importer: &str,
    vstore_max_len: usize,
    vstore_prefix: &str,
    sanitize_tree: bool,
) -> miette::Result<()> {
    let last_idx = roots.len().saturating_sub(1);
    for (i, dep) in roots.iter().enumerate() {
        let is_last = i == last_idx;
        let connector = if is_last { "└── " } else { "├── " };
        let pkg = graph.get_package(&dep.dep_path);
        let version = pkg.map_or(Cow::Borrowed("?"), |p| p.version_label(importer));
        let name = if sanitize_tree {
            aube_util::terminal::sanitize_inline(&dep.name)
        } else {
            Cow::Borrowed(dep.name.as_str())
        };
        let version = if sanitize_tree {
            aube_util::terminal::sanitize_inline(&version)
        } else {
            version
        };
        let extra = if args.long {
            let filename = aube_lockfile::dep_path_filename::dep_path_to_filename(
                &dep.dep_path,
                vstore_max_len,
            );
            let filename = if sanitize_tree {
                aube_util::terminal::sanitize_inline(&filename)
            } else {
                Cow::Borrowed(filename.as_str())
            };
            format!("  ({vstore_prefix}{filename})")
        } else {
            String::new()
        };
        println!("{connector}{name} {version}{extra}");

        if args.depth.includes_transitive()
            && let Some(pkg) = pkg
        {
            let child_prefix = if is_last { "    " } else { "│   " };
            let mut visited: BTreeSet<String> = BTreeSet::new();
            // Pre-seed with the root's own dep_path so a root→root cycle is
            // caught on the first re-encounter, not one level too late.
            visited.insert(dep.dep_path.clone());
            render_subtree(
                graph,
                search,
                pkg,
                child_prefix,
                args,
                importer,
                1,
                &mut visited,
                vstore_max_len,
                vstore_prefix,
                sanitize_tree,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_subtree(
    graph: &LockfileGraph,
    search: &Search,
    pkg: &LockedPackage,
    prefix: &str,
    args: &ListArgs,
    importer: &str,
    current_depth: usize,
    visited: &mut BTreeSet<String>,
    vstore_max_len: usize,
    vstore_prefix: &str,
    sanitize_tree: bool,
) {
    if current_depth > args.depth.max {
        return;
    }
    let children = shown_children(search, pkg, current_depth, visited);
    let last = children.len().saturating_sub(1);
    for (i, (name, version, dep_path)) in children.into_iter().enumerate() {
        let is_last = i == last;
        let connector = if is_last { "└── " } else { "├── " };
        let label = edge_label(graph, importer, &dep_path, version);
        let (display_name, display_version) = if sanitize_tree {
            (
                aube_util::terminal::sanitize_inline(name),
                aube_util::terminal::sanitize_inline(&label),
            )
        } else {
            (Cow::Borrowed(name.as_str()), Cow::Borrowed(&*label))
        };
        let extra = if args.long {
            let filename =
                aube_lockfile::dep_path_filename::dep_path_to_filename(&dep_path, vstore_max_len);
            let filename = if sanitize_tree {
                aube_util::terminal::sanitize_inline(&filename)
            } else {
                Cow::Borrowed(filename.as_str())
            };
            format!("  ({vstore_prefix}{filename})")
        } else {
            String::new()
        };
        // Cycle guard: if we've already printed this dep_path in the current
        // walk, mark it as deduped instead of recursing forever.
        let cycle_marker = if visited.contains(&dep_path) {
            " (cycle)"
        } else {
            ""
        };
        println!("{prefix}{connector}{display_name} {display_version}{extra}{cycle_marker}");

        if cycle_marker.is_empty() {
            visited.insert(dep_path.clone());
            if let Some(child) = graph.get_package(&dep_path) {
                let nested_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
                render_subtree(
                    graph,
                    search,
                    child,
                    &nested_prefix,
                    args,
                    importer,
                    current_depth + 1,
                    visited,
                    vstore_max_len,
                    vstore_prefix,
                    sanitize_tree,
                );
            }
            visited.remove(&dep_path);
        }
    }
}

/// The dependencies of `pkg` that a listing shows `depth` edges below a direct
/// dependency: name, version and key of each.
fn shown_children<'p>(
    search: &Search,
    pkg: &'p LockedPackage,
    depth: usize,
    visited: &mut BTreeSet<String>,
) -> Vec<(&'p String, &'p String, String)> {
    pkg.dependencies
        .iter()
        .map(|(name, version)| (name, version, search.child(name, version)))
        .filter(|(name, _, dep_path)| search.shows(name, dep_path, depth, visited))
        .collect()
}

/// What a dependency edge prints as: the label of a package from outside the
/// registry, whose key the edge holds, a hash (`link+<16 hex>`) no reader
/// recognizes. Any other edge says its version itself.
fn edge_label<'a>(
    graph: &'a LockfileGraph,
    importer: &str,
    dep_path: &str,
    tail: &'a str,
) -> Cow<'a, str> {
    graph
        .get_package(dep_path)
        .filter(|pkg| pkg.local_source.is_some())
        .map_or_else(
            || Cow::Borrowed(plain_version(aube_lockfile::locked_key(tail))),
            |pkg| pkg.version_label(importer),
        )
}

fn graph_needs_terminal_sanitization(graph: &LockfileGraph) -> bool {
    graph.importers.values().flatten().any(|dep| {
        aube_util::terminal::needs_inline_sanitization(&dep.name)
            || aube_util::terminal::needs_inline_sanitization(&dep.dep_path)
    }) || graph.packages.values().any(|pkg| {
        aube_util::terminal::needs_inline_sanitization(&pkg.version)
            || aube_util::terminal::needs_inline_sanitization(&pkg.version_label("."))
            || pkg.dependencies.iter().any(|(name, version)| {
                aube_util::terminal::needs_inline_sanitization(name)
                    || aube_util::terminal::needs_inline_sanitization(version)
            })
    })
}

/// JSON output: a single array with one entry per root importer (matching
/// `pnpm list --json`). Each entry contains `name`, `version`, `path`,
/// and nested `dependencies` / `devDependencies` / `optionalDependencies`
/// maps keyed by name.
fn render_json(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
) -> miette::Result<()> {
    let output = serde_json::Value::Array(vec![json_importer_value(
        cwd, manifest, graph, search, args, filter, ".",
    )]);
    println!(
        "{}",
        serde_json::to_string_pretty(&output)
            .into_diagnostic()
            .wrap_err("failed to serialize list output")?
    );
    Ok(())
}

fn json_importer_value(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
    importer_path: &str,
) -> serde_json::Value {
    let grouped = group_roots(graph, importer_path, filter, search);

    let mut importer = serde_json::Map::new();
    importer.insert(
        "name".to_string(),
        serde_json::Value::String(
            manifest
                .name
                .clone()
                .unwrap_or_else(|| "(unnamed)".to_string()),
        ),
    );
    if let Some(v) = manifest.version.clone() {
        importer.insert("version".to_string(), serde_json::Value::String(v));
    }
    importer.insert(
        "path".to_string(),
        serde_json::Value::String(cwd.display().to_string()),
    );

    // `--depth=-1` lists project headers only — emit just name/version/path
    // and skip the dep maps. Pnpm's JSON output mirrors this shape.
    if !args.depth.include_direct {
        return serde_json::Value::Object(importer);
    }

    if !grouped.prod.is_empty() {
        importer.insert(
            "dependencies".to_string(),
            serde_json::Value::Object(build_json_deps(
                graph,
                search,
                &grouped.prod,
                args,
                importer_path,
            )),
        );
    }
    if !grouped.dev.is_empty() {
        importer.insert(
            "devDependencies".to_string(),
            serde_json::Value::Object(build_json_deps(
                graph,
                search,
                &grouped.dev,
                args,
                importer_path,
            )),
        );
    }
    if !grouped.optional.is_empty() {
        importer.insert(
            "optionalDependencies".to_string(),
            serde_json::Value::Object(build_json_deps(
                graph,
                search,
                &grouped.optional,
                args,
                importer_path,
            )),
        );
    }

    serde_json::Value::Object(importer)
}

fn build_json_deps(
    graph: &LockfileGraph,
    search: &Search,
    roots: &[&DirectDep],
    args: &ListArgs,
    importer: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for dep in roots {
        let pkg = graph.get_package(&dep.dep_path);
        let mut entry = serde_json::Map::new();
        if let Some(pkg) = pkg {
            entry.insert(
                "version".to_string(),
                serde_json::Value::String(pkg.version_label(importer).into_owned()),
            );
        }
        if args.depth.includes_transitive()
            && let Some(pkg) = pkg
        {
            let mut visited: BTreeSet<String> = BTreeSet::new();
            visited.insert(dep.dep_path.clone());
            let children = build_json_subtree(graph, search, pkg, args, importer, 1, &mut visited);
            if !children.is_empty() {
                entry.insert(
                    "dependencies".to_string(),
                    serde_json::Value::Object(children),
                );
            }
        }
        out.insert(dep.name.clone(), serde_json::Value::Object(entry));
    }
    out
}

fn build_json_subtree(
    graph: &LockfileGraph,
    search: &Search,
    pkg: &LockedPackage,
    args: &ListArgs,
    importer: &str,
    current_depth: usize,
    visited: &mut BTreeSet<String>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    if current_depth > args.depth.max {
        return out;
    }
    for (name, version, dep_path) in shown_children(search, pkg, current_depth, visited) {
        let mut entry = serde_json::Map::new();
        entry.insert(
            "version".to_string(),
            serde_json::Value::String(edge_label(graph, importer, &dep_path, version).into_owned()),
        );

        if visited.contains(&dep_path) {
            entry.insert("cycle".to_string(), serde_json::Value::Bool(true));
        } else {
            visited.insert(dep_path.clone());
            if let Some(child) = graph.get_package(&dep_path) {
                let children = build_json_subtree(
                    graph,
                    search,
                    child,
                    args,
                    importer,
                    current_depth + 1,
                    visited,
                );
                if !children.is_empty() {
                    entry.insert(
                        "dependencies".to_string(),
                        serde_json::Value::Object(children),
                    );
                }
            }
            visited.remove(&dep_path);
        }

        out.insert(name.clone(), serde_json::Value::Object(entry));
    }
    out
}

/// Parseable output: one line per package, tab-separated
/// `<dep_path>\t<name>\t<version>`. Matches `pnpm list --parseable` closely
/// enough for shell pipelines; depth-limited walk, no tree characters.
fn render_parseable(
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
) -> miette::Result<()> {
    render_parseable_for_importer(graph, search, args, filter, ".")
}

fn render_parseable_for_importer(
    graph: &LockfileGraph,
    search: &Search,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
) -> miette::Result<()> {
    // `--depth=-1` lists project headers only — skip dep enumeration
    // entirely so the only thing on stdout is the importer dir line
    // emitted by the caller. Without this guard, projects with deps
    // would still print dep records that pnpm suppresses.
    if !args.depth.include_direct {
        return Ok(());
    }

    let grouped = group_roots(graph, importer, filter, search);

    // Collect roots + transitives (respecting --depth) into a BTreeMap so
    // output is stable and deduplicated. Breadth first, so each package is opened
    // where it is nearest to a root and has the most of `--depth` left.
    let mut out: BTreeMap<String, &LockedPackage> = BTreeMap::new();
    let mut queue: VecDeque<(&LockedPackage, usize)> = VecDeque::new();
    for dep in grouped
        .prod
        .iter()
        .chain(grouped.optional.iter())
        .chain(grouped.dev.iter())
    {
        if let Some(pkg) = graph.get_package(&dep.dep_path)
            && out.insert(dep.dep_path.clone(), pkg).is_none()
        {
            queue.push_back((pkg, 1));
        }
    }
    while let Some((pkg, depth)) = queue.pop_front() {
        if depth > args.depth.max {
            break;
        }
        for (_, _, dep_path) in shown_children(search, pkg, depth, &mut BTreeSet::new()) {
            if !out.contains_key(&dep_path)
                && let Some(child) = graph.get_package(&dep_path)
            {
                out.insert(dep_path, child);
                queue.push_back((child, depth + 1));
            }
        }
    }

    for (dep_path, pkg) in &out {
        let dep_path = aube_lockfile::locked_key(dep_path);
        println!("{dep_path}\t{}\t{}", pkg.name, pkg.version_label(importer));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};

    fn mk_pkg(name: &str, version: &str, deps: &[(&str, &str)]) -> LockedPackage {
        let mut dependencies = BTreeMap::new();
        for (n, v) in deps {
            dependencies.insert((*n).to_string(), (*v).to_string());
        }
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            integrity: None,
            dependencies,
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        }
    }

    // Regression guard for greptile feedback on PR #36: a root→root cycle
    // (a@1.0.0 → b@1.0.0 → a@1.0.0) must be tagged on the first re-encounter
    // of the root. That requires pre-seeding `visited` with the root's own
    // dep_path before descending.
    #[test]
    fn json_subtree_tags_root_cycle_on_first_reencounter() {
        let a = mk_pkg("a", "1.0.0", &[("b", "1.0.0")]);
        let b = mk_pkg("b", "1.0.0", &[("a", "1.0.0")]);
        let mut packages = BTreeMap::new();
        packages.insert("a@1.0.0".to_string(), a.clone());
        packages.insert("b@1.0.0".to_string(), b);
        let graph = LockfileGraph {
            importers: BTreeMap::new(),
            packages,
            ..Default::default()
        };

        let args = ListArgs {
            packages: Vec::new(),
            dev: false,
            prod: false,
            global: false,
            depth: Depth {
                include_direct: true,
                max: usize::MAX,
            },
            format: ListFormat::Json,
            json: true,
            long: false,
            lockfile_only: false,
            parseable: false,
        };

        let mut visited: BTreeSet<String> = BTreeSet::new();
        visited.insert("a@1.0.0".to_string());
        let everything = Search::new(&graph, Vec::new(), usize::MAX);
        let children = build_json_subtree(&graph, &everything, &a, &args, ".", 1, &mut visited);

        let b_entry = children.get("b").expect("b missing");
        let b_obj = b_entry.as_object().unwrap();
        assert!(b_obj.get("cycle").is_none(), "b should not be a cycle");
        let b_deps = b_obj
            .get("dependencies")
            .and_then(|v| v.as_object())
            .expect("b.dependencies missing");
        let a_entry = b_deps.get("a").expect("a missing under b");
        let a_obj = a_entry.as_object().unwrap();
        assert_eq!(a_obj.get("cycle"), Some(&serde_json::Value::Bool(true)));
        assert!(
            a_obj.get("dependencies").is_none(),
            "cycled node should not recurse further"
        );
    }

    #[test]
    fn a_local_dependency_is_listed_by_its_specifier() {
        let local = LocalSource::Link("packages/react".into());
        let key = local.dep_path("react");
        let tail = key.strip_prefix("react@").unwrap().to_string();
        let store = mk_pkg("store", "1.2.0", &[("react", tail.as_str())]);
        let react = LockedPackage::without_version("react", local);
        let graph = LockfileGraph {
            packages: BTreeMap::from([("store@1.2.0".to_string(), store.clone()), (key, react)]),
            ..Default::default()
        };
        let args = ListArgs {
            packages: Vec::new(),
            dev: false,
            prod: false,
            global: false,
            depth: Depth {
                include_direct: true,
                max: usize::MAX,
            },
            format: ListFormat::Json,
            json: true,
            long: false,
            lockfile_only: false,
            parseable: false,
        };
        let everything = Search::new(&graph, Vec::new(), usize::MAX);
        let children = build_json_subtree(
            &graph,
            &everything,
            &store,
            &args,
            ".",
            1,
            &mut BTreeSet::new(),
        );
        assert_eq!(
            children["react"]["version"],
            serde_json::Value::String("link:packages/react".to_string())
        );
    }

    #[test]
    fn tree_sanitization_scan_detects_formatting_in_dependency_labels() {
        let safe = LockfileGraph {
            packages: BTreeMap::from([(
                "root@1.0.0".to_string(),
                mk_pkg("root", "1.0.0", &[("child", "2.0.0")]),
            )]),
            ..Default::default()
        };
        assert!(!graph_needs_terminal_sanitization(&safe));

        let unsafe_path_graph = LockfileGraph {
            importers: BTreeMap::from([(
                ".".to_string(),
                vec![DirectDep {
                    name: "child".to_string(),
                    dep_path: "child@2.0.0\u{202E}".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("2.0.0".to_string()),
                }],
            )]),
            ..Default::default()
        };
        assert!(graph_needs_terminal_sanitization(&unsafe_path_graph));

        let unsafe_graph = LockfileGraph {
            packages: BTreeMap::from([(
                "root@1.0.0".to_string(),
                mk_pkg("root", "1.0.0", &[("chi\u{202E}ld", "2.0.0")]),
            )]),
            ..Default::default()
        };
        assert!(graph_needs_terminal_sanitization(&unsafe_graph));
    }
}
