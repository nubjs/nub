use miette::{Context, IntoDiagnostic, miette};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, usage_rs::Args)]
pub struct UnlinkArgs {
    /// Package name to unlink (omit to unlink all linked dependencies)
    pub package: Option<String>,
    /// Operate on the global link registry instead of the current
    /// project.
    ///
    /// `aube unlink -g` removes the current package's entry from the
    /// `global-links` directory under the cache directory;
    /// `aube unlink -g <name>` removes the named entry.
    #[usage(short = 'g', long)]
    pub global: bool,
}

/// Unlink a package: remove linked symlinks from node_modules.
///
/// Matches pnpm's semantics (https://pnpm.io/cli/unlink):
/// - `aube unlink` — remove all linked dependencies from the current project
/// - `aube unlink <pkg>` — remove a specific linked dependency from node_modules
/// - `--filter` — do either in each selected workspace project
///
/// After unlinking, run `aube install` to re-install dependencies from the registry.
pub async fn run(
    args: UnlinkArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    let package = args.package.as_deref();
    // The global form edits the registry alone; it reads a project only to
    // name the entry when none is given.
    if args.global {
        return unlink_global(package);
    }
    if let Some(name) = package {
        super::validate_link_name(name)?;
    }
    let cwd = crate::dirs::cwd()?;
    let in_workspace = crate::dirs::find_workspace_root(&cwd).is_some();
    if filter.is_empty() || (filter.recursive && !in_workspace) {
        let project = crate::dirs::project_root()?;
        return match package {
            Some(name) => unlink_named(&project, name),
            None => report_unlinked(unlink_all(&project)?),
        };
    }

    let (root, matched) = super::select_workspace_packages(&cwd, &filter, "unlink")?;
    if matched.is_empty() {
        return super::no_projects_matched(&root, &filter, super::NoMatchReport::Scope);
    }
    let mut unlinked = 0;
    for project in matched {
        unlinked += match package {
            Some(name) if is_linked(&project.dir, name) => {
                unlink_named(&project.dir, name)?;
                1
            }
            // A selected project that never linked it has nothing to undo.
            Some(_) => 0,
            None => unlink_all(&project.dir)?,
        };
    }
    report_unlinked(unlinked)
}

fn report_unlinked(unlinked: usize) -> miette::Result<()> {
    if unlinked == 0 {
        eprintln!("No linked packages found");
    } else {
        eprintln!(
            "Unlinked {unlinked} package{}. Run `{}` to restore from registry.",
            if unlinked == 1 { "" } else { "s" },
            aube_util::cmd("install")
        );
    }
    Ok(())
}

/// Remove the linked entry `node_modules/<name>`.
fn unlink_named(project: &Path, name: &str) -> miette::Result<()> {
    let _lock = crate::commands::take_project_lock(project)?;
    let nm = super::project_modules_dir(project);
    let link_path = nm.join(name);

    let meta = link_path
        .symlink_metadata()
        .map_err(|_| miette!("package '{name}' is not present in node_modules"))?;

    if !meta.file_type().is_symlink() {
        return Err(miette!(
            "{} is not a symlink — not a linked package",
            link_path.display()
        ));
    }

    // Skip symlinks pointing into the virtual store — those are regular
    // install symlinks, not user-created links. Remove via the shared
    // guard so scope cleanup still runs.
    //
    // The message stays neutral about the store's name: it defaults to
    // `.aube`, but `virtualStoreDir` can move it (the classification
    // resolves the leaf dynamically for that reason), so naming `.aube`
    // outright would be wrong for anyone who overrode it.
    if !remove_if_external_symlink(project, &link_path)? {
        return Err(miette!(
            "{name} is not a linked package (points into the virtual store — run `{}` to restore)",
            aube_util::cmd("install")
        ));
    }
    eprintln!("Unlinked {name}");

    // Clean up empty scope directory (e.g. node_modules/@scope/)
    if let Some(parent) = link_path.parent()
        && parent != nm
        && let Ok(mut entries) = std::fs::read_dir(parent)
        && entries.next().is_none()
    {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

/// Remove every linked entry of the project's node_modules, sparing the links
/// its install makes. Returns how many went.
fn unlink_all(project: &Path) -> miette::Result<usize> {
    let _lock = crate::commands::take_project_lock(project)?;
    let nm = super::project_modules_dir(project);
    if !nm.exists() {
        return Ok(0);
    }
    let installed = installed_links(project);
    let unlink = |path: &Path, name: &str| -> miette::Result<usize> {
        if installed.contains(name) || !remove_if_external_symlink(project, path)? {
            return Ok(0);
        }
        eprintln!("Unlinked {name}");
        Ok(1)
    };

    let mut unlinked = 0;
    for entry in std::fs::read_dir(&nm).into_diagnostic()? {
        let entry = entry.into_diagnostic()?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();

        // Skip .bin, .aube, .modules.yaml, etc.
        if name.starts_with('.') {
            continue;
        }

        // Handle scoped directories: node_modules/@scope/pkg
        if name.starts_with('@') && path.is_dir() && !path.is_symlink() {
            for sub in std::fs::read_dir(&path).into_diagnostic()? {
                let sub = sub.into_diagnostic()?;
                let full = format!("{name}/{}", sub.file_name().to_string_lossy());
                unlinked += unlink(&sub.path(), &full)?;
            }
            // Remove empty scope dir
            if let Ok(mut entries) = std::fs::read_dir(&path)
                && entries.next().is_none()
            {
                let _ = std::fs::remove_dir(&path);
            }
            continue;
        }

        unlinked += unlink(&path, &name)?;
    }
    Ok(unlinked)
}

/// The names an install itself links to a directory: each dependency the
/// lockfile doesn't take from a registry, and at the workspace root each project
/// hoisted there. Removing one leaves the project without a dependency it
/// declares. A registry dependency that is a link was linked by hand.
fn installed_links(project: &Path) -> HashSet<String> {
    let root = crate::dirs::find_workspace_root(project).unwrap_or_else(|| project.to_path_buf());
    let locked = |dir: &Path, importer: &str| -> Option<Vec<String>> {
        let manifest = super::load_manifest_or_default(dir).ok()?;
        let graph = super::install::parse_project_lockfile(dir, &manifest).ok()?;
        let deps = graph.importers.get(importer)?;
        Some(
            deps.iter()
                .filter(|dep| {
                    let package = graph.packages.get(&dep.dep_path);
                    package.is_none_or(|package| package.local_source.is_some())
                })
                .map(|dep| dep.name.clone())
                .collect(),
        )
    };
    // The project's own lockfile, or the one the workspace shares.
    let mut names = locked(project, ".")
        .or_else(|| locked(&root, &super::workspace_importer_path(&root, project).ok()?))
        .unwrap_or_default();
    if root == project {
        names.extend(super::hoisted_workspace_members(&root));
    }
    names.into_iter().collect()
}

/// `aube unlink --global [<name>]`: remove an entry from the global
/// link registry. With no name, use the current package.json's
/// `name` field. Leaves project-level `node_modules` untouched.
fn unlink_global(explicit_name: Option<&str>) -> miette::Result<()> {
    let global_links = aube_store::dirs::global_links_dir()
        .ok_or_else(|| miette!("could not determine global links directory"))?;
    let name = if let Some(n) = explicit_name {
        n.to_string()
    } else {
        let cwd = crate::dirs::project_root()?;
        let manifest = aube_manifest::PackageJson::from_path(&cwd.join("package.json"))
            .map_err(miette::Report::new)
            .wrap_err("failed to read package.json")?;
        manifest
            .name
            .clone()
            .ok_or_else(|| miette!("package.json has no \"name\" field"))?
    };
    super::validate_link_name(&name)?;
    let link_path = global_links.join(&name);
    if link_path.symlink_metadata().is_err() {
        return Err(miette!("{name} is not registered as a global link"));
    }
    aube_util::host_guard::check_persistent_write(&link_path, "global link registry")
        .map_err(|refusal| miette!("{refusal}"))?;
    super::remove_dir_link(&link_path)?;
    eprintln!("Unlinked global {name}");
    Ok(())
}

/// Whether `node_modules/<name>` is a link to outside the virtual store.
fn is_linked(project: &Path, name: &str) -> bool {
    let link_path = super::project_modules_dir(project).join(name);
    matches!(is_external_symlink(project, &link_path), Ok(true))
}

/// If `path` is a symlink whose target is outside the virtual store, remove it
/// and return `true`. Symlinks pointing into the store (regular install symlinks)
/// are left alone and return `false`.
fn remove_if_external_symlink(project_dir: &Path, path: &Path) -> miette::Result<bool> {
    if !is_external_symlink(project_dir, path)? {
        return Ok(false);
    }
    super::remove_dir_link(path)?;
    Ok(true)
}

/// Whether `path` is a symlink whose target is outside the virtual store.
///
/// The "internal" test is textual first. With the global virtual store
/// enabled, `.aube/<dep_path>` is itself a symlink into
/// `<cacheDir>/virtual-store/<dep>-<hash>`, so canonicalizing the
/// target escapes the project's virtual store and every ordinary
/// registry dep would look like a user `aube link`. Comparing the
/// lex-normalized raw target against the resolved virtual-store dir
/// keeps a `.aube/<dep>` target internal regardless of where that
/// entry points. Canonicalization stays as the fallback so a symlinked
/// project path (macOS `/tmp` → `/private/tmp`) still compares
/// correctly.
///
/// Deliberately no global-virtual-store anchor here: every writer of a
/// visible `node_modules/<name>` symlink (`link.rs` steps 2/2b, both
/// hoist passes) targets `.aube/<entry>/node_modules/<name>`, a
/// workspace sibling, or a `link:` path — never the shared store
/// directly. A GVS-root check would be dead weight that could only
/// misfire, hiding a genuine link whose target happens to sit under a
/// user-configured `globalVirtualStoreDir`.
fn is_external_symlink(project_dir: &Path, path: &Path) -> miette::Result<bool> {
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(false);
    };
    if !meta.file_type().is_symlink() {
        return Ok(false);
    }

    let target = std::fs::read_link(path).into_diagnostic()?;

    // Resolve relative targets against the link's parent
    let abs_target = if target.is_absolute() {
        target.clone()
    } else if let Some(parent) = path.parent() {
        parent.join(&target)
    } else {
        target.clone()
    };

    let stores = virtual_stores(project_dir);

    // An empty anchor would make `starts_with` true for every target and
    // turn genuine user links into "internal", so never match on one.
    let contains =
        |target: &Path, anchor: &Path| !anchor.as_os_str().is_empty() && target.starts_with(anchor);

    // Textual pass: collapse `.`/`..` without following symlinks, so a
    // relative `.aube/<dep>/node_modules/<name>` target stays anchored
    // inside the project's virtual store.
    let target_lex = aube_linker::normalize_path(&abs_target);
    if stores
        .iter()
        .any(|store| contains(&target_lex, &aube_linker::normalize_path(store)))
    {
        return Ok(false);
    }

    let internal = match std::fs::canonicalize(&abs_target) {
        // Canonicalize the anchor too, so symlinked project paths
        // (e.g. macOS `/tmp` → `/private/tmp`) compare correctly.
        Ok(canonical) => stores.iter().any(|store| {
            let store = std::fs::canonicalize(store).unwrap_or_else(|_| store.clone());
            contains(&canonical, &store)
        }),
        // Dangling symlink — canonicalize failed. Fall back to a
        // component-wise check: if any segment of the raw target
        // matches a virtual store's leaf name, treat it as internal.
        Err(_) => stores
            .iter()
            .filter_map(|store| store.file_name())
            .any(|leaf| target.components().any(|c| c.as_os_str() == leaf)),
    };
    Ok(!internal)
}

/// The virtual stores an install links `project` into: its own, and the one at
/// the workspace root that every project shares. Honors `virtualStoreDir`.
fn virtual_stores(project: &Path) -> Vec<PathBuf> {
    let root = crate::dirs::find_workspace_root(project);
    let mut stores: Vec<PathBuf> = std::iter::once(project)
        .chain(root.as_deref())
        .map(super::resolve_virtual_store_dir_for_cwd)
        .collect();
    stores.dedup();
    stores
}
