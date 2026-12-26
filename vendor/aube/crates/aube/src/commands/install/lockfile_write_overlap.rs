//! Overlap the cold-install lockfile write (serialize + reformat +
//! atomic fs write) with the post-write link tail.
//!
//! On a fresh-resolve cold install the lockfile-write block runs as a
//! serial blocking span *before* `filter_graph` + the link phase. On a
//! large tree the serialize + pnpm-parity reformat + atomic write costs
//! 10-55 ms (measured: ~11 ms at 1.5k packages, ~54 ms at 4.2k), all of
//! it on the critical path while the linker sits idle.
//!
//! This moves that work onto a `spawn_blocking` task that runs concurrently
//! with `filter_graph`, the progress reconcile, and `run_link_phase`, then
//! joins before `run_finalize_phase` reads the graph again. The spawned
//! task operates on a clone of the graph (taken after the write-prep
//! mutations, before `filter_graph` mutates the original), so the cold
//! path now clones the graph twice — once here and once for the catch-up
//! integrity-rewrite holder. The extra clone is cheap relative to the
//! work it overlaps: a full graph clone measures ~0.6-3 ms, ~12-18x less
//! than the 11-55 ms write it hides, so the net win is the recovered write
//! time minus one clone (~10 ms at 1.5k packages, ~51 ms at 4.2k).
//!
//! On by default. `AUBE_DISABLE_LOCKFILE_WRITE_OVERLAP=1` reverts to the
//! old inline serial write (used for byte-identity comparison runs and as
//! a fork-discipline killswitch); under that env the caller writes inline
//! at the original point and never spawns a task, so the on-disk result is
//! byte-identical to the pre-overlap code (verified by an `install.bats`
//! cold-install diff).

use super::workspace::write_per_project_lockfiles;
use crate::diagnostic::IntoDiagnostic;
use miette::Context;
use std::collections::BTreeSet;
use std::path::PathBuf;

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

/// Owned inputs the spawned write task needs. All captures are owned so
/// the closure is `'static`. The graph is the only non-trivial capture (a
/// clone taken at the spawn site); the rest are cheap path/flag copies.
pub(super) struct LockfileWriteInputs {
    pub graph: aube_lockfile::LockfileGraph,
    pub manifest: aube_manifest::PackageJson,
    pub manifests: Vec<(String, aube_manifest::PackageJson)>,
    pub cwd: PathBuf,
    pub write_kind: aube_lockfile::LockfileKind,
    pub shared_workspace_lockfile: bool,
    pub has_workspace: bool,
    pub per_project_write_selection: Option<BTreeSet<String>>,
    pub rewrite_lockfile: bool,
}

/// An in-flight lockfile write. Dropping it blocks until the write has finished,
/// because `spawn_blocking` work outlives its `JoinHandle`: an install that
/// returns an error before [`join`] would otherwise leave the writer running
/// past the project lock, where it can land after `add` has restored the
/// project's lockfile. The wait is the tens of milliseconds the write takes, on
/// the failure path only; the writer runs on the blocking pool, so a
/// current-thread runtime cannot deadlock against it.
pub(super) struct LockfileWriteHandle {
    task: tokio::task::JoinHandle<miette::Result<()>>,
    /// Disconnects when the writer finishes, or is dropped without running.
    finished: std::sync::mpsc::Receiver<()>,
}

impl Drop for LockfileWriteHandle {
    fn drop(&mut self) {
        let _ = self.finished.recv();
    }
}

/// Returns whether the write-overlap optimization is enabled (the
/// default). `AUBE_DISABLE_LOCKFILE_WRITE_OVERLAP` (under the active
/// embedder's env prefix) disables it. Reads through `embedder_env` so a
/// host with no `env_prefix` exposes no branded toggle.
pub(super) fn overlap_enabled() -> bool {
    aube_util::env::embedder_env("DISABLE_LOCKFILE_WRITE_OVERLAP").is_none()
}

/// The serialize + reformat + atomic write, with the lockfile graph and
/// every parameter borrowed. Both the overlapped path (via the owned
/// `LockfileWriteInputs`) and the killswitch-disabled inline call site in
/// `mod.rs` call this with the SAME values, so the two produce
/// byte-identical output. This is the exact body the pre-overlap inline
/// write ran.
#[allow(clippy::too_many_arguments)]
pub(super) fn write_one(
    graph: &aube_lockfile::LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    manifests: &[(String, aube_manifest::PackageJson)],
    cwd: &std::path::Path,
    write_kind: aube_lockfile::LockfileKind,
    shared_workspace_lockfile: bool,
    has_workspace: bool,
    per_project_write_selection: Option<&BTreeSet<String>>,
    rewrite_lockfile: bool,
) -> miette::Result<()> {
    if shared_workspace_lockfile || !has_workspace {
        let write = match rewrite_lockfile {
            true => aube_lockfile::rewrite_lockfile_as,
            false => aube_lockfile::write_lockfile_as,
        };
        let written_path = write(cwd, graph, manifest, write_kind)
            .map_err(miette::Report::new)
            .wrap_err("failed to write lockfile")?;
        // Matches the format resolve.bats and similar tests assert against
        // (e.g. "Wrote aube-lock.yaml").
        tracing::debug!(
            "Wrote {}",
            written_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| written_path.display().to_string())
        );
    } else {
        write_per_project_lockfiles(
            cwd,
            graph,
            manifests,
            write_kind,
            per_project_write_selection,
            rewrite_lockfile,
        )?;
    }
    Ok(())
}

/// Spawn the lockfile write on a blocking thread so it overlaps the link
/// tail. Takes the owned clone of the graph + the other captures so the
/// closure is `'static`. The returned handle MUST be joined (via [`join`])
/// before the install completes so a write error still surfaces.
pub(super) fn spawn(inputs: LockfileWriteInputs) -> LockfileWriteHandle {
    spawn_write(move || {
        let _diag = aube_util::diag::Span::new(
            aube_util::diag::Category::Install,
            "lockfile_write_overlapped",
        );
        write_one(
            &inputs.graph,
            &inputs.manifest,
            &inputs.manifests,
            &inputs.cwd,
            inputs.write_kind,
            inputs.shared_workspace_lockfile,
            inputs.has_workspace,
            inputs.per_project_write_selection.as_ref(),
            inputs.rewrite_lockfile,
        )
    })
}

fn spawn_write(write: impl FnOnce() -> miette::Result<()> + Send + 'static) -> LockfileWriteHandle {
    let (finished_tx, finished) = std::sync::mpsc::channel::<()>();
    let task = tokio::task::spawn_blocking(move || {
        let _finished_tx = finished_tx;
        write()
    });
    LockfileWriteHandle { task, finished }
}

/// Join a spawned write handle, mapping a task panic to a diagnostic. A
/// write error surfaces here (at the join point, before finalize) rather
/// than being dropped. Returns the write's own `Result` unchanged so the
/// error chain is exactly what the inline path would have produced, with a
/// panic wrapped distinctly.
pub(super) async fn join(mut handle: LockfileWriteHandle) -> miette::Result<()> {
    match (&mut handle.task).await {
        Ok(write_result) => write_result,
        // `JoinError` is a plain `std::error::Error` (not a miette
        // `Diagnostic`), so the bridge to a `Report` is `into_diagnostic()`
        // on the `Result`.
        Err(join_err) => Result::<(), _>::Err(join_err)
            .into_diagnostic()
            .wrap_err("lockfile write task panicked"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[tokio::test]
    async fn dropping_the_handle_waits_for_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("written");
        let target = path.clone();
        let handle = spawn_write(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            std::fs::write(target, "done").unwrap();
            Ok(())
        });

        drop(handle);

        assert!(path.exists(), "the write outlived its handle");
    }
}
