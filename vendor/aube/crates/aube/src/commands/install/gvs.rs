use crate::state;
use miette::miette;
use std::path::{Path, PathBuf};

pub(super) fn resolve_global_virtual_store_override(
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    manifests: &[(String, aube_manifest::PackageJson)],
) -> Option<bool> {
    let explicit = aube_settings::resolved::enable_global_virtual_store(settings_ctx);
    explicit.or_else(|| {
        let triggers =
            aube_settings::resolved::disable_global_virtual_store_for_packages(settings_ctx);
        let triggered_by = super::settings::find_gvs_incompatible_trigger(manifests, &triggers);
        let virtual_store_only_setting = aube_settings::resolved::virtual_store_only(settings_ctx);
        if let Some(name) = triggered_by
            && !aube_util::env::is_ci()
            && !virtual_store_only_setting
        {
            // The notice is unactionable by the end user (the only fix is an
            // upstream change in `{name}`), so an embedder that owns its own UX
            // (`gvs_incompatible_warning = false`) demotes it to `debug` —
            // silent at default verbosity, reachable when the engine log level
            // is raised. The per-project fallback (`Some(false)`) is identical
            // regardless; only the notice's level differs. The level can't be a
            // runtime value in `tracing::event!`, so the message is built once
            // and the macro selected by branch.
            let msg = format!(
                "`{name}` isn't compatible with aube's global virtual store — \
                 installing per-project instead. Install still succeeds; repeat \
                 installs of this project just won't share materialized packages \
                 across projects. Fixing this requires an upstream change in \
                 `{name}` itself (please file it with that project, not aube). \
                 To silence this warning, run `aube config set \
                 enableGlobalVirtualStore false --local` — or set \
                 `disableGlobalVirtualStoreForPackages=[]` to opt out of this \
                 auto-detection entirely. \
                 Details: https://aube.sh/package-manager/global-virtual-store"
            );
            let code = aube_codes::warnings::WARN_AUBE_GVS_INCOMPATIBLE;
            if aube_util::embedder().gvs_incompatible_warning {
                tracing::warn!(code, "{msg}");
            } else {
                tracing::debug!(code, "{msg}");
            }
            Some(false)
        } else {
            None
        }
    })
}

pub(super) fn planned_global_virtual_store(
    use_global_virtual_store_override: Option<bool>,
) -> bool {
    use_global_virtual_store_override.unwrap_or_else(|| !aube_util::env::is_ci())
}

/// How the isolated-layout `.aube/<dep_path>` entries are materialized on disk —
/// a flat three-valued decision.
///
/// Makes the "hidden hoist tree inside the SHARED global store" state
/// UNREPRESENTABLE (aube issue #6: a bare-name alias inside the shared store is
/// cross-project-mutable, so a live shared store must never carry one): there is
/// simply no `Symlink`-with-hidden-tree variant. Only the project-local disk
/// materialization carries the hidden tree, split into two flat sibling variants
/// (with / without) rather than the former `Disk { hidden_tree: bool }` nesting.
/// This replaces the former loose `(effective_gvs, build_hidden_tree)` bool pair,
/// whose `(true, true)` combination was a representable contradiction.
///
/// The write METHOD ([`aube_linker::LinkStrategy`] = `package-import-method`)
/// and the LAYOUT ([`aube_linker::NodeLinker`] = `node-linker`) are separate,
/// already-orthogonal axes resolved independently — this type is only the
/// symlink-vs-disk × hidden-tree decision the `gvs_over_default_hoist` +
/// `hoist` + `enableGlobalVirtualStore` tangle used to fold into two bools.
///
/// (Orthogonal to this type, under GVS the linker still builds a COLLECTIVE
/// project-local hidden hoist tree over the disk-materialized ejected SUBSET —
/// see [`aube_linker::Linker::link_hidden_hoist`]. That tree is gated on the
/// ejected set, not on this enum, and is #6-safe for the same project-local
/// reason; the [`Symlink`](Self::Symlink) "no hidden tree" here is about the
/// pnpm-parity whole-graph tree, which the shared store cannot carry.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Materialization {
    /// Symlink into the shared global virtual store; files live machine-global.
    /// The whole-graph hidden hoist tree can't live in a shared store, so there
    /// is none of it under this variant.
    Symlink,
    /// Project-local real directories (reflink/hardlink/copy from the CAS) WITH
    /// the pnpm-parity `node_modules/.<store>/node_modules/` hidden hoist tree.
    DiskWithHiddenTree,
    /// Project-local real directories WITHOUT the hidden hoist tree.
    DiskNoHiddenTree,
}

impl Materialization {
    /// Resolve the materialization from the coupling inputs, folding the former
    /// `effective_global_virtual_store` + `build_hidden_tree` computation into
    /// one sound value.
    ///
    /// The shared store engages only on the ISOLATED layout with the requested
    /// mode on and nothing vetoing it: upstream (`gvs_over_default_hoist ==
    /// false`) ANY resolved `hoist=true` (the default) vetoes it; under the
    /// embedder profile (`true`) only an EXPLICITLY-set `hoist=true` does, so a
    /// DEFAULT hoist lets the store engage while the hidden hoist tree is built
    /// wherever it does not (CI, per-project, an incompatible-package trigger,
    /// an explicit opt-out, dlx). The `hoisted` layout discards `.aube`, so it
    /// never uses the shared store. `PendingModeReset::detect` compares this
    /// against the existing `.aube/` tree, so it MUST predict the same value
    /// the linker writes (issue #71): a mismatch wipes `node_modules` on every
    /// non-fast-path install.
    pub(super) fn resolve(
        gvs_over_default_hoist: bool,
        planned_gvs: bool,
        resolved_hoist: bool,
        hoist_explicit: Option<bool>,
        node_linker: aube_linker::NodeLinker,
    ) -> Self {
        let isolated = matches!(node_linker, aube_linker::NodeLinker::Isolated);
        let hoist_vetoes_store = if gvs_over_default_hoist {
            hoist_explicit.unwrap_or(false)
        } else {
            resolved_hoist
        };
        if isolated && planned_gvs && !hoist_vetoes_store {
            Self::Symlink
        } else if resolved_hoist {
            Self::DiskWithHiddenTree
        } else {
            Self::DiskNoHiddenTree
        }
    }

    /// Whether the linker materializes `.aube/<dep>` as symlinks into the
    /// shared global virtual store (the former `effective_gvs`).
    pub(super) fn uses_shared_store(self) -> bool {
        matches!(self, Self::Symlink)
    }

    /// Whether the isolated linker builds the pnpm-parity whole-graph hidden hoist
    /// tree. Never true under [`Symlink`](Self::Symlink) — the constraint that
    /// motivates the type.
    pub(super) fn build_hidden_tree(self) -> bool {
        matches!(self, Self::DiskWithHiddenTree)
    }
}

/// `ctx` with what somebody chose alone: a host's own defaults are nobody's choice.
fn chosen<'a>(ctx: &aube_settings::ResolveCtx<'a>) -> aube_settings::ResolveCtx<'a> {
    aube_settings::ResolveCtx {
        embedder_defaults: &[],
        ..*ctx
    }
}

/// Whether somebody chose the isolated layout, for which no other one stands in.
pub(super) fn chose_isolated(ctx: &aube_settings::ResolveCtx<'_>) -> bool {
    use aube_settings::resolved::{NodeLinker, node_linker_explicit};
    matches!(
        node_linker_explicit(&chosen(ctx)),
        Some(NodeLinker::Isolated)
    )
}

/// The layout an install makes.
#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub(super) node_linker: aube_linker::NodeLinker,
    /// Whether its packages are links into the shared store.
    pub(super) shared_store: bool,
}

impl Layout {
    /// The layout that the project's drive can hold. The isolated one is made of
    /// links. Where they don't work it gives way, unless somebody chose it: to
    /// packages in the project if only the shared store is out of reach, else to
    /// the flat layout.
    pub(super) fn fit_to_drive(
        self,
        modules_dir: &Path,
        virtual_store: &Path,
        shared_virtual_store: &Path,
        ctx: &aube_settings::ResolveCtx<'_>,
    ) -> miette::Result<Self> {
        use aube_codes::{errors, warnings};
        use aube_linker::{NodeLinker, sys::dir_links_work};

        if self.node_linker == NodeLinker::Hoisted {
            return Ok(self);
        }
        let project_links_work = || dir_links_work(modules_dir, virtual_store);
        let links_work = if self.shared_store {
            dir_links_work(modules_dir, shared_virtual_store)
        } else {
            project_links_work()
        };
        if links_work {
            return Ok(self);
        }

        let chose_shared =
            aube_settings::resolved::enable_global_virtual_store(&chosen(ctx)) == Some(true);
        if self.shared_store && project_links_work() {
            let store = shared_virtual_store.display();
            if chose_shared {
                return Err(miette!(
                    code = errors::ERR_AUBE_FOLDER_LINKS_UNSUPPORTED,
                    help = "Set `enable-global-virtual-store=false` to keep the packages in the project.",
                    "links from this folder to the shared store at {store} don't work"
                ));
            }
            tracing::warn!(
                code = warnings::WARN_AUBE_FOLDER_LINKS_UNSUPPORTED,
                "Links from this folder to the shared store at {store} don't work, so the packages are in the project."
            );
            return Ok(Self {
                shared_store: false,
                ..self
            });
        }
        if chose_shared || chose_isolated(ctx) {
            return Err(miette!(
                code = errors::ERR_AUBE_FOLDER_LINKS_UNSUPPORTED,
                help = "Install with `--node-linker hoisted`, which needs no links.",
                "the chosen `node_modules` layout is made of links, and links don't work in this folder"
            ));
        }
        tracing::warn!(
            code = warnings::WARN_AUBE_FOLDER_LINKS_UNSUPPORTED,
            "Links don't work in this folder, so `node_modules` is flat, as with `node-linker=hoisted`."
        );
        Ok(Self {
            node_linker: NodeLinker::Hoisted,
            shared_store: false,
        })
    }
}

/// Reject the contradictory explicit request `enableGlobalVirtualStore=true`
/// together with a layout that structurally excludes the shared store — an
/// explicit `hoist=true` (which needs the project-local hidden tree) or
/// `node-linker=hoisted` (which discards `.aube` entirely). The old coupling
/// resolved this SILENTLY by dropping the shared-store request (hoist/hoisted
/// won); a two-sided explicit request is genuinely contradictory, so it is a
/// loud error at the config boundary instead. Codeless miette, matching the
/// adjacent `node-linker=pnp` rejection in `resolve_node_linker`. A DEFAULT
/// `hoist=true` is not a conflict — under the embedder profile it lets the
/// store engage — so only `hoist_explicit == Some(true)` triggers this.
pub(super) fn reject_gvs_layout_contradiction(
    enable_gvs_explicit: Option<bool>,
    hoist_explicit: Option<bool>,
    node_linker: aube_linker::NodeLinker,
) -> miette::Result<()> {
    if enable_gvs_explicit != Some(true) {
        return Ok(());
    }
    let conflicting = if matches!(node_linker, aube_linker::NodeLinker::Hoisted) {
        "node-linker=hoisted"
    } else if hoist_explicit == Some(true) {
        "hoist=true"
    } else {
        return Ok(());
    };
    Err(miette!(
        "enableGlobalVirtualStore=true conflicts with {conflicting}: the shared \
         global virtual store needs the isolated layout with no hidden hoist tree \
         (a shared-store bare-name alias would be cross-project-mutable state). \
         Set one, not both."
    ))
}

/// The global-virtual-store decision the fetch-pipelined materializer
/// (`spawn_gvs_prewarm`) must use so its per-package materialize lands
/// exactly where the link phase later reads it.
///
/// For the isolated linker this is the *effective* mode
/// ([`Materialization::uses_shared_store`]), which folds in `hoist`: under the
/// default `hoist=true` layout `Linker::link_all` recurses to
/// `without_global_virtual_store` and materializes per-project, so the
/// prewarm must too. Feeding the prewarm the raw (hoist-unaware) override
/// instead made it populate the shared global store while the link phase
/// re-materialized every package per-project off the fetch tail — wasted
/// work and a serial materialize the pipeline was meant to hide.
///
/// The hoisted linker discards `.aube` regardless, so it keeps the raw
/// override unchanged: forcing its prewarm per-project would only strand
/// orphan `.aube/<dep_path>` dirs the hoisted sweep doesn't reclaim.
pub(super) fn prewarm_global_virtual_store_override(
    node_linker: aube_linker::NodeLinker,
    effective_gvs: bool,
    raw_override: Option<bool>,
) -> Option<bool> {
    if matches!(node_linker, aube_linker::NodeLinker::Isolated) {
        Some(effective_gvs)
    } else {
        raw_override
    }
}

/// Write the pnpm-compatible `.modules.yaml` fields other tools read.
///
/// `.modules.yaml` is not aube's install-state file — `.aube-state`
/// remains authoritative. It is a narrow compatibility surface with two
/// known readers, and both need their field present: Vite 8.1+ allows
/// files served from `virtualStoreDir`, and `which-pm` (behind VS Code's
/// npm task detection) indexes `packageManager` unguarded, so a file
/// without it throws in every editor that opens the project. Unknown keys
/// are preserved so aube coexists with metadata left by pnpm or other
/// tools; `packageManager` is overwritten because aube just linked this
/// tree, which is what pnpm's own field records.
pub(super) fn write_modules_metadata(
    workspace_root: &Path,
    graph: &aube_lockfile::LockfileGraph,
    modules_dir_name: &str,
    virtual_store_dir: &Path,
) -> std::io::Result<()> {
    let fields = owned_modules_metadata(&resolved_store_path(virtual_store_dir).to_string_lossy());
    for importer_path in graph
        .importers
        .keys()
        .filter(|path| aube_linker::is_physical_importer(path))
    {
        let project_dir =
            super::workspace::importer_project_dir(workspace_root, importer_path.as_str());
        let metadata_path = project_dir.join(modules_dir_name).join(".modules.yaml");
        let bytes = match std::fs::read(&metadata_path) {
            Ok(bytes) => upsert_modules_metadata(&bytes, &fields)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let metadata: serde_json::Map<String, serde_json::Value> = fields
                    .iter()
                    .map(|(key, value)| (key.to_string(), serde_json::Value::String(value.clone())))
                    .collect();
                serde_json::to_vec_pretty(&metadata)?
            }
            Err(err) => return Err(err),
        };
        aube_util::fs_atomic::atomic_write(&metadata_path, &bytes)?;
    }
    Ok(())
}

/// The store path as Vite will compare it. Vite pushes `virtualStoreDir`
/// onto `server.fs.allow` verbatim and checks realpath'd module ids
/// against it, so a symlink anywhere above the store would deny every
/// file in it. Windows keeps its drive-letter form: a `\\?\` path never
/// prefix-matches the ids Vite builds.
fn resolved_store_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|path| aube_util::path::strip_verbatim_prefix(&path))
        .unwrap_or_else(|_| path.to_path_buf())
}

const PACKAGE_MANAGER_KEY: &str = "packageManager";
const VIRTUAL_STORE_DIR_KEY: &str = "virtualStoreDir";

/// `<name>@<version>` of the running embedder, the form pnpm writes and
/// `which-pm` splits.
fn package_manager_spec() -> String {
    let embedder = aube_util::identity::embedder();
    format!("{}@{}", embedder.name, embedder.version)
}

fn owned_modules_metadata(virtual_store_dir: &str) -> [(&'static str, String); 2] {
    [
        (PACKAGE_MANAGER_KEY, package_manager_spec()),
        (VIRTUAL_STORE_DIR_KEY, virtual_store_dir.to_string()),
    ]
}

fn upsert_modules_metadata(
    existing: &[u8],
    fields: &[(&'static str, String)],
) -> std::io::Result<Vec<u8>> {
    // An empty one says nothing that could be kept.
    let existing = match existing.trim_ascii() {
        [] => &b"{}"[..],
        _ => existing,
    };
    if let Ok(mut metadata) =
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(existing)
    {
        for (key, value) in fields {
            metadata.insert(key.to_string(), serde_json::Value::String(value.clone()));
        }
        return serde_json::to_vec_pretty(&metadata).map_err(std::io::Error::other);
    }

    let source = std::str::from_utf8(existing)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let mut parsed: yaml_serde::Value = yaml_serde::from_str(source)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if !parsed.is_mapping() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "node_modules/.modules.yaml must contain a mapping",
        ));
    }

    let flow_mapping = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .find_map(|line| {
            if line.starts_with('%') || line == "---" || line == "..." {
                return None;
            }
            let content = line
                .strip_prefix("---")
                .map(str::trim_start)
                .unwrap_or(line);
            (!content.is_empty()).then(|| content.starts_with('{'))
        })
        .unwrap_or(false);
    let block_scalar = source.lines().any(|line| {
        owned_top_level_key(line.trim_end(), fields)
            .is_some_and(|(_, value)| matches!(value.trim_start().chars().next(), Some('|' | '>')))
    });
    let explicit_document_end = source.lines().any(|line| line.trim() == "...");
    if flow_mapping || block_scalar || explicit_document_end {
        let Some(mapping) = parsed.as_mapping_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "node_modules/.modules.yaml must contain a mapping",
            ));
        };
        for (key, value) in fields {
            mapping.insert(
                yaml_serde::Value::String(key.to_string()),
                yaml_serde::Value::String(value.clone()),
            );
        }
        return yaml_serde::to_string(&parsed)
            .map(String::into_bytes)
            .map_err(std::io::Error::other);
    }

    let replacements = fields
        .iter()
        .map(|(key, value)| {
            serde_json::to_string(value)
                .map(|quoted| format!("{key}: {quoted}"))
                .map_err(std::io::Error::other)
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut replaced = vec![false; fields.len()];
    let mut output = String::with_capacity(source.len() + 128);
    for segment in source.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((index, _)) = owned_top_level_key(line, fields) {
            output.push_str(&replacements[index]);
            if segment.ends_with("\r\n") {
                output.push_str("\r\n");
            } else if segment.ends_with('\n') {
                output.push('\n');
            }
            replaced[index] = true;
        } else {
            output.push_str(segment);
        }
    }
    for (replacement, _) in replacements
        .iter()
        .zip(&replaced)
        .filter(|(_, done)| !**done)
    {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(replacement);
        output.push('\n');
    }
    Ok(output.into_bytes())
}

/// The index into `fields` of the owned key a top-level YAML line sets, and
/// the text after its colon.
fn owned_top_level_key<'a>(
    line: &'a str,
    fields: &[(&'static str, String)],
) -> Option<(usize, &'a str)> {
    if line.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let (key, value) = line.split_once(':')?;
    let key = key.trim_matches([' ', '"', '\'']);
    fields
        .iter()
        .position(|(owned, _)| *owned == key)
        .map(|index| (index, value))
}

fn metadata_string(bytes: &[u8], key: &str) -> Option<String> {
    if let Ok(metadata) =
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(bytes)
    {
        return metadata
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
    }
    let source = std::str::from_utf8(bytes).ok()?;
    let metadata: yaml_serde::Value = yaml_serde::from_str(source).ok()?;
    metadata
        .as_mapping()?
        .get(yaml_serde::Value::String(key.to_string()))?
        .as_str()
        .map(str::to_string)
}

fn metadata_virtual_store_dir(bytes: &[u8]) -> Option<String> {
    metadata_string(bytes, VIRTUAL_STORE_DIR_KEY)
}

/// Whether the file names this embedder as its package manager. The
/// version is deliberately not compared: a tool upgrade alone should not
/// force a relink, and a file written before the field existed is what
/// this exists to repair.
fn metadata_names_this_package_manager(bytes: &[u8]) -> bool {
    metadata_string(bytes, PACKAGE_MANAGER_KEY).is_some_and(|spec| {
        spec.strip_prefix(aube_util::identity::embedder().name)
            .is_some_and(|rest| rest.starts_with('@'))
    })
}

pub(super) fn modules_metadata_is_current<'a>(
    workspace_root: &Path,
    importer_paths: impl IntoIterator<Item = &'a str>,
    modules_dir_name: &str,
    expected_virtual_store_dir: Option<&Path>,
) -> bool {
    let expected_virtual_store_dir = expected_virtual_store_dir.map(resolved_store_path);
    importer_paths
        .into_iter()
        .filter(|path| aube_linker::is_physical_importer(path))
        .all(|importer_path| {
            let project_dir = super::workspace::importer_project_dir(workspace_root, importer_path);
            let metadata_path = project_dir.join(modules_dir_name).join(".modules.yaml");
            let bytes = std::fs::read(metadata_path).ok();
            if !bytes
                .as_deref()
                .is_some_and(metadata_names_this_package_manager)
            {
                tracing::debug!(
                    "install warm path skipped: {} does not name {} as its packageManager",
                    project_dir
                        .join(modules_dir_name)
                        .join(".modules.yaml")
                        .display(),
                    aube_util::identity::embedder().name
                );
                return false;
            }
            let Some(actual) = bytes.as_deref().and_then(metadata_virtual_store_dir) else {
                tracing::debug!(
                    "install warm path skipped: {} has no virtualStoreDir",
                    project_dir
                        .join(modules_dir_name)
                        .join(".modules.yaml")
                        .display()
                );
                return false;
            };
            let matches = expected_virtual_store_dir
                .as_deref()
                .is_none_or(|expected| actual.as_str() == expected.to_string_lossy().as_ref());
            if !matches {
                tracing::debug!(
                    "install warm path skipped: {} has virtualStoreDir={actual}, expected {}",
                    project_dir
                        .join(modules_dir_name)
                        .join(".modules.yaml")
                        .display(),
                    expected_virtual_store_dir
                        .as_deref()
                        .map_or_else(|| "<any>".into(), Path::to_string_lossy)
                );
            }
            matches
        })
}

pub(crate) fn detect_existing_global_virtual_store(
    workspace_root: &Path,
    aube_dir: &Path,
    modules_dir_name: &str,
    global_virtual_store: &Path,
) -> Option<bool> {
    let mut existing_gvs = super::settings::detect_aube_dir_gvs_mode(aube_dir)?;
    if !existing_gvs {
        let metadata_path = workspace_root.join(modules_dir_name).join(".modules.yaml");
        existing_gvs = std::fs::read(metadata_path)
            .ok()
            .and_then(|bytes| metadata_virtual_store_dir(&bytes))
            .map(PathBuf::from)
            .map(|path| {
                if path.is_absolute() {
                    path
                } else {
                    workspace_root.join(modules_dir_name).join(path)
                }
            })
            .is_some_and(|path| {
                let actual = std::fs::canonicalize(&path).unwrap_or(path);
                let expected = std::fs::canonicalize(global_virtual_store)
                    .unwrap_or_else(|_| global_virtual_store.to_path_buf());
                actual == expected
            });
    }
    Some(existing_gvs)
}

fn legacy_vite_dep_paths(
    graph: &aube_lockfile::LockfileGraph,
) -> std::collections::BTreeSet<String> {
    graph
        .packages
        .iter()
        .filter(|(_, pkg)| {
            pkg.registry_name() == "vite" && vite_needs_modules_metadata_backport(&pkg.version)
        })
        .map(|(dep_path, _)| dep_path.clone())
        .collect()
}

/// Select each legacy Vite package plus every package ancestor needed
/// to make the root/importer resolution path reach that local copy.
///
/// Other branches of the graph remain in the GVS. Dependencies of a
/// selected ancestor that are not themselves selected still resolve
/// through the ordinary local `.aube` symlinks into the shared store.
pub(super) fn legacy_vite_project_local_closure(
    graph: &aube_lockfile::LockfileGraph,
) -> std::collections::BTreeSet<String> {
    let mut selected = legacy_vite_dep_paths(graph);
    if selected.is_empty() {
        return selected;
    }
    loop {
        let mut added = false;
        for (parent_path, parent) in &graph.packages {
            if selected.contains(parent_path) {
                continue;
            }
            let reaches_selected = parent.dependencies.iter().any(|(name, tail)| {
                aube_lockfile::resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))
                    .is_some_and(|child| selected.contains(&child))
            });
            if reaches_selected {
                selected.insert(parent_path.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    selected
}

fn vite_needs_modules_metadata_backport(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = core.split('.');
    let Some(major) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    if major != 8 {
        return major < 8;
    }
    parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0)
        < 1
}

const VITE_COMPAT_PREPEND: &str = "import{readFileSync as __aubeRfs}from\"node:fs\";\
import{join as __aubeJoin,isAbsolute as __aubeIsAbs,resolve as __aubeResolve}from\"node:path\";\n";
const VITE_COMPAT_ANCHORS: &[&str] = &[
    "let allowDirs = server.fs.allow;",
    "let allowDirs = server.fs?.allow;",
    "let allowDirs = (_a = server.fs) === null || _a === void 0 ? void 0 : _a.allow;",
];
const VITE_COMPAT_MARKER: &str = "__aubeRfs(__aubeJoin";

/// Backport Vite 8.1's `.modules.yaml` allow-list sniff into the
/// project-local legacy Vite copies.
///
/// The linker may hardlink package files from the CAS. Atomic sibling
/// replacement is therefore load-bearing: truncating the installed
/// file in place would mutate the shared CAS inode.
pub(super) fn patch_legacy_vite_copies(
    aube_dir: &Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    global_virtual_store: &Path,
    modules_dir_name: &str,
) -> std::io::Result<usize> {
    let global_virtual_store = std::fs::canonicalize(global_virtual_store)
        .unwrap_or_else(|_| global_virtual_store.to_path_buf());
    let mut patched = 0;
    for dep_path in legacy_vite_dep_paths(graph) {
        let Some(pkg) = graph.packages.get(&dep_path) else {
            continue;
        };
        let entry = aube_lockfile::dep_path_filename::dep_path_to_filename(
            &dep_path,
            virtual_store_dir_max_length,
        );
        let vite_dir = aube_dir.join(entry).join("node_modules").join(&pkg.name);
        let real_vite_dir = match std::fs::canonicalize(&vite_dir) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if real_vite_dir.starts_with(&global_virtual_store) {
            return Err(std::io::Error::other(format!(
                "refusing to patch shared Vite package at {}",
                real_vite_dir.display()
            )));
        }
        let dist_node = real_vite_dir.join("dist").join("node");
        if !dist_node.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_vite_js(&dist_node, &mut files, 0)?;
        for file in files {
            patched += usize::from(patch_vite_file(&file, modules_dir_name)?);
        }
    }
    Ok(patched)
}

pub(super) fn legacy_vite_patches_are_current(aube_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(aube_dir) else {
        return false;
    };
    let mut inspected = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let modules_dir = entry.path().join("node_modules");
        let Ok(packages) = std::fs::read_dir(modules_dir) else {
            continue;
        };
        for package in packages.flatten() {
            let package_dir = package.path();
            let Ok(raw) = aube_util::package_json::read(package_dir.join("package.json")) else {
                continue;
            };
            let Ok(manifest) = aube_util::package_json::parse::<serde_json::Value>(&raw) else {
                return false;
            };
            if manifest.get("name").and_then(serde_json::Value::as_str) != Some("vite") {
                continue;
            }
            let Some(version) = manifest.get("version").and_then(serde_json::Value::as_str) else {
                return false;
            };
            if !vite_needs_modules_metadata_backport(version) {
                continue;
            }
            let real_package_dir =
                std::fs::canonicalize(&package_dir).unwrap_or_else(|_| package_dir.clone());
            if !inspected.insert(real_package_dir.clone()) {
                continue;
            }
            let mut files = Vec::new();
            if collect_vite_js(&real_package_dir.join("dist").join("node"), &mut files, 0).is_err()
            {
                return false;
            }
            for file in files {
                let Ok(source) = std::fs::read_to_string(file) else {
                    return false;
                };
                if !source.contains(VITE_COMPAT_MARKER)
                    && VITE_COMPAT_ANCHORS
                        .iter()
                        .any(|anchor| source.contains(anchor))
                {
                    return false;
                }
            }
        }
    }
    true
}

fn collect_vite_js(
    dir: &Path,
    out: &mut Vec<std::path::PathBuf>,
    depth: usize,
) -> std::io::Result<()> {
    if depth > 8 {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_vite_js(&path, out, depth + 1)?;
        } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "js") {
            out.push(path);
        }
    }
    Ok(())
}

fn patch_vite_file(file: &Path, modules_dir_name: &str) -> std::io::Result<bool> {
    let source = std::fs::read_to_string(file)?;
    if source.contains(VITE_COMPAT_MARKER) {
        return Ok(false);
    }
    let Some(anchor) = VITE_COMPAT_ANCHORS
        .iter()
        .find(|anchor| source.contains(**anchor))
    else {
        return Ok(false);
    };
    let modules_dir = serde_json::to_string(modules_dir_name).map_err(std::io::Error::other)?;
    let insert = format!(
        ";const __awr=searchForWorkspaceRoot(root);\
if(!allowDirs)allowDirs=[__awr];\
try{{const __ac=__aubeRfs(__aubeJoin(__awr,{modules_dir},\".modules.yaml\"),\"utf-8\");\
let __av;try{{__av=JSON.parse(__ac).virtualStoreDir;}}catch{{const __am=__ac.match(/^virtualStoreDir:\\s*(.+?)\\s*(?:#.*)?$/m);\
if(__am)try{{__av=JSON.parse(__am[1]);}}catch{{__av=__am[1];}}}}\
if(__av){{if(__aubeIsAbs(__av))allowDirs.push(__av);\
else if(__av.startsWith(\"..\"))allowDirs.push(__aubeResolve(__aubeJoin(__awr,{modules_dir}),__av));}}}}catch{{void 0;}}"
    );
    let patched = source.replacen(anchor, &format!("{anchor}{insert}"), 1);
    let patched = format!("{VITE_COMPAT_PREPEND}{patched}");
    aube_util::fs_atomic::atomic_write(file, patched.as_bytes())?;
    Ok(true)
}

/// A virtual-store mode change found on disk: the existing tree was linked
/// with the global virtual store `existing` and this install will link it
/// `planned`. The two layouts cannot share a `node_modules`, so the old tree is
/// removed and rebuilt from scratch.
///
/// Detection and removal are split on purpose. Detection runs where the
/// layout is decided, early in `install::run`; [`Self::reset`] runs only once
/// resolution, fetch and every pre-link gate (frozen-lockfile drift, trust
/// policy, OSV, engines) have passed, immediately before the link phase. A
/// failure anywhere before that point leaves the user's previous tree intact
/// (#841). While a reset is pending nothing may write into the old tree, so
/// the caller drains the fetch-pipelined prewarm instead of running it and
/// skips the fetch phase's already-linked shortcut, which would otherwise
/// classify entries of the layout about to be deleted.
pub(super) struct PendingModeReset {
    cwd: PathBuf,
    aube_dir: PathBuf,
    modules_dir_name: String,
    existing: bool,
    planned: bool,
}

impl PendingModeReset {
    pub(super) fn detect(
        cwd: &Path,
        aube_dir: &Path,
        modules_dir_name: &str,
        shared_store: bool,
        settings_ctx: &aube_settings::ResolveCtx<'_>,
    ) -> Option<Self> {
        let global_virtual_store =
            crate::commands::global_virtual_store_dir_with_ctx(cwd, settings_ctx);
        let existing = detect_existing_global_virtual_store(
            cwd,
            aube_dir,
            modules_dir_name,
            &global_virtual_store,
        )?;
        (existing != shared_store).then(|| Self {
            cwd: cwd.to_path_buf(),
            aube_dir: aube_dir.to_path_buf(),
            modules_dir_name: modules_dir_name.to_string(),
            existing,
            planned: shared_store,
        })
    }

    /// Remove the old tree. `keep` names directories that must survive even
    /// when they sit inside it: the store this install just fetched into, when
    /// `storeDir` is configured under `node_modules`. Before the reset was
    /// deferred it ran ahead of the fetch, which repopulated such a store.
    ///
    /// A kept path can reach the tree through a symlink either way: spelled
    /// through a link inside `node_modules` that points elsewhere (the indices
    /// name files through the link, so the link itself must stay), or spelled
    /// outside through a link that points into it. So each is matched both
    /// as written, against the walked path, and canonicalized, against the
    /// walked path's real location.
    pub(super) fn reset(self, keep: &[PathBuf]) -> miette::Result<()> {
        let from = if self.existing { "enabled" } else { "disabled" };
        let to = if self.planned { "enabled" } else { "disabled" };
        let modules_dir_path = self.cwd.join(&self.modules_dir_name);
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_GVS_MODE_CHANGED,
            "global virtual store {from} → {to}; removing {} and reinstalling from scratch",
            modules_dir_path.display()
        );
        let keep = KeepPaths::of(keep);
        // First, or a reset cut short leaves state that describes what is gone.
        if !is_linked(&self.cwd, &state::state_dir(&self.cwd)) {
            state::remove_state(&self.cwd).map_err(|e| {
                miette!("global virtual store transition: failed to remove install state: {e}")
            })?;
        }
        remove_packages(&self.cwd, &self.aube_dir, &keep)?;
        remove_dir_all_except(&modules_dir_path, &keep).map_err(|e| {
            miette!(
                "global virtual store transition: failed to remove {}: {e}",
                modules_dir_path.display()
            )
        })?;
        if !self.aube_dir.starts_with(&modules_dir_path) {
            remove_dir_all_except(&self.aube_dir, &keep).map_err(|e| {
                miette!(
                    "global virtual store transition: failed to remove {}: {e}",
                    self.aube_dir.display()
                )
            })?;
        }
        Ok(())
    }
}

pub(super) struct KeepPaths {
    written: Vec<PathBuf>,
    real: Vec<PathBuf>,
}

impl KeepPaths {
    pub(super) fn of(paths: &[PathBuf]) -> Self {
        let real = paths.iter();
        Self {
            written: paths.to_vec(),
            real: real
                .filter_map(|path| std::fs::canonicalize(path).ok())
                .collect(),
        }
    }

    /// Whether the entry at `written` (real location `real`) is kept or leads
    /// to something kept.
    fn covers(&self, written: &Path, real: &Path) -> bool {
        self.written.iter().any(|k| k.starts_with(written))
            || self.real.iter().any(|k| k.starts_with(real))
    }

    fn is_kept(&self, written: &Path, real: &Path) -> bool {
        self.written.iter().any(|k| k == written) || self.real.iter().any(|k| k == real)
    }
}

/// Whether `dir` is a link or behind one in the project at `cwd`. What is there belongs to
/// another tree, which can be in use.
pub(super) fn is_linked(cwd: &Path, dir: &Path) -> bool {
    let in_project = |dir: &&Path| dir.starts_with(cwd) && *dir != cwd;
    let above = dir.ancestors().skip(1).take_while(in_project);
    let is_link = |dir: &Path| dir.symlink_metadata().is_ok_and(|it| !it.is_dir());
    std::iter::once(dir).chain(above).any(is_link)
}

/// Remove the packages of the virtual store `aube_dir`, ahead of the tree that they are in. If
/// that is cut short, the next install finds each package either whole or not at all.
///
/// Those of another tree stay ([`is_linked`]), and what removes this one afterwards takes the
/// link alone.
pub(super) fn remove_packages(cwd: &Path, aube_dir: &Path, keep: &KeepPaths) -> miette::Result<()> {
    if is_linked(cwd, aube_dir) {
        return Ok(());
    }
    let real = std::fs::canonicalize(aube_dir).unwrap_or_else(|_| aube_dir.to_path_buf());
    for (name, dir) in aube_store::entries_in(aube_dir) {
        if keep.covers(&dir, &real.join(name)) {
            continue;
        }
        aube_store::remove_entry(&dir).map_err(|error| {
            let removed = format!("failed to remove {}: {error}", dir.display());
            match aube_linker::still_open_help(&error) {
                Some(help) => miette!(help = help, "{removed}"),
                None => miette!("{removed}"),
            }
        })?;
    }
    Ok(())
}

/// [`remove_dir_all_if_exists`], sparing every kept path and the entries
/// leading down to it. A symlink on the way to a kept path is kept as is
/// rather than followed.
fn remove_dir_all_except(path: &Path, keep: &KeepPaths) -> std::io::Result<()> {
    let real = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    remove_children_except(path, &real, keep)
}

fn remove_children_except(written: &Path, real: &Path, keep: &KeepPaths) -> std::io::Result<()> {
    if keep.is_kept(written, real) {
        return Ok(());
    }
    if !keep.covers(written, real) {
        return remove_dir_all_if_exists(written);
    }
    for entry in std::fs::read_dir(written)? {
        let entry = entry?;
        let real = real.join(entry.file_name());
        remove_entry_except(&entry.path(), &real, entry.file_type()?, keep)?;
    }
    Ok(())
}

pub(super) fn remove_entry_except(
    entry: &Path,
    real: &Path,
    kind: std::fs::FileType,
    keep: &KeepPaths,
) -> std::io::Result<()> {
    if keep.covers(entry, real) {
        // A real directory's location is its parent's plus its name; a
        // symlink is not followed, so that holds for every recursion.
        match kind.is_dir() {
            true => remove_children_except(entry, real, keep),
            false => Ok(()),
        }
    } else if kind.is_dir() {
        std::fs::remove_dir_all(entry)
    } else {
        aube_util::fs::remove_link(entry)
    }
}

fn remove_dir_all_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_linker::NodeLinker;
    use aube_lockfile::{DepType, DirectDep, LockedPackage};

    // Regression for issue #71: the mode-change check must predict the
    // *effective* layout, which the linker forces to per-project whenever
    // the hidden hoist tree is on (the default) or the layout is hoisted.
    // Before the fix, the mode-change check was fed the raw `planned_gvs`
    // (`true` off-CI), so a default project — whose linker materializes
    // per-project (`false`) — saw a spurious `disabled → enabled` flip on
    // every non-fast-path install (e.g. `add` in a workspace member),
    // wiping node_modules each time.

    // The stock (upstream) coupling: `gvs_over_default_hoist == false`, where a
    // default hoist=true still vetoes the shared store. Passing the flag
    // explicitly keeps these hermetic (no reliance on a process-global embedder).

    #[test]
    fn default_project_predicts_per_project_so_no_spurious_reset() {
        // hoist=true (default), isolated (default), store requested on (off-CI):
        // the linker writes per-project, so the effective mode is `false`.
        assert!(
            !Materialization::resolve(false, true, true, None, NodeLinker::Isolated)
                .uses_shared_store()
        );
    }

    #[test]
    fn store_active_only_when_hoist_off_and_isolated() {
        assert!(
            Materialization::resolve(false, true, false, Some(false), NodeLinker::Isolated)
                .uses_shared_store()
        );
    }

    #[test]
    fn hoisted_layout_never_uses_shared_store() {
        assert!(
            !Materialization::resolve(false, true, false, Some(false), NodeLinker::Hoisted)
                .uses_shared_store()
        );
        assert!(
            !Materialization::resolve(false, true, true, None, NodeLinker::Hoisted)
                .uses_shared_store()
        );
    }

    #[test]
    fn requested_off_stays_off_regardless_of_hoist() {
        assert!(
            !Materialization::resolve(false, false, false, Some(false), NodeLinker::Isolated)
                .uses_shared_store()
        );
        assert!(
            !Materialization::resolve(false, false, true, None, NodeLinker::Isolated)
                .uses_shared_store()
        );
    }

    // The `gvs_over_default_hoist` (nub) coupling, exercised through
    // `Materialization::resolve` with the flag passed explicitly (no
    // process-global embedder registration). Only an EXPLICIT hoist=true vetoes
    // the shared store. The asserted `uses_shared_store()` values are identical
    // to the former `effective_gvs_impl` outputs — behavior is preserved; the
    // enum only makes the illegal shared-store-plus-hidden-tree state
    // unrepresentable.

    #[test]
    fn flag_default_hoist_lets_store_engage() {
        // hoist resolves to the default `true` but was never explicitly set:
        // the shared store engages off-CI on the isolated layout.
        assert_eq!(
            Materialization::resolve(true, true, true, None, NodeLinker::Isolated),
            Materialization::Symlink
        );
    }

    #[test]
    fn flag_explicit_hoist_true_vetoes_store() {
        // An explicit hoist=true (e.g. nub's injected-deps embedder push) keeps
        // per-project + hidden tree, even off-CI.
        assert_eq!(
            Materialization::resolve(true, true, true, Some(true), NodeLinker::Isolated),
            Materialization::DiskWithHiddenTree
        );
    }

    #[test]
    fn flag_explicit_hoist_false_keeps_store_on() {
        assert_eq!(
            Materialization::resolve(true, true, false, Some(false), NodeLinker::Isolated),
            Materialization::Symlink
        );
    }

    #[test]
    fn flag_ci_and_hoisted_stay_off() {
        // planned off (CI) ⇒ off regardless of hoist explicitness.
        assert!(
            !Materialization::resolve(true, false, true, None, NodeLinker::Isolated)
                .uses_shared_store()
        );
        // hoisted layout never engages the shared store.
        assert!(
            !Materialization::resolve(true, true, true, None, NodeLinker::Hoisted)
                .uses_shared_store()
        );
    }

    #[test]
    fn hidden_tree_is_built_only_when_store_is_off() {
        // Default hoist, store on ⇒ no hidden tree (can't live in a shared store).
        assert!(
            !Materialization::resolve(true, true, true, None, NodeLinker::Isolated)
                .build_hidden_tree()
        );
        // Default hoist, store off (CI / per-project) ⇒ hidden tree built.
        assert!(
            Materialization::resolve(true, false, true, None, NodeLinker::Isolated)
                .build_hidden_tree()
        );
        // Explicit hoist=false ⇒ never a hidden tree.
        assert!(
            !Materialization::resolve(true, false, false, Some(false), NodeLinker::Isolated)
                .build_hidden_tree()
        );
    }

    #[test]
    fn symlink_never_builds_a_hidden_tree() {
        // The soundness invariant the type enforces: whenever the shared store
        // is live, no hidden tree — across every combination of inputs.
        for gvs_over_default_hoist in [false, true] {
            for planned_gvs in [false, true] {
                for resolved_hoist in [false, true] {
                    for hoist_explicit in [None, Some(false), Some(true)] {
                        for node_linker in [NodeLinker::Isolated, NodeLinker::Hoisted] {
                            let m = Materialization::resolve(
                                gvs_over_default_hoist,
                                planned_gvs,
                                resolved_hoist,
                                hoist_explicit,
                                node_linker,
                            );
                            assert!(
                                !(m.uses_shared_store() && m.build_hidden_tree()),
                                "shared store must never carry a hidden tree: {m:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    // The previously-SILENT contradiction (explicit enableGlobalVirtualStore=true
    // + a layout that structurally excludes the shared store) is now a loud
    // error at the config boundary.

    #[test]
    fn explicit_store_plus_explicit_hoist_is_a_loud_error() {
        assert!(
            reject_gvs_layout_contradiction(Some(true), Some(true), NodeLinker::Isolated).is_err()
        );
    }

    #[test]
    fn explicit_store_plus_hoisted_layout_is_a_loud_error() {
        assert!(reject_gvs_layout_contradiction(Some(true), None, NodeLinker::Hoisted).is_err());
    }

    #[test]
    fn store_with_default_hoist_or_no_explicit_request_is_not_a_conflict() {
        // Default hoist (None) + explicit store request: no conflict — the
        // profile lets a default hoist engage the store.
        assert!(reject_gvs_layout_contradiction(Some(true), None, NodeLinker::Isolated).is_ok());
        // No explicit store request: never a conflict, whatever the layout.
        assert!(reject_gvs_layout_contradiction(None, Some(true), NodeLinker::Isolated).is_ok());
        assert!(
            reject_gvs_layout_contradiction(Some(false), Some(true), NodeLinker::Hoisted).is_ok()
        );
    }

    // The prewarm materializer must mirror the link phase's *effective*
    // decision for the isolated linker so its per-package work lands where
    // `link_all` reads it. Under default isolated (`hoist=true`,
    // effective=false) it must route per-project; under GVS (`hoist=false`,
    // effective=true) it stays on the shared store.
    #[test]
    fn prewarm_isolated_mirrors_effective_gvs() {
        // default isolated (hoist=true) → effective false → per-project
        assert_eq!(
            prewarm_global_virtual_store_override(NodeLinker::Isolated, false, None),
            Some(false)
        );
        // GVS (hoist=false) → effective true → shared store
        assert_eq!(
            prewarm_global_virtual_store_override(NodeLinker::Isolated, true, None),
            Some(true)
        );
        // An explicit raw override is overridden by the effective decision:
        // the link phase ignores it once hoist forces per-project.
        assert_eq!(
            prewarm_global_virtual_store_override(NodeLinker::Isolated, false, Some(true)),
            Some(false)
        );
    }

    // The hoisted linker discards `.aube`, so its prewarm decision is left
    // as-is (the raw override) — never forced per-project, which would
    // strand orphan `.aube/<dep_path>` dirs the hoisted sweep can't reclaim.
    #[test]
    fn prewarm_hoisted_passes_raw_override_through() {
        assert_eq!(
            prewarm_global_virtual_store_override(NodeLinker::Hoisted, false, Some(true)),
            Some(true)
        );
        assert_eq!(
            prewarm_global_virtual_store_override(NodeLinker::Hoisted, false, None),
            None
        );
    }

    #[test]
    fn a_reset_around_a_kept_store_removes_links_and_keeps_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep me").unwrap();
        let modules = dir.path().join("node_modules");
        let store = modules.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let link = modules.join("dep");
        aube_linker::create_dir_link(&target, &link).unwrap();

        let keep = KeepPaths {
            real: vec![std::fs::canonicalize(&store).unwrap()],
            written: vec![store.clone()],
        };
        remove_dir_all_except(&modules, &keep).unwrap();

        assert!(link.symlink_metadata().is_err());
        assert!(target.join("keep.txt").exists());
        assert!(store.is_dir());
    }

    #[test]
    fn writes_vite_metadata_for_each_importer_and_preserves_unknown_keys() {
        let tmp = tempfile::tempdir().expect("tempdir should be created");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("node_modules"))
            .expect("root node_modules should be created");
        std::fs::create_dir_all(root.join("packages/app/node_modules"))
            .expect("member node_modules should be created");
        std::fs::write(
            root.join("node_modules/.modules.yaml"),
            br#"{"packageManager":"pnpm@11.0.0","virtualStoreDir":".pnpm"}"#,
        )
        .expect("existing metadata should be written");
        std::fs::write(
            root.join("packages/app/node_modules/.modules.yaml"),
            "layoutVersion: 5\n# preserve this comment\nvirtualStoreDir: .pnpm\nhoistPattern:\n  - '*'\n",
        )
        .expect("existing pnpm YAML should be written");

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.importers.insert(".".to_string(), Default::default());
        graph
            .importers
            .insert("packages/app".to_string(), Default::default());
        let synthetic_importer = "packages/app/node_modules/vite@5.4.21";
        graph
            .importers
            .insert(synthetic_importer.to_string(), Default::default());
        let store = root.join("shared/virtual-store");

        write_modules_metadata(root, &graph, "node_modules", &store)
            .expect("metadata should be written");

        for project in [root.to_path_buf(), root.join("packages/app")] {
            let bytes = std::fs::read(project.join("node_modules/.modules.yaml"))
                .expect("metadata should exist");
            assert_eq!(
                metadata_virtual_store_dir(&bytes).as_deref(),
                Some(store.to_string_lossy().as_ref())
            );
        }
        let root_metadata: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("node_modules/.modules.yaml"))
                .expect("root metadata should exist"),
        )
        .expect("root metadata should parse");
        assert_eq!(root_metadata["packageManager"], package_manager_spec());
        let member_metadata =
            std::fs::read_to_string(root.join("packages/app/node_modules/.modules.yaml"))
                .expect("member metadata should be readable");
        assert!(member_metadata.contains("layoutVersion: 5"));
        assert!(member_metadata.contains("# preserve this comment"));
        assert!(member_metadata.contains("hoistPattern:\n  - '*'"));
        assert_eq!(
            metadata_string(member_metadata.as_bytes(), "packageManager"),
            Some(package_manager_spec())
        );
        assert_eq!(
            metadata_virtual_store_dir(member_metadata.as_bytes()).as_deref(),
            Some(store.to_string_lossy().as_ref())
        );
        assert!(
            !root
                .join(synthetic_importer)
                .join("node_modules/.modules.yaml")
                .exists(),
            "synthetic peer-context importers must not get filesystem metadata"
        );
        assert!(modules_metadata_is_current(
            root,
            graph.importers.keys().map(String::as_str),
            "node_modules",
            Some(&store)
        ));
        // A file from a release that wrote only `virtualStoreDir` must send
        // the next install down the full path so the field gets written.
        let root_metadata_path = root.join("node_modules/.modules.yaml");
        let current = std::fs::read(&root_metadata_path).expect("root metadata should exist");
        std::fs::write(
            &root_metadata_path,
            format!(
                "virtualStoreDir: {}\n",
                serde_json::to_string(&store.to_string_lossy())
                    .expect("store path should serialize")
            ),
        )
        .expect("legacy metadata should be written");
        assert!(!modules_metadata_is_current(
            root,
            graph.importers.keys().map(String::as_str),
            "node_modules",
            Some(&store)
        ));
        std::fs::write(&root_metadata_path, current).expect("root metadata should be restored");
        std::fs::remove_file(root.join("packages/app/node_modules/.modules.yaml"))
            .expect("member metadata should be removed");
        assert!(!modules_metadata_is_current(
            root,
            graph.importers.keys().map(String::as_str),
            "node_modules",
            Some(&store)
        ));
    }

    #[test]
    fn metadata_that_lost_its_content_is_written_anew() {
        let fields = owned_modules_metadata("/shared/store");
        assert_eq!(
            upsert_modules_metadata(b"", &fields).unwrap(),
            upsert_modules_metadata(b"{}", &fields).unwrap()
        );
    }

    #[test]
    fn rewrites_flow_style_yaml_as_a_valid_mapping() {
        for existing in [
            "{virtualStoreDir: .pnpm, layoutVersion: 5}\n",
            "%YAML 1.2\n---\n{virtualStoreDir: .pnpm, layoutVersion: 5}\n",
        ] {
            let updated = upsert_modules_metadata(
                existing.as_bytes(),
                &owned_modules_metadata("/shared/store"),
            )
            .expect("metadata should update");
            let parsed: yaml_serde::Value = yaml_serde::from_slice(&updated)
                .expect("updated metadata should remain valid YAML");
            let mapping = parsed
                .as_mapping()
                .expect("updated metadata should remain a mapping");
            assert_eq!(
                mapping
                    .get(yaml_serde::Value::String("virtualStoreDir".to_string()))
                    .and_then(yaml_serde::Value::as_str),
                Some("/shared/store")
            );
            assert_eq!(
                mapping
                    .get(yaml_serde::Value::String("layoutVersion".to_string()))
                    .and_then(yaml_serde::Value::as_i64),
                Some(5)
            );
        }
    }

    #[test]
    fn rewrites_block_scalar_yaml_without_leaving_scalar_lines() {
        let existing = b"virtualStoreDir: |-\n  .pnpm\nlayoutVersion: 5\nhoistPattern:\n  - '*'\n";
        let updated = upsert_modules_metadata(existing, &owned_modules_metadata("/shared/store"))
            .expect("metadata should update");
        let parsed: yaml_serde::Value =
            yaml_serde::from_slice(&updated).expect("updated metadata should remain valid YAML");
        let mapping = parsed
            .as_mapping()
            .expect("updated metadata should remain a mapping");
        assert_eq!(
            mapping
                .get(yaml_serde::Value::String("virtualStoreDir".to_string()))
                .and_then(yaml_serde::Value::as_str),
            Some("/shared/store")
        );
        assert_eq!(
            mapping
                .get(yaml_serde::Value::String("layoutVersion".to_string()))
                .and_then(yaml_serde::Value::as_i64),
            Some(5)
        );
    }

    #[test]
    fn inserts_metadata_before_an_explicit_document_end() {
        let existing = b"layoutVersion: 5\nhoistPattern:\n  - '*'\n...\n";
        let updated = upsert_modules_metadata(existing, &owned_modules_metadata("/shared/store"))
            .expect("metadata should update");
        let parsed: yaml_serde::Value =
            yaml_serde::from_slice(&updated).expect("updated metadata should remain valid YAML");
        let mapping = parsed
            .as_mapping()
            .expect("updated metadata should remain a mapping");
        assert_eq!(
            mapping
                .get(yaml_serde::Value::String("virtualStoreDir".to_string()))
                .and_then(yaml_serde::Value::as_str),
            Some("/shared/store")
        );
    }

    #[test]
    fn metadata_disambiguates_gvs_trees_with_only_local_packages() {
        let tmp = tempfile::tempdir().expect("tempdir should be created");
        let root = tmp.path();
        let aube_dir = root.join("node_modules/.aube");
        std::fs::create_dir_all(aube_dir.join("vendor-dir@9.9.9"))
            .expect("local package should be created");
        let shared_store = root.join("shared/virtual-store");
        std::fs::write(
            root.join("node_modules/.modules.yaml"),
            format!(
                "virtualStoreDir: {}\n",
                serde_json::to_string(&shared_store.to_string_lossy())
                    .expect("store path should serialize")
            ),
        )
        .expect("metadata should be written");

        assert_eq!(
            detect_existing_global_virtual_store(root, &aube_dir, "node_modules", &shared_store),
            Some(true)
        );
        std::fs::write(
            root.join("node_modules/.modules.yaml"),
            "virtualStoreDir: .pnpm\n",
        )
        .expect("pnpm metadata should be written");
        assert_eq!(
            detect_existing_global_virtual_store(root, &aube_dir, "node_modules", &shared_store),
            Some(false),
            "pnpm's relative local store must not imply aube GVS mode"
        );
    }

    #[test]
    fn legacy_direct_vite_is_selected_but_modern_vite_is_not() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "vite".to_string(),
                    dep_path: "vite@7.3.6".to_string(),
                    dep_type: DepType::Dev,
                    specifier: Some("^7.0.0".to_string()),
                },
                DirectDep {
                    name: "vite".to_string(),
                    dep_path: "vite@8.1.0".to_string(),
                    dep_type: DepType::Dev,
                    specifier: Some("^8.1.0".to_string()),
                },
            ],
        );
        for version in ["7.3.6", "8.1.0"] {
            let dep_path = format!("vite@{version}");
            graph.packages.insert(
                dep_path.clone(),
                LockedPackage {
                    name: "vite".to_string(),
                    version: version.to_string(),
                    dep_path,
                    ..Default::default()
                },
            );
        }

        assert_eq!(
            legacy_vite_dep_paths(&graph),
            ["vite@7.3.6".to_string()].into_iter().collect()
        );
    }

    #[test]
    fn legacy_vite_local_closure_includes_framework_ancestors_only() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "vitepress".to_string(),
                dep_path: "vitepress@1.6.4".to_string(),
                dep_type: DepType::Dev,
                specifier: Some("^1.6.0".to_string()),
            }],
        );
        graph.packages.insert(
            "vite@5.4.21".to_string(),
            LockedPackage {
                name: "vite".to_string(),
                version: "5.4.21".to_string(),
                dep_path: "vite@5.4.21".to_string(),
                ..Default::default()
            },
        );
        graph.packages.insert(
            "vitepress@1.6.4".to_string(),
            LockedPackage {
                name: "vitepress".to_string(),
                version: "1.6.4".to_string(),
                dep_path: "vitepress@1.6.4".to_string(),
                dependencies: [("vite".to_string(), "5.4.21".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        graph.packages.insert(
            "unrelated@1.0.0".to_string(),
            LockedPackage {
                name: "unrelated".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "unrelated@1.0.0".to_string(),
                ..Default::default()
            },
        );

        assert_eq!(
            legacy_vite_project_local_closure(&graph),
            ["vite@5.4.21".to_string(), "vitepress@1.6.4".to_string()]
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn legacy_vite_patch_is_anchored_idempotent_and_breaks_cas_hardlinks() {
        let tmp = tempfile::tempdir().expect("tempdir should be created");
        let aube_dir = tmp.path().join("project/node_modules/.aube");
        let vite_dir = aube_dir.join("vite@7.3.6/node_modules/vite");
        let chunks = vite_dir.join("dist/node/chunks");
        let global = tmp.path().join("global-virtual-store");
        std::fs::create_dir_all(&chunks).expect("Vite chunks should be created");
        std::fs::create_dir_all(&global).expect("global store should be created");
        std::fs::write(
            vite_dir.join("package.json"),
            r#"{"name":"vite","version":"7.3.6"}"#,
        )
        .expect("Vite manifest should be written");

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "vite".to_string(),
                dep_path: "vite@7.3.6".to_string(),
                dep_type: DepType::Dev,
                specifier: Some("^7.0.0".to_string()),
            }],
        );
        graph.packages.insert(
            "vite@7.3.6".to_string(),
            LockedPackage {
                name: "vite".to_string(),
                version: "7.3.6".to_string(),
                dep_path: "vite@7.3.6".to_string(),
                ..Default::default()
            },
        );

        let cas = tmp.path().join("cas.js");
        let chunk = chunks.join("config.js");
        let source = "let allowDirs = server.fs.allow;\n";
        std::fs::write(&cas, source).expect("CAS stand-in should be written");
        std::fs::hard_link(&cas, &chunk).expect("installed chunk should hardlink to CAS stand-in");

        let patched = patch_legacy_vite_copies(
            &aube_dir,
            &graph,
            aube_lockfile::dep_path_filename::DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
            &global,
            "vendor_modules",
        )
        .expect("legacy Vite should be patched");
        assert_eq!(patched, 1);
        let output = std::fs::read_to_string(&chunk).expect("patched chunk should be readable");
        assert!(output.starts_with(VITE_COMPAT_PREPEND));
        assert!(output.contains(VITE_COMPAT_MARKER));
        assert!(output.contains(r#"__aubeJoin(__awr,"vendor_modules",".modules.yaml")"#));
        assert!(!output.contains(r#"__aubeJoin(__awr,"node_modules",".modules.yaml")"#));
        assert_eq!(
            std::fs::read_to_string(&cas).expect("CAS stand-in should be readable"),
            source,
            "atomic replacement must not mutate the shared hardlink inode"
        );

        let second = patch_legacy_vite_copies(
            &aube_dir,
            &graph,
            aube_lockfile::dep_path_filename::DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
            &global,
            "vendor_modules",
        )
        .expect("second patch pass should succeed");
        assert_eq!(second, 0);
        assert!(legacy_vite_patches_are_current(&aube_dir));

        std::fs::write(&chunk, source).expect("unpatched Vite chunk should be restored");
        assert!(!legacy_vite_patches_are_current(&aube_dir));

        std::fs::write(&chunk, "export const untouched = true;\n")
            .expect("anchorless Vite chunk should be written");
        assert!(
            legacy_vite_patches_are_current(&aube_dir),
            "an anchorless bundle is intentionally skipped by the patcher"
        );
    }

    #[test]
    fn legacy_vite_patch_matches_vite_two_through_eight_bundles() {
        let tmp = tempfile::tempdir().expect("tempdir should be created");
        for (index, anchor) in VITE_COMPAT_ANCHORS.iter().enumerate() {
            let chunk = tmp.path().join(format!("chunk-{index}.js"));
            std::fs::write(&chunk, format!("{anchor}\n"))
                .expect("synthetic Vite chunk should be written");
            assert!(patch_vite_file(&chunk, "node_modules").expect("matching anchor should patch"));
            let output = std::fs::read_to_string(&chunk).expect("patched chunk should be readable");
            assert!(output.contains(VITE_COMPAT_MARKER));
        }
    }
}
