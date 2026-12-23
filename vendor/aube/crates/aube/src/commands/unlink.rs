use miette::{Context, IntoDiagnostic, miette};
use std::cell::OnceCell;
use std::collections::HashMap;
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
        let root = crate::dirs::find_workspace_root(&project).unwrap_or_else(|| project.clone());
        return match package {
            Some(name) => unlink_named(&project, &root, name),
            None => report_unlinked(unlink_all(&project, &root)?),
        };
    }

    let (root, matched) = super::select_workspace_packages(&cwd, &filter, "unlink")?;
    if matched.is_empty() {
        return super::no_projects_matched(&root, &filter, super::NoMatchReport::Scope);
    }
    let mut unlinked = 0;
    for project in matched {
        unlinked += match package {
            Some(name) if is_linked(&project.dir, &root, name) => {
                unlink_named(&project.dir, &root, name)?;
                1
            }
            // A selected project that never linked it has nothing to undo.
            Some(_) => 0,
            None => unlink_all(&project.dir, &root)?,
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
fn unlink_named(project: &Path, root: &Path, name: &str) -> miette::Result<()> {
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

    if !Links::of(project, root).by_hand(&link_path, name)? {
        return Err(miette!(
            "{name} is not a linked package (an install put it there — run `{}` to restore it)",
            aube_util::cmd("install")
        ));
    }
    super::remove_dir_link(&link_path)?;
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
fn unlink_all(project: &Path, root: &Path) -> miette::Result<usize> {
    let _lock = crate::commands::take_project_lock(project)?;
    let nm = super::project_modules_dir(project);
    if !nm.exists() {
        return Ok(0);
    }
    let links = Links::of(project, root);
    let unlink = |path: &Path, name: &str| -> miette::Result<usize> {
        if !links.by_hand(path, name)? {
            return Ok(0);
        }
        super::remove_dir_link(path)?;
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

/// Whether `node_modules/<name>` was linked by hand.
fn is_linked(project: &Path, root: &Path, name: &str) -> bool {
    let link_path = super::project_modules_dir(project).join(name);
    matches!(Links::of(project, root).by_hand(&link_path, name), Ok(true))
}

/// What tells a link made by hand from one an install makes.
struct Links<'a> {
    project: &'a Path,
    root: &'a Path,
    /// The virtual stores an install links the project into: its own, and the one
    /// at the workspace root that every project shares.
    stores: Vec<PathBuf>,
    /// The folder of each dependency that an install links to a folder. Read when a
    /// link leads elsewhere than into a store, since it takes the lockfile.
    installed: OnceCell<HashMap<String, PathBuf>>,
}

impl<'a> Links<'a> {
    /// Of `project`, in the workspace at `root`. A `packages` entry like
    /// `../sibling` names a project that its own path doesn't lead back from.
    fn of(project: &'a Path, root: &'a Path) -> Self {
        let mut stores: Vec<PathBuf> = [project, root]
            .map(super::resolve_virtual_store_dir_for_cwd)
            .into();
        stores.dedup();
        Self {
            project,
            root,
            stores,
            installed: OnceCell::new(),
        }
    }

    /// Whether `path`, the entry of `name`, is a link that no install made. Removing
    /// another leaves the project without a dependency it declares.
    fn by_hand(&self, path: &Path, name: &str) -> miette::Result<bool> {
        let Ok(meta) = path.symlink_metadata() else {
            return Ok(false);
        };
        if !meta.file_type().is_symlink() {
            return Ok(false);
        }
        // A relative target starts at the link's parent.
        let target = std::fs::read_link(path).into_diagnostic()?;
        let target = path.parent().map_or(target.clone(), |dir| dir.join(target));
        if self.in_store(&target) {
            return Ok(false);
        }
        let installed = self
            .installed
            .get_or_init(|| installed_links(self.project, self.root));
        Ok(!installed
            .get(name)
            .is_some_and(|dir| is_same_dir(&target, dir)))
    }

    /// Whether `target` is in one of the virtual stores.
    ///
    /// The test is textual first. With the global virtual store enabled,
    /// `.aube/<dep_path>` is itself a symlink into
    /// `<cacheDir>/virtual-store/<dep>-<hash>`, so canonicalizing the target
    /// escapes the project's virtual store and every ordinary registry dep would
    /// look like a user `aube link`. Canonicalization stays as the fallback so a
    /// symlinked project path (macOS `/tmp` → `/private/tmp`) still compares
    /// correctly.
    ///
    /// Deliberately no global-virtual-store anchor here: every writer of a
    /// visible `node_modules/<name>` symlink (`link.rs` steps 2/2b, both
    /// hoist passes) targets `.aube/<entry>/node_modules/<name>`, a
    /// workspace sibling, or a `link:` path — never the shared store
    /// directly. A GVS-root check would be dead weight that could only
    /// misfire, hiding a genuine link whose target happens to sit under a
    /// user-configured `globalVirtualStoreDir`.
    fn in_store(&self, target: &Path) -> bool {
        // An empty anchor would make `starts_with` true for every target and
        // turn genuine user links into "internal", so never match on one.
        let contains = |target: &Path, anchor: &Path| {
            !anchor.as_os_str().is_empty() && target.starts_with(anchor)
        };
        let target_lex = aube_linker::normalize_path(target);
        if self
            .stores
            .iter()
            .any(|store| contains(&target_lex, &aube_linker::normalize_path(store)))
        {
            return true;
        }
        match std::fs::canonicalize(target) {
            Ok(canonical) => self.stores.iter().any(|store| {
                let store = std::fs::canonicalize(store).unwrap_or_else(|_| store.clone());
                contains(&canonical, &store)
            }),
            // A dangling link. If any segment of the raw target matches a virtual
            // store's leaf name, treat it as internal.
            Err(_) => self
                .stores
                .iter()
                .filter_map(|store| store.file_name())
                .any(|leaf| target.components().any(|c| c.as_os_str() == leaf)),
        }
    }
}

fn is_same_dir(a: &Path, b: &Path) -> bool {
    aube_linker::normalize_path(a) == aube_linker::normalize_path(b)
        || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The folder of each dependency an install links to one: a workspace project, or
/// what a `link:` names. At the workspace root that includes the projects hoisted
/// there.
fn installed_links(project: &Path, root: &Path) -> HashMap<String, PathBuf> {
    let members: HashMap<String, PathBuf> = aube_workspace::find_workspace_packages(root)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|dir| {
            let manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json"));
            Some((manifest.ok()?.name?, dir))
        })
        .collect();
    let locked = |dir: &Path, importer: &str| -> Option<Vec<(String, PathBuf)>> {
        let manifest = super::load_manifest_or_default(dir).ok()?;
        let graph = super::install::parse_project_lockfile(dir, &manifest).ok()?;
        let base = super::install::unshared_lockfile_workspace_root(dir);
        let base = base.as_deref().unwrap_or(dir);
        let folder = |dep: &aube_lockfile::DirectDep| match graph.packages.get(&dep.dep_path) {
            // The resolver leaves a project it linked out of the packages.
            None => members.get(&dep.name).cloned(),
            Some(package) => match &package.local_source {
                Some(aube_lockfile::LocalSource::Link(path)) => Some(base.join(path)),
                _ => None,
            },
        };
        let deps = graph.importers.get(importer)?.iter();
        Some(
            deps.filter_map(|dep| Some((dep.name.clone(), folder(dep)?)))
                .collect(),
        )
    };
    // The lockfile the workspace shares, unless each project has its own. One that a
    // project was left with doesn't say what the install linked.
    let own = || locked(project, ".");
    let shared = || locked(root, &super::workspace_importer_path(root, project).ok()?);
    let links = match super::install::unshared_lockfile_workspace_root(project) {
        Some(_) => own(),
        None => shared().or_else(own),
    };
    let mut links: HashMap<String, PathBuf> = links.unwrap_or_default().into_iter().collect();
    if root == project {
        for name in super::hoisted_workspace_members(root) {
            if let Some(dir) = members.get(&name) {
                links.entry(name).or_insert_with(|| dir.clone());
            }
        }
    }
    links
}
