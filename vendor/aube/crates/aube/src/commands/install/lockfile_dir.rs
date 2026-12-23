/// Return the graph the lockfile writer should serialize, honoring the
/// `persist_times` gate.
///
/// The resolver keeps publish times in `graph.times` whenever any of
/// time-based mode / `minimumReleaseAge` / `trustPolicy=no-downgrade`
/// is active (the in-memory map feeds the cutoff computation and the
/// embedder's `defaultTrust` floor). pnpm, however, persists a
/// top-level `time:` block to the lockfile *only* under
/// `resolution-mode=time-based`. This decouples the two: when
/// `persist_times` is false (any non-time-based mode), the writer sees a
/// `times`-free clone so the lockfile stays byte-for-byte pnpm-parity,
/// while the live in-memory graph (which the floor clones) keeps its
/// times intact.
///
/// Returns a borrow when `persist_times` is true (the common
/// time-based path and the no-times-recorded path both write the graph
/// unchanged) and an owned `times`-stripped clone otherwise.
pub(super) fn lockfile_graph_for_write(
    graph: &aube_lockfile::LockfileGraph,
    persist_times: bool,
) -> std::borrow::Cow<'_, aube_lockfile::LockfileGraph> {
    if persist_times || graph.times.is_empty() {
        std::borrow::Cow::Borrowed(graph)
    } else {
        let mut stripped = graph.clone();
        stripped.times.clear();
        std::borrow::Cow::Owned(stripped)
    }
}

/// Read a lockfile from `lockfile_dir`, preserve the detected kind,
/// and remap its importer key for the current project from the
/// project's relative-path key to `"."`. No-op when
/// `importer_key == "."`.
pub(super) fn parse_lockfile_dir_remapped_with_kind_and_options(
    lockfile_dir: &std::path::Path,
    importer_key: &str,
    manifest: &aube_manifest::PackageJson,
    options: aube_lockfile::ParseOptions,
) -> Result<(aube_lockfile::LockfileGraph, aube_lockfile::LockfileKind), aube_lockfile::Error> {
    let (mut graph, kind) =
        aube_lockfile::parse_lockfile_with_kind_and_options(lockfile_dir, manifest, options)?;
    graph.rename_importer(importer_key, ".");
    Ok((graph, kind))
}

/// [`aube_lockfile::merge_conflicted_lockfile`], with the importer key
/// remapped as [`parse_lockfile_dir_remapped_with_kind_and_options`] does.
pub(super) fn merge_conflicted_lockfile_dir_remapped(
    lockfile_dir: &std::path::Path,
    importer_key: &str,
    manifest: &aube_manifest::PackageJson,
    options: aube_lockfile::ParseOptions,
) -> Option<Result<(aube_lockfile::LockfileGraph, aube_lockfile::LockfileKind), aube_lockfile::Error>>
{
    aube_lockfile::merge_conflicted_lockfile(lockfile_dir, manifest, options).map(|merged| {
        merged.map(|(mut graph, kind)| {
            graph.rename_importer(importer_key, ".");
            (graph, kind)
        })
    })
}

/// Refuse to operate on a `--lockfile-dir` lockfile that already
/// records other importers besides the current project. This PR
/// scopes `--lockfile-dir` to single-project relocation; multi-
/// project shared lockfiles need workspace coordination (resolve
/// every importer's deps in one pass, prune packages by union of all
/// importers) which is out of scope. Without this guard, a second
/// project pointed at the same dir would silently orphan-strip the
/// first project's package entries on the next install. Loud-fail
/// here so the user can move to a workspace setup or pick a
/// different `lockfileDir`.
pub(super) fn guard_against_foreign_importers(
    lockfile_dir: &std::path::Path,
    importer_key: &str,
    graph: &aube_lockfile::LockfileGraph,
) -> Result<(), aube_lockfile::Error> {
    // Caller gates on `importer_key != "."`, so any `"."` entry on
    // disk is itself a project that ran `aube install` directly in
    // `lockfile_dir` without `--lockfile-dir`. That entry would be
    // dropped on write, so it counts as foreign.
    let foreign: Vec<&str> = graph
        .importers
        .keys()
        .map(String::as_str)
        .filter(|k| *k != importer_key)
        .collect();
    if foreign.is_empty() {
        return Ok(());
    }
    Err(aube_lockfile::Error::Parse(
        lockfile_dir.to_path_buf(),
        format!(
            "lockfile already records importers from other projects ({}); \
             aube does not yet support multi-project shared lockfiles outside a workspace. \
             Use a `pnpm-workspace.yaml` workspace, or point each project at its own `--lockfile-dir`.",
            foreign.join(", ")
        ),
    ))
}

/// Write `graph` to `lockfile_dir`, remapping the project's `"."`
/// importer key to its relative-path key from `lockfile_dir`.
/// No-op remap when `importer_key == "."`. `rewrite` writes even when the
/// resolved graph matches the file on disk (`--fix-lockfile`).
pub(super) fn write_lockfile_dir_remapped(
    lockfile_dir: &std::path::Path,
    importer_key: &str,
    graph: &aube_lockfile::LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: aube_lockfile::LockfileKind,
    rewrite: bool,
) -> Result<std::path::PathBuf, aube_lockfile::Error> {
    let write = if rewrite {
        aube_lockfile::rewrite_lockfile_as
    } else {
        aube_lockfile::write_lockfile_as
    };
    if importer_key == "." {
        return write(lockfile_dir, graph, manifest, kind);
    }
    let mut remapped = graph.clone();
    if !remapped.rename_importer(".", importer_key) {
        return Err(aube_lockfile::Error::Parse(
            lockfile_dir.to_path_buf(),
            format!(
                "in-memory lockfile graph missing `.` importer; cannot write under key `{importer_key}`"
            ),
        ));
    }
    write(lockfile_dir, &remapped, manifest, kind)
}

#[cfg(test)]
mod tests {
    use super::{
        lockfile_graph_for_write, parse_lockfile_dir_remapped_with_kind_and_options,
        write_lockfile_dir_remapped,
    };
    use std::borrow::Cow;

    /// The resolver keeps publish times in `graph.times` whenever
    /// minimumReleaseAge / trustPolicy / the defaultTrust floor is active,
    /// but pnpm serializes a `time:` block only under time-based
    /// resolution. Every lockfile write — the main write and the catch-up
    /// integrity rewrite — routes through this helper, so pinning its two
    /// branches guards the #520 parity leak (the rewrite path once wrote
    /// its own un-stripped clone, re-introducing `time:` on a
    /// non-time-based lockfile).
    #[test]
    fn strips_times_only_when_not_persisting() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .times
            .insert("foo@1.0.0".into(), "2020-01-01T00:00:00.000Z".into());

        // Non-time-based: the writer's view is `time:`-free, and the strip
        // is on a clone — the shared graph keeps its times for the floor.
        let stripped = lockfile_graph_for_write(&graph, false);
        assert!(stripped.times.is_empty());
        assert!(matches!(stripped, Cow::Owned(_)));
        assert!(!graph.times.is_empty());

        // Time-based: times persist, no clone made.
        let kept = lockfile_graph_for_write(&graph, true);
        assert_eq!(kept.times.len(), 1);
        assert!(matches!(kept, Cow::Borrowed(_)));
    }

    /// pnpm records a runtime under the project that asks for it, which a lockfile
    /// kept in another directory keys by its path.
    #[test]
    fn a_runtime_pin_moves_with_its_project() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir(&app).unwrap();
        let manifest = r#"{"name":"app","devEngines":{"runtime":{"name":"node","version":"24.4.0","onFail":"download"}}}"#;
        std::fs::write(app.join("package.json"), manifest).unwrap();
        let manifest = serde_json::from_str(manifest).unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        let pin = "specifier: runtime:24.4.0\n        version: runtime:24.4.0\n";
        let lockfile = format!(
            "lockfileVersion: '9.0'\n\nimporters:\n\n  app:\n    devDependencies:\n      node:\n        {pin}"
        );
        std::fs::write(&path, lockfile).unwrap();

        let options = aube_lockfile::ParseOptions::default();
        let (graph, kind) = parse_lockfile_dir_remapped_with_kind_and_options(
            dir.path(),
            "app",
            &manifest,
            options,
        )
        .unwrap();
        assert!(graph.runtimes.keys().eq(["."]), "{:?}", graph.runtimes);
        write_lockfile_dir_remapped(dir.path(), "app", &graph, &manifest, kind, true).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains(pin), "{written}");
    }
}
