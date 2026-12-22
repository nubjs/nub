//! Lockfile alignment for `nub pm use` — step 3 of the identity-setting verb
//! (spec: `identity-policy` (no such document) §`nub pm use`). The from-state
//! is the lockfile(s) on disk (artifacts carry resolution state); the
//! to-state is the target PM's format. Planning is pure — no writes, no
//! network — so `use` can refuse BEFORE touching the manifest or registry;
//! execution converts through the engine's conformance-gated writers
//! (aube-lockfile parse → `write_lockfile_as`), preserving resolution state
//! rather than delete-and-regenerating.
//!
//! The yarn asterisk: `use yarn` converts only to *classic* (v1) yarn.lock,
//! the writer proven against real yarn. A Berry yarn.lock under a classic pin,
//! another manager's lockfile under a Berry pin, or a graph using the
//! `workspace:` protocol yarn v1 cannot express, is refused before any write —
//! a pin-only half-switch would leave the declaration and the artifacts
//! disagreeing. So is a switch to npm, yarn v1 or bun of a graph with a
//! directory inside a git repository, which none of them can install.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use aube_lockfile::LockfileKind;

/// Nub's own lockfile name under nub identity (the two-mode model): the
/// engine's canonical-lockfile slot under nub's own basename — `nub.lock`,
/// whose format-agnostic `.lock` extension survives a future serialization
/// change. Bytes stay pnpm-lock v9 compatible. Carried on the NUB embedder
/// profile's `lockfile_basename`.
pub(crate) const NUB_LOCKFILE: &str = "nub.lock";

/// Nub's PRIOR canonical lockfile name, still recognized on read during the
/// rename transition (carried on the NUB profile's `lockfile_legacy_basenames`)
/// and migrated to [`NUB_LOCKFILE`] on the next mutating PM op. Same pnpm-lock
/// v9 bytes — the rename is byte-identical. Sunset at the next major.
pub(crate) const NUB_LEGACY_LOCKFILE: &str = "lock.yaml";

/// The known lockfile artifacts, in the engine's candidate precedence order
/// *within* each family (npm-shrinkwrap.json outranks package-lock.json as a
/// conversion source, matching npm and `aube_lockfile::lockfile_candidates`).
/// `lock.yaml` is nub's own artifact (the `nub` family). `aube-lock.yaml` is
/// deliberately absent: it is another tool's artifact, not part of nub's
/// identity model (nub never writes it and `use` neither keeps, converts,
/// nor removes it).
const LOCKFILES: &[(&str, &str)] = &[
    (NUB_LOCKFILE, "nub"),
    // Legacy nub name (pre-rename), still nub's artifact for alignment.
    (NUB_LEGACY_LOCKFILE, "nub"),
    ("pnpm-lock.yaml", "pnpm"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
    ("yarn.lock", "yarn"),
    ("npm-shrinkwrap.json", "npm"),
    ("package-lock.json", "npm"),
];

/// The primary on-disk filename for a target PM — what a conversion writes
/// and what the summary names for the fresh case.
pub(crate) fn lockfile_name(target: &str) -> &'static str {
    match target {
        "npm" => "package-lock.json",
        "pnpm" => "pnpm-lock.yaml",
        "yarn" => "yarn.lock",
        "bun" => "bun.lock",
        "nub" => NUB_LOCKFILE,
        other => unreachable!("use targets are npm/pnpm/yarn/bun/nub, got {other}"),
    }
}

/// What `nub pm use <target>` will do to the lockfiles at the project root.
/// Decided before anything is written; rendered file-by-file in the summary.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlignPlan {
    /// No lockfile on disk — nothing to align; the next install writes the
    /// target's format (Axiom 4 / the fresh-with-pin row).
    Fresh,
    /// The target's lockfile is already on disk: kept verbatim (no rewrite),
    /// and it is authoritative — any stray other-format files are removed.
    Keep { kept: PathBuf, remove: Vec<PathBuf> },
    /// A single other-format lockfile: converted to the target's format via
    /// the gated writers, then the source file(s) removed (migrated, not
    /// abandoned — leaving them would recreate a multi-lockfile ambiguity).
    Convert {
        from: PathBuf,
        from_kind: LockfileKind,
        remove: Vec<PathBuf>,
    },
    /// The pnpm ↔ nub pair: same bytes (`nub.lock` IS pnpm-v9 format under
    /// a generic name), different filename — a rename, never a parse/rewrite,
    /// so the file stays byte-identical and the real PM's `--frozen-lockfile`
    /// acceptance is preserved exactly.
    Rename { from: PathBuf, remove: Vec<PathBuf> },
}

/// Decide the alignment for `root` → `target` (one of npm/pnpm/yarn/bun/nub).
/// Errors are the spec's refusals, raised before any write:
///
/// - multiple foreign-format lockfiles with the target's absent — nub can't
///   infer which one carries the real resolution state;
/// - a classic-yarn target over a Berry yarn.lock — same filename, but
///   keeping it under a classic pin would silently downgrade the format;
/// - a Berry target (`berry`) over another manager's lockfile — no writer for
///   Berry's format is proven against real Yarn, so nothing is converted;
/// - a binary `bun.lockb` as the only conversion source — the engine can't
///   read it (text `bun.lock` is the supported format).
///
/// A Berry target keeps any yarn.lock: a v1 file is one Yarn 2+ migrates
/// itself on its first install.
pub(crate) fn plan_alignment(root: &Path, target: &str, berry: bool) -> Result<AlignPlan> {
    let present: Vec<(PathBuf, &str)> = LOCKFILES
        .iter()
        .map(|(file, pm)| (root.join(file), *pm))
        .filter(|(path, _)| path.is_file())
        .collect();
    if present.is_empty() {
        return Ok(AlignPlan::Fresh);
    }

    let (target_files, foreign): (Vec<_>, Vec<_>) =
        present.into_iter().partition(|(_, pm)| *pm == target);
    let remove: Vec<PathBuf> = foreign.iter().map(|(p, _)| p.clone()).collect();

    if let Some((kept, _)) = target_files.into_iter().next() {
        // Same filename, different format: a Berry yarn.lock under a classic
        // `use yarn` would silently downgrade the project's lockfile from
        // Berry to v1 — a format change the user didn't ask for, not the
        // declaration-only switch `use` promises. Refuse and point at the
        // Berry-native path. (Classic-yarn *write* fidelity is proven — see
        // the conformance yarn leg — so this is a format-preservation refusal,
        // not a write-fidelity one.)
        if target == "yarn" && !berry && aube_lockfile::yarn::is_berry_path(&kept) {
            bail!(
                "this project's yarn.lock is Yarn 2+ format — pinning classic yarn \
                 would silently downgrade it to v1. Pin a Yarn 2+ release instead \
                 (e.g. nub pm use yarn@4), or pick another manager: \
                 nub pm use pnpm | npm | bun."
            );
        }
        return Ok(AlignPlan::Keep { kept, remove });
    }
    if berry && let Some((from, _)) = foreign.first() {
        let file = from.file_name().unwrap_or_default().to_string_lossy();
        bail!(
            "nub can't convert {file} to Yarn 2+'s lockfile format. Delete {file} and \
             rerun `nub pm use`; the pinned Yarn then writes yarn.lock on its first \
             `yarn install`, resolving versions afresh."
        );
    }

    // Target's format absent: exactly one foreign family converts; more is
    // an ambiguity nub refuses to guess through.
    let mut foreign_pms: Vec<&str> = foreign.iter().map(|(_, pm)| *pm).collect();
    foreign_pms.dedup();
    if foreign_pms.len() > 1 {
        let files = foreign
            .iter()
            .map(|(p, _)| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "multiple lockfiles found ({files}) and none is {target}'s — nub can't \
             infer which lockfile to migrate. Remove the stale ones first, then rerun \
             `nub pm use {target}`."
        );
    }

    // `nub pm use yarn` pins *classic* (v1) yarn and writes a classic
    // yarn.lock. The classic writer is proven against real yarn: a yarn.lock
    // nub writes from any source (pnpm/npm/bun) is accepted by yarn 1.13 and
    // 1.22 under `--frozen-lockfile` with zero churn and a correct
    // node_modules (tests/conformance Direction-B yarn leg). yarn v1's frozen
    // check validates that the manifest is satisfiable by the lockfile, not
    // byte-identity, so the writer's lossy bits (no `resolved` URL, resolved
    // versions in place of declared ranges) are tolerated. So a converting
    // `use yarn` is allowed for classic. (The berry case never reaches here:
    // an existing berry yarn.lock is the `Keep`-with-classic-conflict refusal
    // above — `use yarn` does not convert *to* berry.)
    let (from, from_pm) = foreign
        .first()
        .cloned()
        .expect("foreign is non-empty past the present.is_empty() guard");
    if from.file_name().is_some_and(|n| n == "bun.lockb") {
        bail!(
            "bun.lockb (binary format) is not supported — run `bun install \
             --save-text-lockfile` to generate a bun.lock text file first, then \
             rerun `nub pm use {target}`."
        );
    }
    // pnpm ↔ nub is a filename change over identical bytes: rename, never
    // parse/rewrite (byte fidelity is the real-pnpm acceptance story). The
    // rename consumes `from`, so only the OTHER foreign files stay removable.
    if matches!((from_pm, target), ("pnpm", "nub") | ("nub", "pnpm")) {
        let remove = remove.into_iter().filter(|p| *p != from).collect();
        return Ok(AlignPlan::Rename { from, remove });
    }
    let from_kind = source_kind(&from);
    Ok(AlignPlan::Convert {
        from,
        from_kind,
        remove,
    })
}

/// The name of the first dependency in `graph` declared with the
/// `workspace:` protocol (`workspace:*`, `workspace:^`, …), if any. yarn v1
/// cannot express this protocol, so a `use yarn` conversion of a graph that
/// carries it must refuse rather than write a lockfile yarn rejects. The
/// `specifier` field is populated by the pnpm-v9 and bun readers (the
/// formats that actually use the protocol); npm/yarn lockfiles never carry
/// it, so this is `None` for them by construction.
fn workspace_protocol_consumer(graph: &aube_lockfile::LockfileGraph) -> Option<String> {
    graph
        .importers
        .values()
        .flatten()
        .find(|dep| {
            dep.specifier
                .as_deref()
                .is_some_and(|s| s.starts_with("workspace:"))
        })
        .map(|dep| format!("{}@{}", dep.name, dep.specifier.as_deref().unwrap_or("")))
}

/// The first package in `graph` that is a directory inside a git repository,
/// as `name@<repo>#<commit>&path:/dir`. Only pnpm and Nub install one from a
/// lockfile: npm and yarn v1 install the repository's root in its place, and
/// bun finds no such commit.
fn git_directory_package(graph: &aube_lockfile::LockfileGraph) -> Option<String> {
    graph
        .packages
        .values()
        .find_map(|pkg| match &pkg.local_source {
            Some(source @ aube_lockfile::LocalSource::Git(git)) if git.subpath.is_some() => {
                Some(format!("{}@{}", pkg.name, source.specifier()))
            }
            _ => None,
        })
}

/// Pure pre-write refusal: reject a `use <target>` whose planned action
/// would convert a source lockfile into a target format that cannot
/// faithfully represent it. Called BEFORE the manifest is touched (the
/// spec's "refuse before writing" contract — a half-switch that pins yarn
/// in package.json but writes no lockfile is exactly what we avoid).
///
/// Two cases need it. `use yarn` over a graph that uses the `workspace:`
/// protocol: yarn v1 has no `workspace:` support and hard-rejects a lockfile
/// that needs it ("Couldn't find any versions for <pkg> that matches
/// workspace:*"), where Berry, npm, pnpm, and bun all round-trip the protocol.
/// And npm, yarn or bun over a graph with a [`git_directory_package`].
/// Parsing the source here is one cheap read-and-parse that only runs for a
/// converting `use`; every other plan is a no-op.
pub(crate) fn refuse_unconvertible(root: &Path, target: &str, plan: &AlignPlan) -> Result<()> {
    if matches!(target, "pnpm" | "nub") {
        return Ok(());
    }
    let AlignPlan::Convert {
        from, from_kind, ..
    } = plan
    else {
        return Ok(());
    };
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json"))
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("reading package.json for the lockfile conversion preflight")?;
    let graph = parse_source_graph(from, *from_kind, &manifest)?;
    if let Some(pkg) = git_directory_package(&graph) {
        bail!(
            "{target} can't install a directory inside a git repository from its \
             lockfile, and this project depends on one (`{pkg}`). Depend on a \
             published version of it before `nub pm use {target}`, or pick another \
             manager: nub pm use pnpm | nub."
        );
    }
    // Only pnpm/bun lockfiles carry `workspace:` specifiers, but every source
    // kind is checked: it is cheap, and the importer scan is authoritative.
    if target == "yarn"
        && let Some(pkg) = workspace_protocol_consumer(&graph)
    {
        bail!(
            "yarn v1 does not support the `workspace:` protocol, but this project \
             uses it (e.g. `{pkg}`). Converting to a yarn.lock would produce a \
             lockfile yarn rejects (\"Couldn't find any versions … that matches \
             workspace:*\"). Replace the `workspace:` specifiers with a version \
             range or `*` in the consuming package.json files before \
             `nub pm use yarn`, or pick another manager: nub pm use pnpm | npm | bun."
        );
    }
    Ok(())
}

/// The [`LockfileKind`] of a conversion source file (content-refined for
/// yarn.lock, mirroring the engine's `refine_yarn_kind`).
fn source_kind(path: &Path) -> LockfileKind {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(NUB_LOCKFILE) | Some(NUB_LEGACY_LOCKFILE) => LockfileKind::Aube,
        Some("pnpm-lock.yaml") => LockfileKind::Pnpm,
        Some("bun.lock") => LockfileKind::Bun,
        Some("npm-shrinkwrap.json") => LockfileKind::NpmShrinkwrap,
        Some("package-lock.json") => LockfileKind::Npm,
        Some("yarn.lock") if aube_lockfile::yarn::is_berry_path(path) => LockfileKind::YarnBerry,
        Some("yarn.lock") => LockfileKind::Yarn,
        other => unreachable!("not a planned lockfile source: {other:?}"),
    }
}

/// The target's write format. `yarn` maps to *classic* (v1) yarn.lock — the
/// proven, frozen-accepted writer ([`plan_alignment`] only ever converts *to*
/// classic; an existing berry yarn.lock is the Keep-conflict refusal). `nub`
/// maps to the engine's canonical-lockfile slot, whose filename the brand
/// preflight registers as [`NUB_LOCKFILE`] (pnpm-v9 bytes either way).
fn target_kind(target: &str) -> LockfileKind {
    match target {
        "npm" => LockfileKind::Npm,
        "pnpm" => LockfileKind::Pnpm,
        "bun" => LockfileKind::Bun,
        "nub" => LockfileKind::Aube,
        // `use yarn` pins and writes *classic* (v1) yarn.lock — the proven,
        // frozen-accepted writer. Conversion never targets berry.
        "yarn" => LockfileKind::Yarn,
        other => unreachable!("conversion targets are npm/pnpm/bun/nub/yarn, got {other}"),
    }
}

/// Parse a source lockfile into its resolution graph, dispatching by kind.
/// Errors are brand-rewritten and tagged with the file being parsed — shared
/// by the conversion preflight ([`refuse_unconvertible`]) and the conversion
/// itself ([`convert_lockfile`]).
fn parse_source_graph(
    from: &Path,
    from_kind: LockfileKind,
    manifest: &aube_manifest::PackageJson,
) -> Result<aube_lockfile::LockfileGraph> {
    match from_kind {
        LockfileKind::Pnpm | LockfileKind::Aube => aube_lockfile::pnpm::parse(from),
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
            aube_lockfile::npm::parse(from, manifest)
        }
        LockfileKind::Yarn | LockfileKind::YarnBerry => aube_lockfile::yarn::parse(from, manifest),
        LockfileKind::Bun => aube_lockfile::bun::parse(from),
    }
    .map_err(|e| anyhow::anyhow!("{}", super::present::rewrite(&e.to_string())))
    .with_context(|| format!("parsing {}", from.display()))
}

/// Execute a [`AlignPlan::Convert`]: parse the source lockfile's graph and
/// write it in the target's format through the engine's gated writers.
/// Returns the path written. The caller removes the source file(s) only
/// after this succeeds — a failed conversion must leave the project intact.
///
/// The brand preflight must already be registered ([`super::engine_session`]
/// or [`super::engine_brand_preflight`]): the write path reads workspace
/// config transitively (branch-lockfile naming), and the toggled getters
/// freeze on first read.
pub(crate) fn convert_lockfile(
    root: &Path,
    from: &Path,
    from_kind: LockfileKind,
    target: &str,
) -> Result<PathBuf> {
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json"))
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("reading package.json for the lockfile conversion")?;
    let mut graph = parse_source_graph(from, from_kind, &manifest)?;
    super::backfill_imported_graph(&mut graph, from_kind, root)?;
    let to_kind = target_kind(target);
    // A pnpm-format lockfile is read back as already peer-resolved, so an npm,
    // yarn or bun source (no peer contexts recorded) gets the pass `nub import`
    // runs; without it the written snapshots lack peer suffixes and the edges
    // of resolved optional peers.
    let graph = if matches!(to_kind, LockfileKind::Pnpm | LockfileKind::Aube) {
        aube_resolver::peer_pass_for_import(graph, from_kind, root)
            .map_err(|e| anyhow::anyhow!("{}", super::present::rewrite(&e.to_string())))
            .context("resolving peers for the lockfile conversion")?
    } else {
        graph
    };
    let written = aube_lockfile::write_lockfile_as(root, &graph, &manifest, to_kind)
        .map_err(|e| anyhow::anyhow!("{}", super::present::rewrite(&e.to_string())))
        .with_context(|| format!("writing {}", lockfile_name(target)))?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nub-use-align-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
        dir
    }

    #[test]
    fn plan_covers_the_spec_rows_keep_convert_fresh_and_authoritative_removal() {
        // none → Fresh.
        assert_eq!(
            plan_alignment(&root("fresh", &[]), "pnpm", false).unwrap(),
            AlignPlan::Fresh
        );

        // already the target's format → Keep, nothing removed.
        let dir = root("keep", &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")]);
        assert_eq!(
            plan_alignment(&dir, "pnpm", false).unwrap(),
            AlignPlan::Keep {
                kept: dir.join("pnpm-lock.yaml"),
                remove: vec![]
            }
        );

        // single other format → Convert + the source removed.
        let dir = root("conv", &[("package-lock.json", "{}")]);
        assert_eq!(
            plan_alignment(&dir, "pnpm", false).unwrap(),
            AlignPlan::Convert {
                from: dir.join("package-lock.json"),
                from_kind: LockfileKind::Npm,
                remove: vec![dir.join("package-lock.json")]
            }
        );

        // multiple with the target's present → target authoritative, others
        // removed (no conversion).
        let dir = root(
            "multi-keep",
            &[
                ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
                ("package-lock.json", "{}"),
                ("yarn.lock", "# yarn lockfile v1\n"),
            ],
        );
        match plan_alignment(&dir, "pnpm", false).unwrap() {
            AlignPlan::Keep { kept, mut remove } => {
                assert_eq!(kept, dir.join("pnpm-lock.yaml"));
                remove.sort();
                assert_eq!(
                    remove,
                    vec![dir.join("package-lock.json"), dir.join("yarn.lock")]
                );
            }
            other => panic!("expected Keep, got {other:?}"),
        }

        // multiple without the target's → refuse naming the files + remedy.
        let dir = root(
            "multi-ambig",
            &[("package-lock.json", "{}"), ("yarn.lock", "# v1\n")],
        );
        let err = plan_alignment(&dir, "pnpm", false).unwrap_err().to_string();
        assert!(
            err.contains("yarn.lock")
                && err.contains("package-lock.json")
                && err.contains("nub pm use pnpm"),
            "the ambiguity refusal must name the files and the remedy, got: {err}"
        );
    }

    #[test]
    fn use_yarn_converts_to_classic_and_berry_keeps_only_a_yarn_lock() {
        // use yarn over a foreign lockfile → Convert to *classic* yarn.lock.
        // The classic writer is proven frozen-accepted by real yarn (the gate
        // that used to refuse this is lifted — see the conformance yarn leg).
        let dir = root(
            "yarn-conv",
            &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")],
        );
        assert!(
            matches!(
                plan_alignment(&dir, "yarn", false).unwrap(),
                AlignPlan::Convert { .. }
            ),
            "converting a foreign lockfile to classic yarn must be allowed"
        );
        assert_eq!(target_kind("yarn"), LockfileKind::Yarn);

        // use yarn with a CLASSIC yarn.lock in place → fine (declaration-only).
        let dir = root("yarn-keep", &[("yarn.lock", "# yarn lockfile v1\n")]);
        assert!(matches!(
            plan_alignment(&dir, "yarn", false).unwrap(),
            AlignPlan::Keep { .. }
        ));

        // use yarn over a BERRY yarn.lock → same filename, incompatible format:
        // a conversion in disguise, refused via the gate.
        let dir = root(
            "yarn-berry",
            &[("yarn.lock", "__metadata:\n  version: 8\n")],
        );
        let err = plan_alignment(&dir, "yarn", false).unwrap_err().to_string();
        assert!(
            err.contains("Yarn 2+") && err.contains("yarn@4"),
            "a Berry yarn.lock under classic `use yarn` must refuse, got: {err}"
        );

        // A Berry target keeps that file, and a v1 one too (Yarn 2+ migrates it
        // on its first install)…
        assert!(matches!(
            plan_alignment(&dir, "yarn", true).unwrap(),
            AlignPlan::Keep { .. }
        ));
        let v1 = root("yarn-berry-v1", &[("yarn.lock", "# yarn lockfile v1\n")]);
        assert!(matches!(
            plan_alignment(&v1, "yarn", true).unwrap(),
            AlignPlan::Keep { .. }
        ));
        // …but nothing converts *to* Berry: a foreign lockfile refuses, naming
        // the file to delete.
        let foreign = root(
            "yarn-berry-conv",
            &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")],
        );
        let err = plan_alignment(&foreign, "yarn", true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Delete pnpm-lock.yaml"),
            "a Berry target over a foreign lockfile must refuse, got: {err}"
        );

        // …while converting AWAY from yarn (a read) is allowed.
        let dir = root("yarn-away", &[("yarn.lock", "# yarn lockfile v1\n")]);
        assert!(matches!(
            plan_alignment(&dir, "pnpm", false).unwrap(),
            AlignPlan::Convert {
                from_kind: LockfileKind::Yarn,
                ..
            }
        ));
    }

    #[test]
    fn binary_bun_lockb_is_named_as_unconvertible_but_kept_under_use_bun() {
        // The engine reads only the text bun.lock; a binary-only project can't
        // be a conversion source.
        let dir = root("lockb", &[("bun.lockb", "\0\0binary")]);
        let err = plan_alignment(&dir, "pnpm", false).unwrap_err().to_string();
        assert!(
            err.contains("bun.lockb") && err.contains("--save-text-lockfile"),
            "the binary-lockfile refusal must carry the bun remedy, got: {err}"
        );
        // …but `use bun` keeps it: it IS bun's artifact.
        assert!(matches!(
            plan_alignment(&dir, "bun", false).unwrap(),
            AlignPlan::Keep { .. }
        ));
    }

    #[test]
    fn pnpm_nub_pair_renames_byte_identically_in_both_directions() {
        // pnpm → nub: a rename — the source is consumed, nothing to remove.
        // (pnpm + a second foreign family stays the spec's ambiguity error,
        // covered below: the rename shortcut never widens the multi-lockfile
        // rules.)
        let dir = root("to-nub", &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")]);
        assert_eq!(
            plan_alignment(&dir, "nub", false).unwrap(),
            AlignPlan::Rename {
                from: dir.join("pnpm-lock.yaml"),
                remove: vec![]
            }
        );

        // nub → pnpm: the reverse rename.
        let dir = root("to-pnpm", &[(NUB_LOCKFILE, "lockfileVersion: '9.0'\n")]);
        assert_eq!(
            plan_alignment(&dir, "pnpm", false).unwrap(),
            AlignPlan::Rename {
                from: dir.join(NUB_LOCKFILE),
                remove: vec![]
            }
        );

        // nub.lock under `use nub` is already nub's artifact: kept.
        let dir = root("keep-nub", &[(NUB_LOCKFILE, "lockfileVersion: '9.0'\n")]);
        assert!(matches!(
            plan_alignment(&dir, "nub", false).unwrap(),
            AlignPlan::Keep { .. }
        ));

        // nub.lock → npm is a real format change: converted, not renamed.
        let dir = root("nub-to-npm", &[(NUB_LOCKFILE, "lockfileVersion: '9.0'\n")]);
        assert!(matches!(
            plan_alignment(&dir, "npm", false).unwrap(),
            AlignPlan::Convert {
                from_kind: LockfileKind::Aube,
                ..
            }
        ));

        // nub.lock + a foreign family with neither being the target:
        // ambiguity, loud, naming both files.
        let dir = root(
            "nub-ambig",
            &[
                (NUB_LOCKFILE, "lockfileVersion: '9.0'\n"),
                ("package-lock.json", "{}"),
            ],
        );
        let err = plan_alignment(&dir, "bun", false).unwrap_err().to_string();
        assert!(
            err.contains(NUB_LOCKFILE) && err.contains("package-lock.json"),
            "ambiguity must name nub.lock and package-lock.json, got: {err}"
        );
    }

    #[test]
    fn convert_lockfile_carries_resolution_state_into_the_target_format() {
        // No network: a real (in-sync) npm v3 lockfile parses into the graph
        // and writes back as pnpm format — version + integrity preserved,
        // never delete-and-regenerate. (End-to-end, real pnpm accepts these
        // conversions with --frozen-lockfile — the conformance harness and
        // the ignored network e2e cover that; this pins the library seam.)
        let dir = root(
            "convert",
            &[
                (
                    "package.json",
                    r#"{"name":"app","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}"#,
                ),
                (
                    "package-lock.json",
                    r#"{
  "name": "app",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": { "name": "app", "version": "1.0.0", "dependencies": { "is-positive": "3.1.0" } },
    "node_modules/is-positive": {
      "version": "3.1.0",
      "resolved": "https://registry.npmjs.org/is-positive/-/is-positive-3.1.0.tgz",
      "integrity": "sha512-8ND1j3y9/HP94TOvGzr69/FgbkX2ruOldhLEsTWwcJVfo4oRjwemJmJxt7RJkKYH8tz7vYBP9JcKQY8CLuJ90Q==",
      "engines": { "node": ">=0.10.0" }
    }
  }
}
"#,
                ),
            ],
        );
        let written = convert_lockfile(
            &dir,
            &dir.join("package-lock.json"),
            LockfileKind::Npm,
            "pnpm",
        )
        .unwrap();
        assert_eq!(written, dir.join("pnpm-lock.yaml"));
        let body = std::fs::read_to_string(&written).unwrap();
        assert!(
            body.contains("is-positive@3.1.0") || body.contains("is-positive: 3.1.0"),
            "the resolved version must survive the conversion:\n{body}"
        );
        assert!(
            body.contains("sha512-8ND1j3y9"),
            "the integrity must survive the conversion:\n{body}"
        );
    }

    #[test]
    fn converting_a_bun_lockfile_to_pnpm_resolves_its_peers() {
        // bun.lock records no peer contexts or peer edges, so the pnpm
        // snapshot must come from the same peer pass `nub import` runs: the
        // optional peer the root provides is suffixed and linked.
        let sri = format!("sha512-{}==", "A".repeat(86));
        let dir = root(
            "convert-bun-peers",
            &[
                (
                    "package.json",
                    r#"{"name":"app","version":"1.0.0","dependencies":{"consumer":"1.0.0","provider":"1.0.0"}}"#,
                ),
                (
                    "bun.lock",
                    &format!(
                        r#"{{
  "lockfileVersion": 1,
  "workspaces": {{
    "": {{ "name": "app", "dependencies": {{ "consumer": "1.0.0", "provider": "1.0.0" }} }}
  }},
  "packages": {{
    "consumer": ["consumer@1.0.0", "", {{ "peerDependencies": {{ "provider": "^1.0.0" }}, "optionalPeers": ["provider"] }}, "{sri}"],
    "provider": ["provider@1.0.0", "", {{}}, "{sri}"]
  }}
}}
"#
                    ),
                ),
            ],
        );
        let written =
            convert_lockfile(&dir, &dir.join("bun.lock"), LockfileKind::Bun, "pnpm").unwrap();
        let graph = aube_lockfile::pnpm::parse(&written).unwrap();
        let consumer = &graph.packages["consumer@1.0.0(provider@1.0.0)"];
        assert_eq!(
            consumer.dependencies.get("provider").map(String::as_str),
            Some("1.0.0"),
            "the converted snapshot must link the resolved optional peer: {:?}",
            graph.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn use_yarn_refuses_a_workspace_protocol_graph_before_touching_the_manifest() {
        // A pnpm workspace where one member depends on another via
        // `workspace:*`. yarn v1 cannot express the protocol, so the
        // converting `use yarn` must refuse in the pure preflight — no
        // yarn.lock, manifest untouched.
        let dir = root("ws-proto", &[]);
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"app","version":"1.0.0","private":true}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  packages/a:\n    dependencies:\n      b:\n        specifier: workspace:*\n        version: link:../b\n\n  packages/b: {}\n",
        )
        .unwrap();

        let plan = plan_alignment(&dir, "yarn", false).unwrap();
        assert!(matches!(plan, AlignPlan::Convert { .. }));
        let err = refuse_unconvertible(&dir, "yarn", &plan)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("workspace:") && err.contains("b@workspace:*"),
            "the refusal must name the protocol and the offending dep, got: {err}"
        );

        // A non-yarn target converts the same graph fine (pnpm round-trips
        // the protocol): no refusal.
        assert!(refuse_unconvertible(&dir, "pnpm", &plan).is_ok());
    }

    #[test]
    fn use_refuses_a_git_directory_the_target_cannot_install() {
        let url = "git+https://git.example.com/mono.git#4ff48cec099f0514c3e9bbca18706c9c21122bfb";
        let dir = root(
            "git-directory",
            &[
                (
                    "package.json",
                    r#"{"name":"app","version":"1.0.0","private":true}"#,
                ),
                (
                    "pnpm-lock.yaml",
                    &format!(
                        "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      \
                         host:\n        specifier: ^1.0.0\n        version: 1.0.0\n\npackages:\n\n  \
                         host@1.0.0:\n    resolution: {{integrity: sha512-host}}\n\n  \
                         ui@{url}&path:/packages/ui:\n    resolution: {{commit: \
                         4ff48cec099f0514c3e9bbca18706c9c21122bfb, path: /packages/ui, repo: \
                         https://git.example.com/mono.git, type: git}}\n    version: 1.0.0\n\n\
                         snapshots:\n\n  host@1.0.0:\n    dependencies:\n      ui: \
                         {url}&path:/packages/ui\n\n  ui@{url}&path:/packages/ui: {{}}\n"
                    ),
                ),
            ],
        );
        let plan = plan_alignment(&dir, "npm", false).unwrap();
        for target in ["npm", "yarn", "bun"] {
            let err = refuse_unconvertible(&dir, target, &plan)
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(target) && err.contains("&path:/packages/ui`"),
                "{target}: {err}"
            );
        }
        for target in ["pnpm", "nub"] {
            assert!(refuse_unconvertible(&dir, target, &plan).is_ok());
        }
    }

    #[test]
    fn shrinkwrap_outranks_package_lock_as_the_npm_conversion_source() {
        // Both npm artifacts present: shrinkwrap is the source npm itself
        // honors first; both are removed after the migration.
        let dir = root(
            "shrinkwrap",
            &[("npm-shrinkwrap.json", "{}"), ("package-lock.json", "{}")],
        );
        match plan_alignment(&dir, "pnpm", false).unwrap() {
            AlignPlan::Convert {
                from,
                from_kind,
                mut remove,
            } => {
                assert_eq!(from, dir.join("npm-shrinkwrap.json"));
                assert_eq!(from_kind, LockfileKind::NpmShrinkwrap);
                remove.sort();
                assert_eq!(
                    remove,
                    vec![
                        dir.join("npm-shrinkwrap.json"),
                        dir.join("package-lock.json")
                    ]
                );
            }
            other => panic!("expected Convert, got {other:?}"),
        }
    }
}
