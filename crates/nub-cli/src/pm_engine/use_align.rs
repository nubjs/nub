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
//! the writer proven against real yarn. A Berry yarn.lock under a classic pin, or
//! another manager's lockfile under a Berry pin, is refused before any write — a
//! pin-only half-switch would leave the declaration and the artifacts disagreeing.
//! So is a switch to npm, yarn v1 or bun of a graph with a directory inside a git
//! repository, which none of them can install, and one to npm or yarn v1 of
//! [a project they can't read](refuse_unreadable_project). Only pnpm can take over a
//! project that [gets a package from a registry by its name](refuse_registry_names).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use aube_lockfile::{LockfileGraph, LockfileKind};
use aube_manifest::catalogs::catalog_range;
use aube_util::NamedRegistries;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use aube_util::url::is_same_registry;

use super::present::carry;
use super::switch_patches::SwitchPatches;
use super::yarn_patches::YarnPatches;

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

/// What a switch can write, as it was before. The declaration comes first there, because
/// the lockfile is converted by the rules of the new package manager, so a conversion that
/// fails has to take it back.
pub(crate) struct FilesBefore(Vec<(PathBuf, Option<Vec<u8>>)>);

impl FilesBefore {
    pub(crate) fn read(root: &Path) -> Self {
        let mut before = Self(Vec::new());
        for name in [
            "package.json",
            "pnpm-workspace.yaml",
            ".yarnrc.yml",
            ".npmrc",
        ] {
            before.add(root.join(name));
        }
        before.add_lockfiles(root);
        before
    }

    fn add_lockfiles(&mut self, dir: &Path) {
        for (name, _) in LOCKFILES {
            self.add(dir.join(name));
        }
    }

    pub(super) fn add(&mut self, path: PathBuf) {
        let content = std::fs::read(&path).ok();
        self.0.push((path, content));
    }

    /// Whether anything had changed.
    pub(crate) fn put_back(self) -> Result<bool> {
        let mut changed = false;
        for (path, before) in self.0 {
            if std::fs::read(&path).ok() == before {
                continue;
            }
            changed = true;
            match before {
                Some(content) => std::fs::write(&path, content),
                None => std::fs::remove_file(&path),
            }
            .with_context(|| format!("restoring {}", path.display()))?;
        }
        Ok(changed)
    }
}

/// The primary on-disk filename for a target PM — what a conversion writes
/// and what the summary names for the fresh case.
fn lockfile_name(target: &str) -> &'static str {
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
enum AlignPlan {
    /// No lockfile on disk — nothing to align; the next install writes the
    /// target's format (Axiom 4 / the fresh-with-pin row). `remove` is a file
    /// that [locks nothing](locks_nothing).
    Fresh { remove: Vec<PathBuf> },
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
    /// acceptance is preserved exactly. Except where the target would refuse
    /// those bytes ([`adapt_renamed`]).
    Rename { from: PathBuf, remove: Vec<PathBuf> },
}

impl AlignPlan {
    /// The lockfile that goes on as it is, if there is one that can be read.
    fn kept_lockfile(&self, root: &Path) -> Option<LockfileGraph> {
        let (Self::Keep { kept: path, .. } | Self::Rename { from: path, .. }) = self else {
            return None;
        };
        parse_source_graph(path, source_kind(path), &read_manifest(root).ok()?).ok()
    }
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
fn plan_alignment(root: &Path, target: &str, berry: bool) -> Result<AlignPlan> {
    let (mut blank, mut present): (Vec<_>, Vec<_>) = LOCKFILES
        .iter()
        .map(|(file, pm)| (root.join(file), *pm))
        .filter(|(path, _)| path.is_file())
        .partition(|(path, _)| locks_nothing(path));
    // One that locks nothing counts only where there is no other.
    if present.is_empty() {
        present = std::mem::take(&mut blank);
    }
    if present.is_empty() {
        return Ok(AlignPlan::Fresh { remove: vec![] });
    }

    let (target_files, foreign): (Vec<_>, Vec<_>) =
        present.into_iter().partition(|(_, pm)| *pm == target);
    let stale = blank.iter().filter(|(_, pm)| *pm != target);
    let remove: Vec<PathBuf> = foreign
        .iter()
        .chain(stale)
        .map(|(p, _)| p.clone())
        .collect();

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
    if berry
        && let Some((from, _)) = foreign.first()
        && !locks_nothing(from)
    {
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

/// The ranges in the project at `root` and in those it `listed` that `target`, npm or
/// yarn v1, can't read: `workspace:*`, `catalog:` and `npm:^1.0.0`, and for npm `link:`,
/// each with its file and field. Neither fails on one it never looks at. For yarn v1 that
/// is any peer; for npm, a root dependency that names a project, which it links whatever
/// the range says.
fn unreadable_ranges(root: &Path, target: &str, listed: &[PathBuf]) -> Vec<String> {
    let members = listed.iter().filter(|dir| *dir != root);
    let projects: Vec<_> = std::iter::once(root)
        .chain(members.map(PathBuf::as_path))
        .filter_map(|dir| {
            let path = dir.join("package.json");
            let manifest = aube_manifest::PackageJson::from_path(&path).ok()?;
            Some((shown(root, &path), manifest))
        })
        .collect();
    let is_project = |name: &str| {
        let mut names = projects
            .iter()
            .filter_map(|(_, project)| project.name.as_deref());
        names.any(|project| project == name)
    };
    let mut found = Vec::new();
    for (file, manifest) in &projects {
        for (field, ranges) in [
            ("dependencies", &manifest.dependencies),
            ("devDependencies", &manifest.dev_dependencies),
            ("optionalDependencies", &manifest.optional_dependencies),
            ("peerDependencies", &manifest.peer_dependencies),
        ] {
            for (name, range) in ranges {
                let unread = match target {
                    "npm" => file == "package.json" && is_project(name),
                    _ => field == "peerDependencies",
                };
                let is_newer = range.starts_with("workspace:")
                    || aube_util::pkg::is_catalog_spec(range)
                    || matches!(parse_npm_spec(range), Some(NpmSpec::Range(_)))
                    || target == "npm" && range.starts_with("link:");
                if is_newer && !unread {
                    found.push(format!("{file}: {field}.{name} ({range})"));
                }
            }
        }
    }
    found
}

/// What `nub pm use <target>` does to every lockfile of a project. All of it is
/// read and decided before the command writes anything: the pin names another
/// package manager, whose settings no longer say which projects have a lockfile
/// of their own.
pub(crate) struct Alignment {
    plan: AlignPlan,
    /// The projects with a lockfile of their own because the root's doesn't list
    /// them, and what becomes of each one's.
    projects: Vec<(PathBuf, AlignPlan)>,
    /// What a conversion writes: the source lockfile, with those projects' in it.
    source: Option<LockfileGraph>,
    /// Where the packages come from that a pnpm lockfile has under a registry's name.
    registries: NamedRegistries,
    /// The project's own patches.
    patches: Option<SwitchPatches>,
    /// The project leaves npm and its `legacy-peer-deps`.
    left_out_peers: bool,
    /// npm's `package-lock=false` keeps the project without a lockfile.
    package_lock_is_off: bool,
}

/// Whether the package manager that the project at `root` has now takes its lockfile away
/// for npm's `package-lock=false`.
fn package_lock_is_off(root: &Path) -> bool {
    let detected = super::resolve_project_identity(root, super::IdentityStrictness::Lenient);
    super::package_lock_is_off(detected.unwrap_or(None).as_ref(), root)
}

impl Alignment {
    /// The engine's brand preflight must already have run: the lockfiles and the
    /// workspace are read under the package manager the project has now. `before` gets
    /// the lockfiles the projects have.
    pub(crate) fn plan(
        root: &Path,
        target: &str,
        berry: bool,
        before: &mut FilesBefore,
    ) -> Result<Self> {
        let mut named = ByRegistryName::new();
        let mut alignment = Self::read(root, target, berry, before, &mut named)?;
        if target != "pnpm" {
            named.extend(named_by_projects(root)?);
            refuse_registry_names(target, &named)?;
        }
        let mut yarn = None;
        if !berry {
            let from_yarn = alignment.converts_from() == Some(LockfileKind::YarnBerry);
            let locked = alignment.source.as_ref().filter(|_| from_yarn);
            yarn = YarnPatches::plan(root, target, locked, before)?;
        }
        if let Some(mut patches) = SwitchPatches::find(root, yarn)? {
            let mut kept = match alignment.source {
                None => alignment.kept_lockfiles(root),
                Some(_) => None,
            };
            let locked = alignment.source.as_mut().or(kept.as_mut());
            patches.settle(target, locked)?;
            alignment.patches = Some(patches);
        }
        Ok(alignment)
    }

    /// Adds what the lockfiles have from a registry by its name to `named`.
    fn read(
        root: &Path,
        target: &str,
        berry: bool,
        before: &mut FilesBefore,
        named: &mut ByRegistryName,
    ) -> Result<Self> {
        let plan = plan_alignment(root, target, berry)?;
        if !berry {
            refuse_projects_listed_in_turn(root, target)?;
        }
        let context = aube_util::engine_context();
        let mut alignment = Self {
            plan,
            projects: Vec::new(),
            source: None,
            registries: context.named_registries.clone(),
            patches: None,
            left_out_peers: context.legacy_peer_deps && target != "npm",
            package_lock_is_off: package_lock_is_off(root),
        };
        // `target` has peers, so each package keeps the copies that npm's tree gives it.
        aube_util::update_engine_context(|c| c.legacy_peer_deps = false);
        let (from, converts) = match &alignment.plan {
            AlignPlan::Fresh { .. } => return Ok(alignment),
            AlignPlan::Keep { kept: from, .. } | AlignPlan::Rename { from, .. } => (from, false),
            AlignPlan::Convert { from, .. } => (from, true),
        };
        // Only pnpm, and Nub like it, can keep a lockfile per project.
        let per_project = [NUB_LOCKFILE, NUB_LEGACY_LOCKFILE, "pnpm-lock.yaml"];
        let per_project = per_project.iter().any(|name| from.ends_with(name));
        if !converts && !per_project {
            return Ok(alignment);
        }
        let manifest =
            read_manifest(root).context("reading package.json for the lockfile conversion")?;
        let blank = locks_nothing(from);
        let mut graph = match parse_source_graph(from, source_kind(from), &manifest) {
            _ if blank => LockfileGraph {
                importers: [(".".to_string(), Vec::new())].into(),
                ..Default::default()
            },
            Ok(graph) => graph,
            // A lockfile that is kept or renamed goes on as it is, broken or not.
            Err(_) if !converts => return Ok(alignment),
            Err(e) => return Err(e),
        };
        if per_project {
            let missing =
                aube::commands::install::projects_missing_from(root, &graph).map_err(carry)?;
            for dir in missing {
                let plan = plan_alignment(&dir, target, berry)
                    .with_context(|| format!("in {}", shown(root, &dir)))?;
                let own = match &plan {
                    AlignPlan::Fresh { .. } => continue,
                    AlignPlan::Keep { kept: own, .. }
                    | AlignPlan::Rename { from: own, .. }
                    | AlignPlan::Convert { from: own, .. } => own,
                };
                if converts && !locks_nothing(own) {
                    aube::commands::install::fold_project_lockfile(root, &dir, &mut graph)
                        .map_err(carry)?;
                } else if let Ok(manifest) = read_manifest(&dir)
                    && let Ok(own) = parse_source_graph(own, source_kind(own), &manifest)
                {
                    named.extend(named_by_lockfile(root, &own));
                }
                before.add_lockfiles(&dir);
                alignment.projects.push((dir, plan));
            }
        }
        if blank
            && graph.importers.len() == 1
            && let AlignPlan::Convert { remove, .. } = &alignment.plan
        {
            let remove = remove.clone();
            alignment.plan = AlignPlan::Fresh { remove };
            return Ok(alignment);
        }
        named.extend(named_by_lockfile(root, &graph));
        if converts {
            aube::commands::install::prepare_to_convert(root, &mut graph, source_kind(from))
                .map_err(carry)?;
            refuse_unconvertible(root, target, &graph)?;
            // The registries that are left are the ones of a scope, which `target` reads.
            let mut graph = graph.with_registries(|_| None).unwrap_or(graph);
            if !matches!(target, "pnpm" | "nub") {
                graph.link_project_copies();
            }
            alignment.source = Some(graph);
        }
        Ok(alignment)
    }

    /// The lockfile that gets converted, if there is one.
    pub(crate) fn source(&self) -> Option<&LockfileGraph> {
        self.source.as_ref()
    }

    /// Every package that the lockfiles have which go on as they are, if each can be read.
    fn kept_lockfiles(&self, root: &Path) -> Option<LockfileGraph> {
        let mut all = self.plan.kept_lockfile(root)?;
        for (dir, plan) in &self.projects {
            let own = plan.kept_lockfile(dir)?;
            all.packages.extend(own.packages);
            let project = own.importers.into_values().flatten().collect();
            all.importers.insert(shown(root, dir), project);
        }
        Some(all)
    }

    /// The format being converted, if one is.
    pub(crate) fn converts_from(&self) -> Option<LockfileKind> {
        match self.plan {
            AlignPlan::Convert { from_kind, .. } => Some(from_kind),
            _ => None,
        }
    }

    /// Whether the target already has its lockfile here.
    pub(crate) fn keeps(&self) -> bool {
        matches!(self.plan, AlignPlan::Keep { .. })
    }

    /// Whether a lockfile gets what the target reads from the project's config.
    pub(crate) fn records_config(&self) -> bool {
        matches!(
            self.plan,
            AlignPlan::Convert { .. } | AlignPlan::Rename { .. }
        )
    }

    /// Reject `target` in this `version` where it would leave a patch of the project out.
    pub(crate) fn refuse_to_drop_patches(&self, target: &str, version: &str) -> Result<()> {
        let patches = self.patches.as_ref();
        patches.map_or(Ok(()), |it| it.refuse_to_drop(target, version))
    }

    /// Declare the patches as `target` reads them, and print it. This goes before what moves
    /// the settings of `package.json` to where `target` reads them. `true` if they come from
    /// `pnpm-workspace.yaml`, which still has them.
    pub(crate) fn write_patches(&self, root: &Path, target: &str) -> Result<bool> {
        let patches = self.patches.as_ref();
        patches.map_or(Ok(false), |it| it.write(root, target))
    }

    /// Carry it out, and print what happens to each file.
    pub(crate) fn apply(self, root: &Path, target: &str) -> Result<()> {
        let converts = self.converts_from().is_some();
        let records_config = self.records_config();
        let adapts = Adapts {
            root,
            target,
            registries: &self.registries,
            patches: self.patches.as_ref(),
        };
        align(root, self.plan, self.source, &adapts)?;
        for (dir, plan) in self.projects {
            match plan {
                // Its lockfile is part of the root's now.
                AlignPlan::Convert { remove, .. } | AlignPlan::Keep { remove, .. } if converts => {
                    remove_files(root, &remove, "migrated")?;
                }
                AlignPlan::Rename { .. } => align(&dir, plan, None, &adapts)?,
                // Nub reads and writes each project's in the format it has.
                _ => {}
            }
        }
        if records_config {
            note_members_to_link(root, target)?;
        }
        // Yarn installs no missing peer either.
        if self.left_out_peers && target != "yarn" {
            let instead = match target {
                "pnpm" => "; `autoInstallPeers: false` keeps missing peers out",
                "nub" => "; `auto-install-peers=false` keeps missing peers out",
                _ => ", which installs missing peers",
            };
            println!("  note: npm's legacy-peer-deps has no effect with {target}{instead}");
        }
        if self.package_lock_is_off && !package_lock_is_off(root) {
            let instead = match target {
                "pnpm" => "; `lockfile: false` in pnpm-workspace.yaml keeps the lockfile out",
                "nub" => "; `lockfile=false` keeps the lockfile out",
                _ => "",
            };
            println!("  note: npm's package-lock=false has no effect with {target}{instead}");
        }
        Ok(())
    }
}

/// Say which of the project's own packages the next install links, because a frozen one
/// refuses the lockfile until then. The package manager that the project leaves takes a
/// registry's version although a workspace fits the range, and `target` doesn't.
fn note_members_to_link(root: &Path, target: &str) -> Result<()> {
    let (path, kind) = (root.join(lockfile_name(target)), target_kind(target));
    // A lockfile that is renamed goes on as it is, broken or not.
    let Ok(graph) = parse_source_graph(&path, kind, &read_manifest(root)?) else {
        return Ok(());
    };
    let members = aube::commands::install::members_to_link(root, &graph, kind).map_err(carry)?;
    let dirs: BTreeSet<_> = members.iter().map(|member| member.dir.as_str()).collect();
    if dirs.is_empty() {
        return Ok(());
    }
    const SHOWN: usize = 5;
    let mut list = Vec::from_iter(dirs.iter().copied().take(SHOWN)).join(", ");
    if dirs.len() > SHOWN {
        list.push_str(&format!(" and {} more", dirs.len() - SHOWN));
    }
    println!(
        "  note: run `nub install` before `nub ci`, to link {list} instead of a version from \
         the registry"
    );
    Ok(())
}

/// What a lockfile that is renamed for `target` is adapted to.
struct Adapts<'a> {
    root: &'a Path,
    target: &'a str,
    registries: &'a NamedRegistries,
    patches: Option<&'a SwitchPatches>,
}

/// Carry out `plan` for the lockfiles in `dir`, a project of the root.
fn align(
    dir: &Path,
    plan: AlignPlan,
    source: Option<LockfileGraph>,
    adapts: &Adapts,
) -> Result<()> {
    let Adapts { root, target, .. } = *adapts;
    let name = lockfile_name(target);
    let rename = |from: &Path, to_another_manager: bool| -> Result<()> {
        let to = dir.join(name);
        std::fs::rename(from, &to)
            .with_context(|| format!("renaming {} to {name}", from.display()))?;
        let changed = if to_another_manager {
            adapt_renamed(dir, adapts)?
        } else {
            Vec::new()
        };
        let how = if changed.is_empty() {
            "bytes unchanged".to_string()
        } else {
            format!("with the {} {target} reads", changed.join(" and "))
        };
        let (to, from) = (shown(root, &to), shown(dir, from));
        println!("  {to}: renamed from {from} ({how})");
        Ok(())
    };
    match plan {
        AlignPlan::Fresh { remove } => {
            println!("  no lockfile — the next install writes {name}");
            remove_files(root, &remove, "it locks no dependencies")?;
        }
        AlignPlan::Keep { kept, remove } => {
            let mut authoritative = shown(root, &kept);
            // `use nub` leaves the project on the current name.
            if kept.ends_with(NUB_LEGACY_LOCKFILE) {
                rename(&kept, false)?;
                authoritative = name.to_string();
            } else {
                println!("  {authoritative}: kept (already {target}'s format)");
            }
            let why = format!("stale — {authoritative} is authoritative");
            remove_files(root, &remove, &why)?;
        }
        AlignPlan::Rename { from, remove } => {
            rename(&from, true)?;
            remove_files(root, &remove, "migrated")?;
        }
        AlignPlan::Convert {
            from,
            from_kind,
            remove,
        } => {
            let graph = source.context("a conversion without its source lockfile")?;
            let written = write_converted(root, graph, from_kind, target)?;
            println!(
                "  {}: written (converted from {})",
                shown(root, &written),
                shown(root, &from)
            );
            // Only after the write succeeded: migrated, not abandoned. A leftover
            // would recreate the ambiguity.
            remove_files(root, &remove, "migrated")?;
        }
    }
    Ok(())
}

/// Write the lockfile renamed for the target in `dir`, a project of the root, anew where
/// the target would refuse its bytes, and return what is different. pnpm 11+ doesn't read
/// `resolutions`, and has no nested overrides. And a `nub.lock` keys an alias by the
/// name it is installed under, which pnpm would look up in the registry. A project of
/// Nub's own can't name one of the registries, so its lockfile needs the addresses.
/// Only pnpm goes by the directory that a project is published from, and by the pnpm that
/// its lockfile pins. A patch that the switch leaves out can't stay in the lockfile. And
/// pnpm 9 makes the checksums in another way than pnpm 10 and later, and Nub.
fn adapt_renamed(dir: &Path, adapts: &Adapts) -> Result<Vec<&'static str>> {
    let Adapts { root, target, .. } = *adapts;
    let (path, kind) = (dir.join(lockfile_name(target)), target_kind(target));
    let manifest = read_manifest(dir)?;
    // A lockfile that is renamed goes on as it is, broken or not.
    let Ok(mut graph) = parse_source_graph(&path, kind, &manifest) else {
        return Ok(Vec::new());
    };
    let mut changed = Vec::new();
    let is_named = |it: &aube_lockfile::LockedPackage| it.named_registry().is_some();
    if target == "nub" && graph.packages.values().any(is_named) {
        graph.read_registries(adapts.registries);
        changed.push("addresses");
    }
    if (adapts.patches).is_some_and(|patches| patches.leave_unused_out_of(&mut graph)) {
        changed.push("patches");
    }
    if aube::commands::install::adapt_checksums(&mut graph, root).map_err(carry)? {
        changed.push("checksums");
    }
    let recorded = (graph.overrides.clone(), graph.importers.clone());
    aube::commands::install::record_overrides(&mut graph, kind, root, dir).map_err(carry)?;
    if graph.overrides != recorded.0 {
        changed.push("overrides");
    } else if graph.importers != recorded.1 {
        changed.push("ranges");
    }
    if aube::commands::install::adapt_projects(&mut graph, kind, root, dir).map_err(carry)? {
        changed.push("project settings");
    }
    let text = std::fs::read_to_string(&path)?;
    let mut fields = text.lines().map(str::trim_start);
    if target == "pnpm" && fields.any(|line| line.starts_with("aliasOf: ")) {
        changed.push("aliases");
    }
    // Any rewrite drops it. With nothing else to change, the rest keeps its bytes.
    let (pinned_pnpm, lockfile) = aube_lockfile::pnpm::split_env_document(&text);
    if target == "nub" && pinned_pnpm.is_some() && changed.is_empty() {
        std::fs::write(&path, lockfile)
            .with_context(|| format!("writing {}", shown(root, &path)))?;
        return Ok(vec!["contents"]);
    }
    if !changed.is_empty() {
        aube_lockfile::rewrite_lockfile_as(dir, &graph, &manifest, kind)
            .map_err(carry)
            .with_context(|| format!("writing {}", shown(root, &path)))?;
    }
    Ok(changed)
}

pub(super) fn read_manifest(dir: &Path) -> Result<aube_manifest::PackageJson> {
    aube_manifest::PackageJson::from_path(&dir.join("package.json")).map_err(carry)
}

fn remove_files(root: &Path, paths: &[PathBuf], why: &str) -> Result<()> {
    for path in paths {
        std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
        println!("  {}: removed ({why})", shown(root, path));
    }
    Ok(())
}

pub(crate) fn shown(root: &Path, path: &Path) -> String {
    let path = path.strip_prefix(root).unwrap_or(path);
    path.to_string_lossy().replace('\\', "/")
}

/// The first package in `graph` that is a directory inside a git repository,
/// as `name@<repo>#<commit>&path:/dir`. Only pnpm and Nub install one from a
/// lockfile: npm and yarn v1 install the repository's root in its place, and
/// bun finds no such commit.
fn git_directory_package(graph: &LockfileGraph) -> Option<String> {
    graph
        .packages
        .values()
        .find_map(|pkg| match &pkg.local_source {
            Some(source @ aube_lockfile::LocalSource::Git(git)) if git.subpath.is_some() => {
                let specifier = source.pnpm_specifier();
                let specifier = aube_util::url::without_login(&specifier);
                Some(format!("{}@{specifier}", pkg.name))
            }
            _ => None,
        })
}

/// The packages that a project gets from a registry by a name, and that name.
type ByRegistryName = BTreeMap<String, String>;

/// The ones that the projects at `root` ask for themselves, whether or not a lockfile
/// has them.
fn named_by_projects(root: &Path) -> Result<ByRegistryName> {
    let registries = &aube_util::engine_context().named_registries;
    let mut named = ByRegistryName::new();
    if registries.is_empty() {
        return Ok(named);
    }
    let catalogs = aube_manifest::catalogs::discover_catalogs(root).map_err(carry)?;
    let listed = aube_workspace::find_workspace_packages(root).map_err(carry)?;
    let projects = std::iter::once(root).chain(listed.iter().map(PathBuf::as_path));
    for manifest in projects.filter_map(|dir| read_manifest(dir).ok()) {
        let ranges = (manifest.dependencies.iter())
            .chain(&manifest.dev_dependencies)
            .chain(&manifest.optional_dependencies);
        for (name, range) in ranges {
            let range = catalog_range(range, name, &catalogs).unwrap_or(range);
            if let Some(request) = registries.request(range, name) {
                named.insert(name.clone(), request.registry.alias.clone());
            }
        }
    }
    Ok(named)
}

/// The ones in `graph`, a lockfile of the project at `root`: an override or a package can
/// ask for one too. A scope can lead to the same registry, and that isn't by its name.
fn named_by_lockfile(root: &Path, graph: &LockfileGraph) -> ByRegistryName {
    let registries = &aube_util::engine_context().named_registries;
    let config = aube_registry::config::NpmConfig::load(root);
    let needs_name = graph.packages.values().filter_map(|pkg| {
        let registry = registries.get(pkg.named_registry()?)?;
        let configured = config.registry_for(pkg.registry_name());
        (!is_same_registry(&registry.url, configured))
            .then(|| (pkg.name.clone(), registry.alias.clone()))
    });
    let asked = graph.asked_packages(registries).into_iter();
    let asked = asked.map(|it| (it.dependency.to_string(), it.registry.alias.clone()));
    needs_name.chain(asked).collect()
}

/// Reject `target`, any but pnpm, for a project that gets the packages in `named`, before
/// the manifest is touched. It can't read such a range. That goes for Nub in a project of
/// its own too: it could install the lockfile, and would fail at the next change.
fn refuse_registry_names(target: &str, named: &ByRegistryName) -> Result<()> {
    if named.is_empty() {
        return Ok(());
    }
    let named: Vec<String> = (named.iter())
        .map(|(name, registry)| format!("`{name}` from `{registry}`"))
        .collect();
    bail!(
        "only pnpm knows a registry by a name, and this project gets {} that way. \
         Depend on the address of the archive, or on a scope that `.npmrc` sends to \
         that registry, and run `pnpm install`, before `nub pm use {target}`, or stay with \
         pnpm.",
        named.join(", ")
    );
}

/// Reject a conversion for a package manager that can't install `graph`, before the
/// manifest is touched. None can install a package whose registry has no address. npm,
/// yarn and bun can't install a [`git_directory_package`]. No target gets a repository's
/// root for a dependency that asks for a package in it by its workspace name.
fn refuse_unconvertible(root: &Path, target: &str, graph: &LockfileGraph) -> Result<()> {
    aube_resolver::refuse_locked_git_workspace_names(graph, root).map_err(carry)?;
    let registries = &aube_util::engine_context().named_registries;
    if let Some(pkg) = graph.undeclared_packages(registries).next() {
        let error = aube_registry::Error::MissingNamedRegistry {
            package: pkg.registry_name().to_string(),
            alias: pkg.named_registry().unwrap_or_default().to_string(),
        };
        return Err(carry(error));
    }
    if matches!(target, "pnpm" | "nub") {
        return Ok(());
    }
    if let Some(pkg) = git_directory_package(graph) {
        bail!(
            "{target} can't install a directory inside a git repository from its \
             lockfile, and this project depends on one (`{pkg}`). Depend on a \
             published version of it before `nub pm use {target}`, or pick another \
             manager: nub pm use pnpm | nub."
        );
    }
    Ok(())
}

/// Reject a switch that would leave projects of the workspace at `root` out: only Yarn 2
/// and later take those that [a project of it lists](aube_workspace::packages_matching_in_turn).
fn refuse_projects_listed_in_turn(root: &Path, target: &str) -> Result<()> {
    let listed = aube_workspace::find_workspace_packages(root).map_err(carry)?;
    let patterns = aube_manifest::workspace::workspace_patterns(root).map_err(carry)?;
    let kept = aube_workspace::packages_matching(root, &patterns, Default::default());
    let kept = kept.map_err(carry)?;
    let lost: Vec<_> = listed
        .iter()
        .filter(|dir| !kept.contains(dir))
        .map(|dir| shown(root, dir))
        .collect();
    if !lost.is_empty() {
        bail!(
            "only Yarn 2+ reads `workspaces` in a workspace's own package.json, so {target} would \
             leave these projects out: {}. List them in the root's package.json before \
             `nub pm use {target}`.",
            lost.join(", ")
        );
    }
    Ok(())
}

/// Reject npm or yarn v1 for a project at `root` that it can't install, lockfile or not,
/// before the manifest is touched. Neither knows `workspace:` or `catalog:`, nor `npm:`
/// without a package's name: npm fails, and yarn v1 installs only as long as nothing has
/// to be resolved. And yarn v1 [has its own idea](refuse_for_yarn_1) of a workspace.
pub(crate) fn refuse_unreadable_project(root: &Path, target: &str) -> Result<()> {
    let manager = match target {
        "npm" => "npm",
        "yarn" => "yarn v1",
        _ => return Ok(()),
    };
    let listed = aube_workspace::find_workspace_packages(root).map_err(carry)?;
    const SHOWN: usize = 20;
    let ranges = unreadable_ranges(root, target, &listed);
    if ranges.is_empty() {
        return match target {
            "yarn" => refuse_for_yarn_1(root, &listed),
            _ => Ok(()),
        };
    }
    let links = if ranges.iter().any(|range| range.contains("(link:")) {
        ", and `link:` with `file:`, which npm links too,"
    } else {
        ""
    };
    let mut list = ranges[..ranges.len().min(SHOWN)].join("\n  ");
    if ranges.len() > SHOWN {
        list.push_str(&format!("\n  and {} more", ranges.len() - SHOWN));
    }
    bail!(
        "{manager} can't read these ranges:\n  {list}\n\
         Replace them with version ranges{links} before `nub pm use {target}`, or pick another \
         manager: nub pm use pnpm | bun | nub."
    )
}

/// Reject yarn v1 for the workspace at `root` with the projects `listed`, where it would
/// install none of them, or others too. It takes a workspace only in a private root, and
/// reads no `!` pattern: what one leaves out it installs without a lockfile entry,
/// `--frozen-lockfile` included.
fn refuse_for_yarn_1(root: &Path, listed: &[PathBuf]) -> Result<()> {
    const OTHERS: &str =
        "before `nub pm use yarn`, or pick another manager: nub pm use npm | pnpm | bun | nub.";
    let patterns = aube_manifest::workspace::workspace_patterns(root).map_err(carry)?;
    if patterns.iter().all(|it| matches!(it.as_str(), "." | "./")) {
        return Ok(());
    }
    let manifest =
        aube_manifest::PackageJson::from_path(&root.join("package.json")).map_err(carry)?;
    if manifest.extra.get("private") != Some(&true.into()) {
        bail!(
            "yarn v1 refuses a workspace whose root is not private. Add \"private\": true to \
             package.json {OTHERS}"
        );
    }
    let read = aube_manifest::workspace::yarn_1_patterns(&patterns);
    let read = aube_workspace::packages_matching(root, &read, Default::default()).map_err(carry)?;
    let more: Vec<_> = read
        .iter()
        .filter(|dir| !listed.contains(dir))
        .map(|dir| shown(root, dir))
        .collect();
    if !more.is_empty() {
        bail!(
            "yarn v1 ignores workspace patterns that start with `!`, so it would install these \
             folders as projects too: {}. List the projects without such a pattern {OTHERS}",
            more.join(", ")
        );
    }
    Ok(())
}

/// Whether `path` is pnpm's lockfile, or Nub's, and has nothing about the project
/// in it: after a first install that failed, pnpm leaves its own document alone
/// there.
pub(super) fn locks_nothing(path: &Path) -> bool {
    [NUB_LOCKFILE, NUB_LEGACY_LOCKFILE, "pnpm-lock.yaml"]
        .iter()
        .any(|name| path.ends_with(name))
        && std::fs::read_to_string(path)
            .is_ok_and(|content| !aube_lockfile::pnpm::has_main_document(&content))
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
/// Errors are brand-rewritten and tagged with the file being parsed.
fn parse_source_graph(
    from: &Path,
    from_kind: LockfileKind,
    manifest: &aube_manifest::PackageJson,
) -> Result<LockfileGraph> {
    match from_kind {
        LockfileKind::Pnpm | LockfileKind::Aube => aube_lockfile::pnpm::parse(from),
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
            aube_lockfile::npm::parse(from, manifest)
        }
        LockfileKind::Yarn | LockfileKind::YarnBerry => aube_lockfile::yarn::parse(from, manifest),
        LockfileKind::Bun => aube_lockfile::bun::parse(from),
    }
    .map_err(carry)
    .with_context(|| format!("parsing {}", from.display()))
}

/// Write `graph`, read from a `from_kind` lockfile, in the target's format through
/// the engine's gated writers, and return the path written. The caller removes the
/// source file(s) only after this succeeds: a failed conversion must leave the
/// project intact.
///
/// The brand preflight must already be registered ([`super::engine_session`]
/// or [`super::engine_brand_preflight`]): the write path reads workspace
/// config transitively (branch-lockfile naming), and the toggled getters
/// freeze on first read.
fn write_converted(
    root: &Path,
    mut graph: LockfileGraph,
    from_kind: LockfileKind,
    target: &str,
) -> Result<PathBuf> {
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json"))
        .map_err(carry)
        .context("reading package.json for the lockfile conversion")?;
    let to_kind = target_kind(target);
    super::backfill_imported_graph(&mut graph, from_kind, to_kind, root, false)?;
    let written = aube_lockfile::write_lockfile_as(root, &graph, &manifest, to_kind)
        .map_err(carry)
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

    fn plan(dir: &Path, target: &str, berry: bool) -> Result<Alignment> {
        Alignment::plan(dir, target, berry, &mut FilesBefore::read(dir))
    }

    #[test]
    fn plan_covers_the_spec_rows_keep_convert_fresh_and_authoritative_removal() {
        // none → Fresh.
        assert_eq!(
            plan_alignment(&root("fresh", &[]), "pnpm", false).unwrap(),
            AlignPlan::Fresh { remove: vec![] }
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
    fn a_renamed_lockfile_keeps_its_bytes_while_the_overrides_are_the_same() {
        // Not the version the override asks for, and not this change's to correct.
        let lockfile = "lockfileVersion: '9.0'\n\noverrides:\n  leaf: 2.0.0\n\nimporters:\n\n  \
                        .:\n    dependencies:\n      leaf:\n        specifier: 2.0.0\n        \
                        version: 1.0.0\n\npackages:\n\n  leaf@1.0.0:\n    resolution: \
                        {integrity: sha512-AAAA}\n\nsnapshots:\n\n  leaf@1.0.0: {}\n\n# end\n";
        let manifest =
            r#"{"name":"app","dependencies":{"leaf":"^1.0.0"},"overrides":{"leaf":"2.0.0"}}"#;
        let files = [("package.json", manifest), ("pnpm-lock.yaml", lockfile)];
        let dir = root("same-overrides", &files);
        for target in ["nub", "pnpm"] {
            let alignment = plan(&dir, target, false).unwrap();
            alignment.apply(&dir, target).unwrap();
            let renamed = std::fs::read_to_string(dir.join(lockfile_name(target))).unwrap();
            assert_eq!(renamed, lockfile, "{target}");
        }
    }

    #[test]
    fn a_renamed_lockfile_has_the_aliases_pnpm_reads() {
        let dir = root("aliases", &[]);
        let project = dir.join("a");
        std::fs::create_dir(&project).unwrap();
        for (dir, more) in [(&dir, r#","workspaces":["a"]"#), (&project, "")] {
            let manifest =
                format!(r#"{{"name":"p","dependencies":{{"two":"npm:one@^1.0.0"}}{more}}}"#);
            std::fs::write(dir.join("package.json"), manifest).unwrap();
            let lockfile = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      \
                            two:\n        specifier: npm:one@^1.0.0\n        version: 1.0.0\n\n\
                            packages:\n\n  two@1.0.0:\n    resolution: {integrity: sha512-AAAA}\n    \
                            aliasOf: one\n\nsnapshots:\n\n  two@1.0.0: {}\n";
            std::fs::write(dir.join(NUB_LOCKFILE), lockfile).unwrap();
        }
        let switch = |target: &str| {
            let alignment = plan(&dir, target, false).unwrap();
            alignment.apply(&dir, target).unwrap();
            [&dir, &project].map(|it| std::fs::read_to_string(it.join(lockfile_name(target))))
        };
        let written = switch("pnpm").map(|it| it.unwrap());
        for text in &written {
            assert!(!text.contains("aliasOf"), "{text}");
            assert!(text.contains("        version: one@1.0.0\n"), "{text}");
            assert_eq!(text.matches("\n  one@1.0.0:").count(), 2, "{text}");
        }
        assert_eq!(switch("nub").map(|it| it.unwrap()), written);
    }

    #[test]
    fn a_project_with_a_lockfile_of_its_own_is_renamed_with_the_root() {
        // The root's lockfile lists the root and `c`, so the one in `c` is a stray.
        let dir = root(
            "per-project",
            &[
                (
                    "package.json",
                    r#"{"name":"app","workspaces":["a","b","c"]}"#,
                ),
                (
                    "pnpm-lock.yaml",
                    "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  c: {}\n",
                ),
            ],
        );
        for (name, manifest) in [
            ("a", r#"{"name":"a","dependencies":{"b":"workspace:*"}}"#),
            ("b", r#"{"name":"b"}"#),
            ("c", r#"{"name":"c"}"#),
        ] {
            std::fs::create_dir(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("package.json"), manifest).unwrap();
        }
        let own = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";
        let links = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      \
                     b:\n        specifier: workspace:*\n        version: link:../b\n";
        std::fs::write(dir.join("a/pnpm-lock.yaml"), links).unwrap();
        std::fs::write(dir.join("c/pnpm-lock.yaml"), own).unwrap();
        for (target, from) in [("nub", "pnpm-lock.yaml"), ("pnpm", NUB_LOCKFILE)] {
            let alignment = plan(&dir, target, false).unwrap();
            alignment.apply(&dir, target).unwrap();
            for project in [&dir, &dir.join("a")] {
                assert!(project.join(lockfile_name(target)).is_file(), "{target}");
                assert!(!project.join(from).exists(), "{target}: {from} is left");
            }
            assert!(dir.join("c/pnpm-lock.yaml").is_file(), "{target}");
        }
    }

    #[test]
    fn a_lockfile_with_nothing_about_the_project_is_neither_kept_nor_converted() {
        let integrity = "sha512-8ND1j3y9/HP94TOvGzr69/FgbkX2ruOldhLEsTWwcJVfo4oRjwemJmJxt7RJkKYH8tz7vYBP9JcKQY8CLuJ90Q==";
        let env = "---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {}\n\n---\n";
        let deps = r#""dependencies":{"one":"1.0.0"}"#;
        let manifest = format!(r#"{{"name":"app","version":"1.0.0",{deps}}}"#);
        let npm = format!(
            r#"{{"name":"app","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{{"":{{"name":"app","version":"1.0.0",{deps}}},"node_modules/one":{{"version":"1.0.0","integrity":"{integrity}"}}}}}}"#
        );
        let switch = |dir: &Path, target: &str, berry: bool| {
            let alignment = plan(dir, target, berry).unwrap();
            alignment.apply(dir, target).unwrap();
            let read = |file: &str| std::fs::read_to_string(dir.join(file)).ok();
            ["pnpm-lock.yaml", "package-lock.json", "yarn.lock"].map(read)
        };

        let alone = [("package.json", &*manifest), ("pnpm-lock.yaml", env)];
        for (target, berry) in [("npm", false), ("yarn", false), ("yarn", true)] {
            let files = switch(&root("blank", &alone), target, berry);
            assert_eq!(files, [None, None, None], "{target} {berry}");
        }

        // Another lockfile is the project's, under either manager.
        let beside = [alone[0], alone[1], ("package-lock.json", &*npm)];
        let files = switch(&root("blank-npm", &beside), "npm", false);
        assert_eq!(files, [None, Some(npm.clone()), None]);
        let [pnpm, left, _] = switch(&root("blank-pnpm", &beside), "pnpm", false);
        let pnpm = pnpm.unwrap();
        assert!(
            pnpm.starts_with(env) && pnpm.contains("one@1.0.0"),
            "{pnpm}"
        );
        assert_eq!(left, None);

        // So are the ones its workspace's projects have.
        let own = format!(
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      one:\n        \
             specifier: 1.0.0\n        version: 1.0.0\n\npackages:\n\n  one@1.0.0:\n    resolution: \
             {{integrity: {integrity}}}\n\nsnapshots:\n\n  one@1.0.0: {{}}\n"
        );
        let workspace = r#"{"name":"root","version":"1.0.0","workspaces":["a"]}"#;
        let dir = root(
            "blank-root",
            &[("package.json", workspace), ("pnpm-lock.yaml", env)],
        );
        std::fs::create_dir(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/package.json"), &manifest).unwrap();
        std::fs::write(dir.join("a/pnpm-lock.yaml"), own).unwrap();
        let refused = plan(&dir, "yarn", true).err().unwrap();
        let refused = format!("{refused:#}");
        assert!(refused.contains("in a: nub can't convert"), "{refused}");
        let [pnpm, npm, _] = switch(&dir, "npm", false);
        let npm = npm.unwrap();
        assert!(
            npm.contains("node_modules/one") && npm.contains(integrity),
            "{npm}"
        );
        assert_eq!(pnpm, None);
        assert!(!dir.join("a/pnpm-lock.yaml").exists());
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
        let alignment = plan(&dir, "pnpm", false).unwrap();
        alignment.apply(&dir, "pnpm").unwrap();
        assert!(!dir.join("package-lock.json").exists());
        let body = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();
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
        let alignment = plan(&dir, "pnpm", false).unwrap();
        alignment.apply(&dir, "pnpm").unwrap();
        let graph = aube_lockfile::pnpm::parse(&dir.join("pnpm-lock.yaml")).unwrap();
        let consumer = &graph.packages["consumer@1.0.0(provider@1.0.0)"];
        assert_eq!(
            consumer.dependencies.get("provider").map(String::as_str),
            Some("1.0.0"),
            "the converted snapshot must link the resolved optional peer: {:?}",
            graph.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_range_the_target_cannot_read_is_refused_before_touching_the_manifest() {
        let files = [(
            "package.json",
            r#"{"workspaces":["packages/*"],"devDependencies":{"b":"workspace:*","c":"catalog:old"}}"#,
        )];
        let dir = root("unreadable-range", &files);
        for (project, manifest) in [
            (
                "a",
                r#"{"name":"a","dependencies":{"b":"workspace:*"},"peerDependencies":{"b":"workspace:^"}}"#,
            ),
            ("b", r#"{"name":"b"}"#),
        ] {
            let project = dir.join("packages").join(project);
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join("package.json"), manifest).unwrap();
        }
        let linked = "package.json: devDependencies.b (workspace:*)";
        let catalog = "package.json: devDependencies.c (catalog:old)";
        let member = "packages/a/package.json: dependencies.b (workspace:*)";
        let peer = "packages/a/package.json: peerDependencies.b (workspace:^)";
        for (target, listed) in [
            ("npm", [catalog, member, peer]),
            ("yarn", [linked, catalog, member]),
        ] {
            let err = refuse_unreadable_project(&dir, target).unwrap_err();
            let listed = format!(":\n  {}\nReplace", listed.join("\n  "));
            assert!(err.to_string().contains(&listed), "{target}: {err}");
        }
        assert!(refuse_unreadable_project(&dir, "bun").is_ok());
    }

    #[test]
    fn yarn_1_is_refused_where_it_reads_another_workspace() {
        for (list, private, expected) in [
            (r#"["packages/*","!packages/b"]"#, true, "too: packages/b."),
            (r#"["packages/*","!**/test/**"]"#, true, ""),
            (r#"["packages/*"]"#, false, r#""private": true"#),
            (r#"["."]"#, false, ""),
        ] {
            let manifest = format!(r#"{{"private":{private},"workspaces":{list}}}"#);
            let dir = root("yarn-1-workspace", &[("package.json", &manifest)]);
            for name in ["packages/a", "packages/b"] {
                std::fs::create_dir_all(dir.join(name)).unwrap();
                std::fs::write(dir.join(name).join("package.json"), "{}").unwrap();
            }
            let told = refuse_unreadable_project(&dir, "yarn").map_err(|err| err.to_string());
            match expected {
                "" => assert_eq!(told, Ok(()), "{list}"),
                _ => assert!(told.unwrap_err().contains(expected), "{list}"),
            }
            assert!(refuse_unreadable_project(&dir, "npm").is_ok(), "{list}");
        }
    }

    #[test]
    fn use_refuses_a_git_directory_the_target_cannot_install() {
        let commit = "4ff48cec099f0514c3e9bbca18706c9c21122bfb";
        let url = format!("git+https://me:token@git.example.com/mono.git#{commit}");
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
                         {commit}, path: /packages/ui, repo: \
                         https://me:token@git.example.com/mono.git, type: git}}\n    \
                         version: 1.0.0\n\n\
                         snapshots:\n\n  host@1.0.0:\n    dependencies:\n      ui: \
                         {url}&path:/packages/ui\n\n  ui@{url}&path:/packages/ui: {{}}\n"
                    ),
                ),
            ],
        );
        let named = format!("https://git.example.com/mono.git#{commit}&path:/packages/ui`");
        for target in ["npm", "yarn", "bun"] {
            let err = plan(&dir, target, false)
                .err()
                .expect("refused")
                .to_string();
            assert!(
                err.starts_with(target) && err.contains(&named),
                "{target}: {err}"
            );
        }
        for target in ["pnpm", "nub"] {
            assert!(plan(&dir, target, false).is_ok());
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
