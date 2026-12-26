use std::path::{Path, PathBuf};

use crate::diagnostic::IntoDiagnostic;
use miette::{Context, miette};

use super::DepFilter;

pub(crate) fn retarget_cwd(path: &Path) -> miette::Result<()> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().into_diagnostic()?.join(path)
    };
    std::env::set_current_dir(&path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to chdir into {}", path.display()))?;
    crate::dirs::set_cwd(&path)?;
    Ok(())
}

/// Parse the project lockfile, mapping `NotFound` to a user-facing hint
/// that includes `context` (e.g. `"aube audit"`).
pub(crate) fn load_graph(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
    missing_hint: &str,
) -> miette::Result<aube_lockfile::LockfileGraph> {
    match super::install::parse_project_lockfile(project_dir, manifest) {
        Ok(g) => Ok(g),
        Err(aube_lockfile::Error::NotFound(_)) => Err(miette!("{missing_hint}")),
        Err(e) => Err(miette::Report::new(e)).wrap_err("failed to parse lockfile"),
    }
}

/// The folder whose lockfile covers the project at `project_dir`, as an install picks
/// it: the root of its workspace, unless each project has its own. A lockfile the
/// project was left with loses to the one it shares.
pub(crate) fn lockfile_project_dir(project_dir: &Path) -> PathBuf {
    let has_lockfile = |dir: &Path| aube_lockfile::lockfile_to_read(dir).is_some();
    let shares = |root: &PathBuf| {
        super::install::unshared_lockfile_workspace_root(project_dir).is_none()
            && (!has_lockfile(project_dir)
                || has_lockfile(root)
                    && aube_workspace::find_workspace_packages(root)
                        .is_ok_and(|projects| projects.iter().any(|dir| dir == project_dir)))
    };
    crate::dirs::find_workspace_root(project_dir)
        .filter(shares)
        .unwrap_or_else(|| project_dir.to_path_buf())
}

/// Collect the transitive dep-path closure reachable from the filtered
/// dependencies of every project in the lockfile, keyed by dep_path for
/// stable iteration. Used by audit, sbom, and anything else that needs
/// "which packages would apply if the user ran install in this mode".
pub(crate) fn collect_dep_closure(
    graph: &aube_lockfile::LockfileGraph,
    filter: DepFilter,
    no_optional: bool,
) -> std::collections::BTreeMap<String, &aube_lockfile::LockedPackage> {
    let wanted = move |section| {
        filter.wants(section) && !(no_optional && section == aube_lockfile::DepType::Optional)
    };
    let roots = graph.importers.iter().flat_map(|(importer, deps)| {
        let kept = deps
            .iter()
            .filter(move |dep| graph.is_in_sections(importer, dep, wanted));
        kept.map(|dep| dep.dep_path.clone())
    });
    dep_closure_from(graph, roots.collect(), no_optional)
}

/// The transitive dep-path closure reachable from the dep paths in `stack`.
pub(crate) fn dep_closure_from(
    graph: &aube_lockfile::LockfileGraph,
    mut stack: Vec<String>,
    no_optional: bool,
) -> std::collections::BTreeMap<String, &aube_lockfile::LockedPackage> {
    let mut out: std::collections::BTreeMap<String, &aube_lockfile::LockedPackage> =
        std::collections::BTreeMap::new();
    while let Some(dep_path) = stack.pop() {
        if out.contains_key(&dep_path) {
            continue;
        }
        let Some(pkg) = graph.get_package(&dep_path) else {
            continue;
        };
        out.insert(dep_path.clone(), pkg);
        for (name, version) in &pkg.dependencies {
            // pnpm mirrors optional edges into `dependencies`; omit those
            // mirrors when --no-optional is active.
            if no_optional && pkg.optional_dependencies.contains_key(name) {
                continue;
            }
            stack.extend(graph.edge_target(name, version));
        }
        if !no_optional {
            // Yarn Berry records optional children only in this map, while
            // pnpm's duplicate edges are harmless because `out` deduplicates
            // the traversal by dep_path.
            for (name, version) in &pkg.optional_dependencies {
                stack.extend(graph.edge_target(name, version));
            }
        }
    }
    out
}

/// The `manifest` of the workspace member in `dir` as the project's package manager takes
/// it, which is about one without a name: see [`aube_util::NamelessMembers`]. `None`
/// where that one is no member.
pub(crate) fn named_member(
    dir: &Path,
    mut manifest: aube_manifest::PackageJson,
) -> Option<aube_manifest::PackageJson> {
    use aube_util::NamelessMembers;
    if manifest.name.as_ref().is_some_and(|name| !name.is_empty()) {
        return Some(manifest);
    }
    match aube_util::engine_context().nameless_members {
        NamelessMembers::Kept => {}
        NamelessMembers::NamedByFolder => {
            let dir = dir.to_string_lossy().replace('\\', "/");
            manifest.name = Some(aube_lockfile::npm::folder_name(&dir).to_string());
        }
        NamelessMembers::LeftOut => return None,
    }
    Some(manifest)
}

/// Each workspace member's manifest under its importer key, the `/`-separated
/// form the lockfile records on every platform.
pub(crate) fn member_manifests(
    cwd: &Path,
    workspace_packages: &[PathBuf],
) -> miette::Result<Vec<(String, aube_manifest::PackageJson)>> {
    let mut manifests = Vec::new();
    for pkg_dir in workspace_packages {
        let pkg_manifest = aube_manifest::PackageJson::from_path(&pkg_dir.join("package.json"))
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to read {}/package.json", pkg_dir.display()))?;
        // `packages: ["."]` names the root, which the caller has already.
        let importer = workspace_importer_path(cwd, pkg_dir)?;
        if importer == "." {
            continue;
        }
        if let Some(named) = named_member(pkg_dir, pkg_manifest) {
            manifests.push((importer, named));
        }
    }
    Ok(manifests)
}

/// Restore `cwd` after a filtered-workspace loop and fold any restore
/// error into the original `result`. Filter loops mutate the process
/// cwd so they can run per-package commands as if the user were in
/// that directory; this puts things back exactly once, even when the
/// loop itself failed.
pub(crate) fn finish_filtered_workspace(
    cwd: &Path,
    result: miette::Result<()>,
) -> miette::Result<()> {
    let restore =
        retarget_cwd(cwd).wrap_err_with(|| format!("failed to restore cwd to {}", cwd.display()));
    match result {
        Ok(()) => restore,
        Err(err) => {
            let _ = restore;
            Err(err)
        }
    }
}

/// Run the post-resolve passes every fresh-resolve lockfile write needs so the
/// written snapshot carries pnpm-parity metadata: `optional: true` on
/// optional-only packages and `transitivePeerDependencies` on each ancestor.
///
/// Must run on the full (pre-host-filter) resolved graph, immediately before the
/// lockfile is written. Centralized here so every fresh-resolve write path —
/// `install`, the `--lockfile-only` path, `remove`, `update` (including the
/// workspace root-merge path), `dedupe`, and `audit --fix` — stays in sync
/// instead of each re-deriving the passes or silently skipping them.
pub(crate) fn prepare_resolved_graph_for_lockfile_write(graph: &mut aube_lockfile::LockfileGraph) {
    aube_resolver::platform::mark_optional_packages(graph);
    aube_resolver::platform::mark_transitive_peer_dependencies(graph);
}

/// Resolve the effective `ResolutionMode` for a project directory from
/// its config chain (`.npmrc` / `aube-workspace.yaml` / env), without
/// CLI overrides. Used by the non-install rewrite commands (update /
/// remove / dedupe / audit) to decide whether a top-level `time:` block
/// should be persisted — pnpm writes it only under
/// `resolution-mode=time-based`. Best-effort: a config-read failure
/// degrades to the default (`Highest`).
pub(crate) fn resolution_mode_for_cwd(cwd: &Path) -> aube_resolver::ResolutionMode {
    crate::commands::with_settings_ctx(cwd, |ctx| {
        crate::commands::install::settings::resolve_resolution_mode(ctx)
    })
}

/// Give every registry package its tarball URL, for the lockfile to record under
/// `lockfileIncludeTarballUrl`. The client applies the `.npmrc` registry of a
/// package's scope. A URL that is there already stays: npm's reader keeps an
/// aliased package's `resolved:`, which the alias would not lead back to.
pub(crate) fn record_tarball_urls(
    client: &aube_registry::client::RegistryClient,
    graph: &mut aube_lockfile::LockfileGraph,
) {
    graph.settings.lockfile_include_tarball_url = true;
    for pkg in graph.packages.values_mut() {
        if pkg.local_source.is_none()
            && pkg.tarball_url.is_none()
            && let Ok(package) = super::locked_package(client, pkg)
        {
            pkg.tarball_url = Some(client.tarball_url(&package, &pkg.version));
        }
    }
}

/// Write a lockfile preserving an existing format, or using the configured
/// creation default, and log the file name.
pub(crate) fn write_and_log_lockfile(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> miette::Result<PathBuf> {
    // Same patch-config and tarball-URL recording as install's write path:
    // these commands (update / remove / dedupe / audit --fix) rewrite the
    // lockfile from a fresh graph, and dropping the patch block here
    // would desync the lockfile from the manifest's
    // `patchedDependencies` until the next `install`.
    //
    // Also apply the `time:`-persistence gate: the resolver keeps
    // publish times in memory whenever `minimumReleaseAge` /
    // `trustPolicy` / time-based mode is active, but pnpm serializes a
    // top-level `time:` block to the lockfile *only* under time-based
    // resolution. A non-time-based rewrite therefore drops any `time:`
    // block (incl. a stray one carried in from the prior lockfile),
    // matching pnpm and the install write path.
    let persist_times = resolution_mode_for_cwd(cwd) == aube_resolver::ResolutionMode::TimeBased;
    let include_tarball_url =
        super::with_settings_ctx(cwd, aube_settings::resolved::lockfile_include_tarball_url);
    // Preserve the project's resolved lockfile format — the existing
    // lockfile's, or the `package.json`-declared package manager's on
    // a fresh project; fall back to the configured
    // `defaultLockfileFormat` (aube-lock.yaml unless overridden) only
    // when neither pins one.
    let kind = super::lockfile_kind_for_write(cwd)?;
    let graph = &{
        let mut g = graph.clone();
        crate::patches::record_patches_on_graph(cwd, &mut g, kind)?;
        if include_tarball_url {
            record_tarball_urls(&super::make_client(cwd), &mut g);
        }
        if !persist_times {
            g.times.clear();
        }
        super::install::link_workspace_projects(cwd, &mut g)?;
        g
    };
    let written_path = aube_lockfile::write_lockfile_as(cwd, graph, manifest, kind)
        .map_err(miette::Report::new)
        .wrap_err("failed to write lockfile")?;
    // With `lockfile=false` it is a record in `node_modules`, and no news.
    if aube_lockfile::kept_lockfile_dir(cwd).is_none() {
        eprintln!(
            "Wrote {}",
            written_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| written_path.display().to_string())
        );
    }
    Ok(written_path)
}

/// Walk up from `start` looking for a directory that marks a workspace
/// root — either an `aube-workspace.yaml` / `pnpm-workspace.yaml` file
/// or a `package.json` with a `workspaces` field.
pub(crate) fn find_workspace_root(start: &Path) -> miette::Result<PathBuf> {
    crate::dirs::find_workspace_root(start).ok_or_else(|| {
        miette!(
            "no workspace root ({}, or package.json with a `workspaces` field) found above {}",
            aube_util::workspace_markers(),
            start.display()
        )
    })
}

/// Resolve `--filter` to the matching workspace packages, returning the
/// workspace root alongside the matches. Outside a workspace a project is
/// alone, and its own root. Callers need the root to
/// compute importer paths, resolve the lockfile, etc., and `cwd`
/// alone isn't it in yarn / npm / bun subpackage installs where only
/// the monorepo root carries `package.json#workspaces`.
pub(crate) fn select_workspace_packages(
    cwd: &Path,
    filter: &aube_workspace::selector::EffectiveFilter,
    command: &str,
) -> miette::Result<(PathBuf, Vec<aube_workspace::selector::SelectedPackage>)> {
    let root =
        crate::dirs::find_install_root(cwd).ok_or_else(|| crate::dirs::no_root_error(cwd))?;
    let workspace_pkgs = aube_workspace::find_workspace_packages(&root)
        .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
    let matched = select_projects(&root, &workspace_pkgs, filter, command)?;
    Ok((root, matched))
}

/// Settle a `--filter` that selects no project before `command` touches
/// anything: report it as pnpm does and return `true`, so the caller
/// skips the command and every step after it, or fail under
/// `--fail-if-no-match`. `false` when there is no filter, no project,
/// or a selection to act on.
pub fn empty_selection_noop(
    cwd: &Path,
    filter: &aube_workspace::selector::EffectiveFilter,
    command: &str,
) -> miette::Result<bool> {
    if filter.is_empty() {
        return Ok(false);
    }
    let Some(root) = crate::dirs::find_install_root(cwd) else {
        return Ok(false);
    };
    // A workspace whose globs match no member yet still has the root as
    // a candidate, so the selection is evaluated with no members too.
    let Ok(workspace_pkgs) = aube_workspace::find_workspace_packages(&root) else {
        return Ok(false);
    };
    if !select_projects(&root, &workspace_pkgs, filter, command)?.is_empty() {
        return Ok(false);
    }
    let report = match command {
        "install" | "remove" | "update" => NoMatchReport::Scope,
        "run" => NoMatchReport::ScopeAndNotice,
        "exec" => NoMatchReport::Notice,
        _ => NoMatchReport::Quiet,
    };
    no_projects_matched(&root, filter, report)?;
    Ok(true)
}

/// What pnpm prints for a `--filter` that selects no project when that is
/// not an error. Commands differ: `install`, `remove` and `update` report
/// the scope, `run` reports the scope and the notice, `exec` the notice
/// alone, and the rest print nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoMatchReport {
    Quiet,
    Notice,
    Scope,
    ScopeAndNotice,
}

/// pnpm's handling of a `--filter` that selects no project: the command
/// does nothing and exits 0, which CI relies on for selectors like
/// `...[origin/main]` that are empty on many commits. `--fail-if-no-match`
/// turns it into an error carrying pnpm's notice.
pub(crate) fn no_projects_matched(
    workspace_root: &Path,
    filter: &aube_workspace::selector::EffectiveFilter,
    report: NoMatchReport,
) -> miette::Result<()> {
    let notice = format!(
        "No projects matched the filters in \"{}\"",
        workspace_root.display()
    );
    let scope = matches!(report, NoMatchReport::Scope | NoMatchReport::ScopeAndNotice);
    // pnpm drops the scope line from a failing `run`, and keeps it for the
    // install family.
    if scope && !(filter.fail_if_no_match && report == NoMatchReport::ScopeAndNotice) {
        let members = aube_workspace::find_workspace_packages(workspace_root).unwrap_or_default();
        let root_counted = workspace_root.join("package.json").is_file()
            && !members.iter().any(|dir| dir == workspace_root);
        let total = members.len() + usize::from(root_counted);
        eprintln!("Scope: 0 of {total} workspace projects");
    }
    if filter.fail_if_no_match {
        return Err(miette!("{notice}"));
    }
    if matches!(
        report,
        NoMatchReport::Notice | NoMatchReport::ScopeAndNotice
    ) {
        eprintln!("{notice}");
    }
    Ok(())
}

/// `shamefully-hoist` and `public-hoist-pattern`: what the isolated linker
/// also links into the root's `node_modules`.
pub(crate) fn root_hoist_rules(workspace_root: &Path) -> (bool, aube_linker::NamePatterns) {
    super::with_settings_ctx(workspace_root, |ctx| {
        (
            aube_settings::resolved::shamefully_hoist(ctx),
            aube_linker::NamePatterns::new(&aube_settings::resolved::public_hoist_pattern(ctx)),
        )
    })
}

/// The workspace projects those rules link into the root's `node_modules`.
pub(crate) fn hoisted_workspace_members(workspace_root: &Path) -> Vec<String> {
    if !super::with_settings_ctx(
        workspace_root,
        aube_settings::resolved::hoist_workspace_packages,
    ) {
        return Vec::new();
    }
    let (shamefully_hoist, public_hoist) = root_hoist_rules(workspace_root);
    aube_workspace::find_workspace_packages(workspace_root)
        .unwrap_or_default()
        .iter()
        .filter_map(|dir| {
            let manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json"));
            named_member(dir, manifest.ok()?)?.name
        })
        .filter(|name| aube_linker::hoists_workspace_member(name, shamefully_hoist, &public_hoist))
        .collect()
}

/// The workspace projects `filter` selects for `command`, the way pnpm
/// selects them: directory selectors resolve against the project the
/// command was invoked in (the nearest `package.json` at or above the
/// cwd, inside the workspace), and `run`, `exec`, `add` and `test` drop
/// the root from a selection that names no project. Every `--filter`
/// caller goes through here so none resolves paths against the
/// workspace root.
pub(crate) fn select_projects(
    workspace_root: &Path,
    workspace_pkgs: &[PathBuf],
    filter: &aube_workspace::selector::EffectiveFilter,
    command: &str,
) -> miette::Result<Vec<aube_workspace::selector::SelectedPackage>> {
    select_workspace(workspace_root, workspace_pkgs, filter, command).map(|s| s.into_projects())
}

/// How an install at `workspace_root` links its projects to each other. `base` is
/// the root as the graph's own project directories write it.
pub(crate) fn workspace_linking(
    workspace_root: &Path,
    base: &Path,
) -> miette::Result<aube_workspace::graph::Linking> {
    let manifest = aube_manifest::PackageJson::from_path(&workspace_root.join("package.json"))
        .unwrap_or_default();
    let (mut overrides, plain_ranges) = super::with_settings_ctx(workspace_root, |ctx| {
        let overrides = super::install::declared_overrides(ctx, &manifest);
        (overrides, plain_ranges(ctx))
    });
    manifest.resolve_override_refs(&mut overrides);
    let catalogs = super::discover_catalogs(workspace_root)?;
    let overrides = aube_lockfile::spell_out_overrides(overrides, &catalogs);
    let engine = aube_util::engine_context();
    Ok(aube_workspace::graph::Linking {
        catalogs,
        plain_ranges,
        overrides: aube_workspace::graph::Overrides {
            rules: aube_util::overrides::compile(&overrides),
            selection: engine.override_selections[0],
            root: base.to_path_buf(),
        },
        bun_root: (engine.peer_hoisting == aube_util::PeerHoisting::Bun).then_some(manifest),
    })
}

/// `linkWorkspacePackages`, or `None` if the project's package manager decides. Bun has
/// the setting too, and its `true` is no more than its default, which leaves the root out.
pub(crate) fn link_workspace_packages(
    ctx: &aube_settings::ResolveCtx<'_>,
) -> Option<aube_settings::resolved::LinkWorkspacePackages> {
    use aube_settings::resolved::{self, LinkWorkspacePackages};
    let is_bun = aube_util::engine_context().peer_hoisting == aube_util::PeerHoisting::Bun;
    resolved::link_workspace_packages_explicit(ctx)
        .filter(|links| !is_bun || *links != LinkWorkspacePackages::True)
}

/// `linkWorkspacePackages` as an install follows it.
pub(crate) fn plain_ranges(ctx: &aube_settings::ResolveCtx<'_>) -> aube_util::pkg::PlainRanges {
    use aube_settings::resolved::LinkWorkspacePackages as Setting;
    use aube_util::pkg::PlainRanges;
    match link_workspace_packages(ctx) {
        Some(Setting::False) => PlainRanges::Registry,
        Some(Setting::True) => PlainRanges::Projects,
        Some(Setting::Deep) => PlainRanges::ProjectsDeep,
        None => aube_util::engine_context().plain_ranges,
    }
}

/// The folder that a path in a selector starts from.
fn selector_folder(workspace_root: &Path) -> miette::Result<PathBuf> {
    let cwd = crate::dirs::cwd()?;
    let project = crate::dirs::find_project_root(&cwd);
    let project = project.filter(|project| project.starts_with(workspace_root));
    Ok(project.unwrap_or(cwd))
}

/// Have `filter` select the root of the workspace, beside the projects that it names. pnpm's
/// `install --workspace-root` does that, and `-r` adds none to it.
pub fn add_workspace_root(
    filter: &mut aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    let root = find_workspace_root(&crate::dirs::cwd()?).wrap_err("--workspace-root")?;
    let from = workspace_importer_path(&selector_folder(&root)?, &root)?;
    if std::mem::take(&mut filter.recursive) {
        filter.filters.clear();
    }
    filter.filters.push(format!("{{{from}}}"));
    Ok(())
}

/// [`select_projects`] with the graph that orders what it selected.
pub fn select_workspace(
    workspace_root: &Path,
    workspace_pkgs: &[PathBuf],
    filter: &aube_workspace::selector::EffectiveFilter,
    command: &str,
) -> miette::Result<aube_workspace::selector::Selection> {
    let prefix = selector_folder(workspace_root)?;
    let root = if matches!(command, "add" | "run" | "exec" | "test") {
        aube_workspace::RootSelection::AutoExclude
    } else {
        aube_workspace::RootSelection::Keep
    };
    aube_workspace::selector::select_workspace_projects(
        workspace_root,
        workspace_pkgs,
        filter,
        aube_workspace::SelectOptions {
            prefix: &prefix,
            root,
            linking: &workspace_linking(workspace_root, workspace_root)?,
        },
    )
    .map_err(|e| miette!("invalid --filter selector: {e}"))
}

pub(crate) fn workspace_importer_path(workspace_root: &Path, dir: &Path) -> miette::Result<String> {
    // `pathdiff` produces parent-relative keys (`../sibling`) for
    // workspaces whose `pnpm-workspace.yaml#packages` reaches above
    // the yaml's directory via `../**`. The shared lockfile records
    // the same `..`-prefixed key, so the linker and drift check
    // line up with what `find_workspace_packages` returns.
    let rel = pathdiff::diff_paths(dir, workspace_root).ok_or_else(|| {
        miette!(
            "could not compute path of workspace package {} relative to {}",
            dir.display(),
            workspace_root.display()
        )
    })?;
    if rel.as_os_str().is_empty() {
        Ok(".".to_string())
    } else {
        Ok(rel.to_string_lossy().replace('\\', "/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dep_closure_follows_yarn_optional_only_edges() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![aube_lockfile::DirectDep {
                name: "host".to_string(),
                dep_path: "host@1.0.0".to_string(),
                dep_type: aube_lockfile::DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        graph.packages.insert(
            "host@1.0.0".to_string(),
            aube_lockfile::LockedPackage {
                name: "host".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "host@1.0.0".to_string(),
                optional_dependencies: [("native".to_string(), "1.0.0".to_string())].into(),
                ..Default::default()
            },
        );
        graph.packages.insert(
            "native@1.0.0".to_string(),
            aube_lockfile::LockedPackage {
                name: "native".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "native@1.0.0".to_string(),
                ..Default::default()
            },
        );

        let closure = collect_dep_closure(&graph, DepFilter::All, false);
        assert!(closure.contains_key("native@1.0.0"));

        let closure = collect_dep_closure(&graph, DepFilter::All, true);
        assert!(!closure.contains_key("native@1.0.0"));
    }
}
