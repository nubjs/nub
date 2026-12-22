//! PM provisioning: resolve a [`PmPin`] to an on-disk, runnable package manager,
//! reusing nub's existing download + integrity + extract machinery.
//!
//! The store is **version-addressed**, mirroring [`provision_node`]:
//! `<store_root>/pm/<pm>/<version>/` is the install root, and its presence (the
//! `package/` dir with the resolved bin) is the cache-hit signal — a hit is
//! trusted, the same posture as `version_dir_has_node`. This is NOT a
//! content-addressed (by-digest) store; integrity is verified once, at install,
//! BEFORE extraction.
//!
//! [`provision_pm`] returns only the path + version. The caller execs the bin
//! under the *project's* resolved/provisioned Node (`discover_node` /
//! `discover_or_provision_node`) — never the shell's `node` — so a pinned PM never
//! runs against an unpinned runtime.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use super::registry::{self, VersionDist};
use super::resolve::PmPin;
use crate::pm::extract::extract_tgz;
use crate::version_management::download;

/// A provisioned package manager: the runnable bin and the concrete version it
/// resolved to (the spec may have been a range / dist-tag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedPm {
    pub bin: PathBuf,
    pub version: String,
}

/// Join a registry-resolved version onto the PM store dir, asserting the result
/// stays UNDER the store. The STRUCTURAL half of the F0c containment, paired with
/// [`registry::validate_version`]'s char-blocklist: an ABSOLUTE or DRIVE-prefixed
/// version (`C:foo` on Windows) makes `Path::join` DISCARD the base and escape the
/// store, so the bin nub then writes + EXECUTES would land outside `<store>/pm/<pm>/`.
/// This is the exact escape class a char-blocklist is most apt to miss a
/// metacharacter for (the Windows `:` slipped through once). `validate_version`
/// already rejects those at resolution, so in practice this never fires — it is
/// belt-and-suspenders. The two layers are complementary: this catches the
/// base-discarding join (absolute/drive), while the separator/`..` class stays with
/// `validate_version` (`PathBuf::starts_with` is a lexical component-prefix and does
/// NOT normalize `..`, so it is not a traversal guard on its own — but it is
/// component-wise, so a sibling-prefix dir like `…/pm-evil` does not spuriously pass).
fn store_version_dir(pm_store: &Path, version: &str) -> Result<PathBuf> {
    let dir = pm_store.join(version);
    if !dir.starts_with(pm_store) {
        bail!(
            "refusing to use {version:?} as a store path component — it escapes {}",
            pm_store.display()
        );
    }
    Ok(dir)
}

/// Download + verify + extract the pinned package manager into nub's store,
/// returning its runnable bin. Flow mirrors [`provision_node`]:
///   1. split any Corepack `+<algo>.<hex>` pin hash off the pinned version (the
///      suffix gates step 6 on the download path — see [`split_hash_suffix`]),
///   2. an EXACT pin cache-checks `<store_root>/pm/<pm>/<version>/` before any
///      network — the registry only exists to *resolve* a spec or fetch missing
///      bytes, and an exact, already-installed version needs neither (corepack
///      parity: its run path scans `$COREPACK_HOME/v1/<pm>/` first, so a pinned
///      project runs fully offline; the shim hot path needs the same),
///   3. resolve the spec to a concrete version + dist via the registry — and if
///      the registry is unreachable, a RANGE pin falls back to the best cached
///      satisfying version (announced on stderr; a dist-tag has no offline
///      answer and surfaces the fetch error),
///   4. cache-check the resolved version (silent hit), waiting first for any
///      process already installing it (`install_lock`),
///   5. download into a sibling temp dir (cleaned up by the [`WorkGuard`]),
///   6. verify integrity BEFORE extraction (executables landing on disk): the
///      pin's embedded hash when present (the registry-independent trust
///      anchor), then the registry's dist integrity,
///   7. extract the `.tgz` and atomically `rename` into place,
///   8. `Using…` / `Installing…` / `Installed…` on STDERR (see [`install`]).
///
/// `pin.version` must be present — a [`PmPin`] with no version can't be
/// provisioned (the caller resolves the spec from a lockfile / `packageManager`
/// before reaching here). `resolved_from` is preformatted pin provenance (e.g.
/// `packageManager`) appended to the `Installing…` announce, mirroring
/// `provision_node`; `None` where the surrounding output already explains the
/// install (`nub pm use`, the shim's own announce). The returned bin is
/// `<version>/package/<bin_subpath>`.
pub fn provision_pm(
    pin: &PmPin,
    store_root: &Path,
    project_root: &Path,
    resolved_from: Option<&str>,
) -> Result<ProvisionedPm> {
    provision_pm_announced(pin, store_root, project_root, resolved_from, None)
}

/// [`provision_pm`] with an optional `on_resolved` hook fired exactly once with the
/// concrete version the moment it is known — BEFORE any cache-hit early return and
/// BEFORE the `Installing…`/`Installed…` progress, so a caller (the PM shim) can
/// print its own header (`pnpm@9.5.0 (via nub shim)`) ahead of the install readout.
/// Passing `on_resolved` ALSO suppresses provisioning's own `Using <pm> <version>`
/// line: the shim's header conveys the version, so the `Using…` line is redundant
/// there. Direct `nub install`/`nub run` provisioning passes `None` and keeps the
/// `Using…` line unchanged.
pub fn provision_pm_announced(
    pin: &PmPin,
    store_root: &Path,
    project_root: &Path,
    resolved_from: Option<&str>,
    on_resolved: Option<&dyn Fn(&str)>,
) -> Result<ProvisionedPm> {
    let pm = pin.pm;
    let raw = pin
        .version
        .as_deref()
        .with_context(|| format!("no version to provision for {pm}"))?;
    let (spec, pin_hash) = split_hash_suffix(raw);

    let pm_store = store_root.join("pm").join(pm.store_dir());

    // 2. Exact pin + cached install → done, zero network. The bin path comes from
    // the cached package's own manifest (same `name`/`bin` shape as the packument).
    if semver::Version::parse(spec).is_ok() {
        if let Some(bin) = cached_bin(&pm_store, spec) {
            // Warm cache: the concrete version is `spec` itself. Fire the hook so
            // the shim header still prints, then return silently (no `Installing…`).
            if let Some(cb) = on_resolved {
                cb(spec);
            }
            return Ok(ProvisionedPm {
                bin,
                version: spec.to_string(),
            }); // cache hit — silent
        }
    }

    // Registry config from the PROJECT dir — a committed .npmrc (registry= /
    // //host/:_authToken=) must govern where the PM is downloaded from and how.
    // (It was read from the cache-store root before — a dir no project commits
    // anything into — so project mirrors/auth were silently ignored.)
    let cfg = registry::registry_config(project_root);

    // 2b. Dist-tag TTL cache: a tag spec (`latest`) is not exact, so it skipped
    // the cache check above and used to pay a registry round-trip on EVERY
    // invocation — the shim's dynamic default made that a per-`npx`-call cost
    // (#491). A tag resolution recorded within [`TAG_TTL`] whose version is
    // still installed short-circuits to the zero-network path; freshness lags
    // the registry by at most the TTL, the same trade corepack makes.
    let is_tag = is_dist_tag(spec);
    if is_tag
        && let Some((version, age)) = read_tag_resolution(&pm_store, &cfg.base, spec)
        && age <= TAG_TTL
        && let Some(bin) = cached_bin(&pm_store, &version)
    {
        if let Some(cb) = on_resolved {
            cb(&version);
        }
        return Ok(ProvisionedPm { bin, version }); // cache hit — silent
    }

    let dist = match resolve_pm_dist(&cfg, pm, spec) {
        Ok(dist) => {
            if is_tag {
                record_tag_resolution(&pm_store, &cfg.base, spec, &dist.version);
            }
            dist
        }
        // 3. Registry unreachable: a range can still resolve against the cache,
        // and a dist-tag against its last RECORDED resolution (any age — stale
        // beats down). Exact pins were handled above (and an exact spec parses
        // as a *caret* VersionReq, so it must not reach the range match).
        // Announced — a stale-vs-fresh divergence from the online behavior
        // should never be silent.
        Err(err) if semver::Version::parse(spec).is_err() => {
            let fallback = if is_tag {
                read_tag_resolution(&pm_store, &cfg.base, spec)
                    .and_then(|(version, _)| cached_bin(&pm_store, &version).map(|b| (version, b)))
            } else if pm == super::Pm::Yarn {
                // A classic yarn range can be met by a Berry release the online
                // path installed under the Berry store: the newest across both.
                let berry_store = store_root.join("pm").join(super::Pm::YarnBerry.store_dir());
                [
                    best_cached_match(&pm_store, spec),
                    best_cached_match(&berry_store, spec),
                ]
                .into_iter()
                .flatten()
                .max_by_key(|(version, _)| semver::Version::parse(version).ok())
            } else {
                best_cached_match(&pm_store, spec)
            };
            match fallback {
                Some((version, bin)) => {
                    if let Some(cb) = on_resolved {
                        cb(&version);
                    }
                    eprintln!(
                        "nub: registry unreachable; using cached {pm} {version} for \"{spec}\""
                    );
                    return Ok(ProvisionedPm { bin, version });
                }
                None => return Err(err),
            }
        }
        Err(err) => return Err(err),
    };

    // A classic yarn range that resolved to Yarn 2+ provisions that release as
    // Berry: its own package, launcher and store directory.
    if pm == super::Pm::Yarn
        && super::resolve::yarn_range_major(&dist.version).is_some_and(|m| m >= 2)
    {
        let berry = PmPin {
            pm: super::Pm::YarnBerry,
            version: Some(dist.version),
        };
        return provision_pm_announced(
            &berry,
            store_root,
            project_root,
            resolved_from,
            on_resolved,
        );
    }

    // The concrete version is now known (a range/dist-tag resolved). Fire the hook
    // before the cache check / install so the shim header precedes any progress.
    if let Some(cb) = on_resolved {
        cb(&dist.version);
    }

    let final_dir = store_version_dir(&pm_store, &dist.version)?;
    let bin = final_dir.join("package").join(&dist.bin_subpath);
    if bin.is_file() {
        return Ok(ProvisionedPm {
            bin,
            version: dist.version,
        }); // cache hit — silent
    }

    let _turn = crate::install_lock::install_turn(
        &pm_store,
        &dist.version,
        || bin.is_file(),
        || crate::install_lock::say_waiting(&format!("{pm} {}", dist.version)),
    );
    if bin.is_file() {
        return Ok(ProvisionedPm {
            bin,
            version: dist.version,
        }); // installed by the process we waited for
    }

    // A pnpm 11+ pin nub writes carries no hash (pnpm 11 warns on one); its
    // project-pinned digest is the integrity `pnpm-lock.yaml` records instead.
    let lockfile_integrity = (pm == super::Pm::Pnpm && pin_hash.is_none())
        .then(|| {
            // Looked up by the version the project pinned, never by what the
            // registry reports (`resolve_version_authed` refuses a mismatch on
            // an exact request); a range's pick is its own record.
            let pinned = if semver::Version::parse(spec).is_ok() {
                spec
            } else {
                &dist.version
            };
            crate::incumbent::pnpm_lockfile_integrity(
                &super::resolve::pin_target_dir(project_root),
                pinned,
            )
        })
        .flatten()
        .and_then(|sri| registry::parse_sri(&sri));

    install(
        pm,
        &dist,
        &pm_store,
        &final_dir,
        pin_hash,
        lockfile_integrity.as_ref(),
        // Host-match the registry auth to the tarball before attaching it: a
        // packument's `dist.tarball` can name a foreign host, and the bearer
        // token must never leave the registry's own origin (N1b). The packument
        // fetch above already used the full `cfg.auth`.
        registry::auth_for_tarball(&cfg, &dist.tarball),
        resolved_from,
        on_resolved.is_some(),
    )?;
    Ok(ProvisionedPm {
        bin,
        version: dist.version,
    })
}

/// Provision an EXACT, already-resolved version into the store from a tarball the
/// caller has **already downloaded and verified** — the single-download path for
/// `nub pm use` / `nub pm update` (the pin flow that fetched the tarball once to
/// compute the `+sha512.<hex>` pin hash, and feeds those same bytes in here rather
/// than re-downloading them; the double-download this kills was the cold-cache bug,
/// 2026-06-11).
///
/// Same cache posture and store layout as [`provision_pm`], minus the network: the
/// exact version cache-checks `<store_root>/pm/<pm>/<version>/` first and returns a
/// silent hit (a warm `use` re-pin stays zero-cost — the lockfile/declaration
/// writes the caller does afterward are unchanged); a miss extracts+places the
/// supplied `tarball` (already integrity-verified by the caller, so this path does
/// NOT re-verify — see the contract below) into the version-addressed store.
///
/// CONTRACT — the caller MUST, before calling:
///   1. resolve `dist` against the same registry config provisioning would use
///      (`registry_config(project_root)` — the authed/mirror path), and
///   2. download `tarball` from `dist.tarball` and verify it against
///      `dist.integrity` (and, where a pin hash exists, it was computed from these
///      same verified bytes). This function trusts the file; it re-verifies
///      nothing. It exists ONLY to avoid a second download of bytes the caller
///      already has and already verified — every other caller must keep using the
///      network [`provision_pm`] entry, which downloads + verifies itself.
///
/// No `Using…/Installing…/Installed…` block is printed: the caller (`nub pm use`)
/// already announced the fetch with its own `Fetching <pm> <version> (N MB)…` line,
/// so a second announce here would duplicate it. Output stays the caller's.
pub fn provision_pm_from_tarball(
    pm: super::Pm,
    dist: &VersionDist,
    tarball: &Path,
    store_root: &Path,
) -> Result<ProvisionedPm> {
    let pm_store = store_root.join("pm").join(pm.store_dir());
    let final_dir = store_version_dir(&pm_store, &dist.version)?;
    let bin = final_dir.join("package").join(&dist.bin_subpath);

    // Cache hit on the exact resolved version → done, zero work (the warm re-pin
    // case: `use` on a version already in the store extracts nothing).
    if bin.is_file() {
        return Ok(ProvisionedPm {
            bin,
            version: dist.version.clone(),
        });
    }

    place_verified_tarball(pm, dist, &pm_store, &final_dir, tarball)?;
    Ok(ProvisionedPm {
        bin,
        version: dist.version.clone(),
    })
}

/// How long a recorded dist-tag resolution (`latest` → `12.0.1`) is trusted
/// without re-consulting the registry. The trade is freshness-lag vs. a network
/// round-trip on every unpinned shim invocation; 24h matches the cadence other
/// tools accept for the same default (corepack's known-good pin, npm's own
/// update-notifier). Deliberately NOT configurable until real demand exists —
/// every knob is a doc + support surface (AGENTS.md knob discipline).
const TAG_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether `spec` is a dist-tag (`latest`, `next`) — i.e. neither an exact
/// version nor a semver range. Mirrors [`resolve_dist`]'s precedence safely:
/// npm rejects publishing a tag that parses as a version or range, so the three
/// classes are disjoint.
fn is_dist_tag(spec: &str) -> bool {
    semver::Version::parse(spec).is_err() && registry::PmRange::parse(spec).is_none()
}

/// The tag-resolution record: `<pm_store>/.resolved-tags.json`, a flat
/// `{"<registry-base>#<tag>": {"version": "...", "at": <unix-secs>}}` map. Lives
/// INSIDE the per-PM store dir so [`best_cached_match`]'s version-dir scan
/// parse-fails it out, and a registry switch (mirror vs public) misses the other
/// registry's entries by key.
fn tag_cache_file(pm_store: &Path) -> PathBuf {
    pm_store.join(".resolved-tags.json")
}

fn tag_cache_key(registry_base: &str, tag: &str) -> String {
    format!("{}#{tag}", registry_base.trim_end_matches('/'))
}

/// The recorded resolution of `tag` on `registry_base`, as `(version, age)`.
/// Returns `None` for a missing/corrupt record file (never an error — the cache
/// is advisory), and rejects a non-semver `version` value: the string becomes a
/// store path component via [`cached_bin`], and while nub only ever records
/// validated versions, a hand-edited file must not become a path-escape vector.
fn read_tag_resolution(
    pm_store: &Path,
    registry_base: &str,
    tag: &str,
) -> Option<(String, Duration)> {
    let raw = std::fs::read_to_string(tag_cache_file(pm_store)).ok()?;
    let map: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let entry = map.get(tag_cache_key(registry_base, tag))?;
    let version = entry.get("version")?.as_str()?;
    semver::Version::parse(version).ok()?;
    let at = entry.get("at")?.as_u64()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    // A future-dated record (clock skew at write, a hand-edited file) must not
    // read as maximally fresh until wall-clock catches up — treat it as stale.
    // The offline fallback still honors it; only freshness is denied.
    let age = if at > now {
        Duration::MAX
    } else {
        Duration::from_secs(now - at)
    };
    Some((version.to_string(), age))
}

/// Record `tag` → `version` (just resolved online) with the current time,
/// preserving other registries'/tags' entries. Best-effort: a failure to record
/// only costs the next invocation a re-resolve, so errors are swallowed. The
/// write is temp-file + rename so a concurrent reader never sees a torn file
/// (last writer wins, both wrote a fresh resolution).
fn record_tag_resolution(pm_store: &Path, registry_base: &str, tag: &str, version: &str) {
    let file = tag_cache_file(pm_store);
    let mut map = std::fs::read_to_string(&file)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return;
    };
    map.insert(
        tag_cache_key(registry_base, tag),
        serde_json::json!({ "version": version, "at": now.as_secs() }),
    );
    let _ = std::fs::create_dir_all(pm_store);
    let tmp = pm_store.join(format!(".resolved-tags-{}.tmp", crate::rand_suffix()));
    if std::fs::write(&tmp, serde_json::Value::Object(map).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
}

/// The runnable bin of an already-installed `<pm_store>/<version>/`, or `None`
/// when the version isn't cached (or its install is unreadable/incomplete —
/// callers then take the network path, whose installer repairs only that
/// incomplete version entry from verified staging).
fn cached_bin(pm_store: &Path, version: &str) -> Option<PathBuf> {
    let pkg_dir = pm_store.join(version).join("package");
    let raw = std::fs::read_to_string(pkg_dir.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(crate::strip_utf8_bom(&raw)).ok()?;
    let bin = pkg_dir.join(registry::bin_subpath(&manifest)?);
    bin.is_file().then_some(bin)
}

/// True when `version` of `pm` is already extracted and runnable in the store —
/// the exact predicate [`provision_pm_from_tarball`]'s cache-hit arm trusts
/// (`cached_bin` over the same `<store_root>/pm/<pm>/<version>/package` path).
///
/// The warm-exact-re-pin seam: `nub pm use <pm>@<exact>` consults this to decide
/// whether it can skip the network entirely (the pin hash already lives in the
/// manifest; the bytes are only needed when the store is cold). A `false` here
/// means "not present or incomplete" — the caller must then fetch.
pub fn pm_version_cached(pm: super::Pm, version: &str, store_root: &Path) -> bool {
    let pm_store = store_root.join("pm").join(pm.store_dir());
    cached_bin(&pm_store, version).is_some()
}

/// The highest cached version satisfying a range spec, with its bin. Offline
/// counterpart of [`registry::resolve_dist`]'s range arm: same node-semver→Cargo
/// bridge, same highest-match rule, but over the store's version-named dirs
/// instead of the packument. Non-version dirs (`.tmp-…` work dirs) parse-fail
/// out of the scan, and an incomplete version dir is passed over for the next
/// highest runnable one.
fn best_cached_match(pm_store: &Path, spec: &str) -> Option<(String, PathBuf)> {
    let req = registry::PmRange::parse(spec)?;
    let versions = std::fs::read_dir(pm_store).ok()?;
    let (best, bin) = versions
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|name| semver::Version::parse(&name).ok())
        .filter(|v| req.matches(v))
        .filter_map(|v| {
            let bin = cached_bin(pm_store, &v.to_string())?;
            Some((v, bin))
        })
        .max_by(|a, b| a.0.cmp(&b.0))?;
    Some((best.to_string(), bin))
}

/// The download/verify/extract/place body — factored out so [`provision_pm`]'s
/// happy path reads as a flat sequence. Modeled on [`provision_node`]'s skeleton
/// (deliberately re-stated rather than abstracted: two artifact kinds — Node
/// tarballs and PM `.tgz`s — would make a generic `Provisioner` trait pure
/// indirection). `pin_hash` is the pin's `<algo>.<hex>` suffix, when the pin
/// carried one — verified against the downloaded tarball before extraction.
#[allow(clippy::too_many_arguments)] // distinct provisioning inputs; a struct would be pure ceremony
fn install(
    pm: super::Pm,
    dist: &VersionDist,
    pm_store: &Path,
    final_dir: &Path,
    pin_hash: Option<&str>,
    lockfile_integrity: Option<&registry::Integrity>,
    auth: Option<&download::Auth>,
    resolved_from: Option<&str>,
    quiet_using: bool,
) -> Result<()> {
    // Sibling temp dir on the same filesystem → final placement is an atomic
    // rename. The guard cleans it up on every exit path. A failure here is the
    // canonical read-only-store symptom (a CI/container with an unwritable cache):
    // name the dir and the fix so it isn't an opaque ENOENT/EACCES.
    crate::sweep_stale_work_dirs(pm_store);
    let work = pm_store.join(format!(".tmp-{}-{}", dist.version, crate::rand_suffix()));
    std::fs::create_dir_all(&work).with_context(|| {
        format!(
            "cannot create the package-manager store dir {} — its parent is missing or \
             read-only (set XDG_CACHE_HOME to a writable path)",
            work.display()
        )
    })?;
    let _guard = WorkGuard(work.clone());

    let started = Instant::now();
    let tarball = work.join("package.tgz");
    // Same three-line shape as `provision_node`: `Using <pm> <version>` (with
    // pin provenance when known) states what was resolved, the `Installing`
    // announce appears BEFORE the download (so a slow fetch isn't silence), and
    // on a TTY the `Installed` line OVERWRITES the announce — a finished session
    // shows two lines. Non-TTY (CI logs, pipes) keeps all three. `quiet_using`
    // drops the `Using…` line for the PM shim, whose own `<pm>@<version> (via nub
    // shim)` header (printed before this) already states the resolved version.
    if !quiet_using {
        match resolved_from {
            Some(p) => eprintln!("Using {pm} {} (resolved from {p})", dist.version),
            None => eprintln!("Using {pm} {}", dist.version),
        }
    }
    let mut line = download::InstallLine::new("Installing...");
    download::download_to_file_auth(&dist.tarball, &tarball, auth, |_done, total| {
        line.progress(total)
    })
    .with_context(|| format!("downloading {pm} {}", dist.version))?;

    // Verify BEFORE extracting. The pin's embedded hash comes first: it is the
    // registry-INDEPENDENT trust anchor (`nub pm use` computed it from a tarball
    // it verified), so a tampered artifact fails against the committed digest
    // even if the registry's own metadata is complicit. Note this gates the
    // DOWNLOAD path only — an exact pin already in the store returned from the
    // cache scan before any download (a hit is trusted; the version-addressed
    // store posture in the module doc).
    // A Berry pin hash is over the single-file `yarn.js` (Corepack's format), so
    // it is checked on the extracted launcher instead, still before placement.
    let (tarball_pin_hash, launcher_pin_hash) = match pm {
        super::Pm::YarnBerry => (None, pin_hash),
        _ => (pin_hash, None),
    };
    if let Some(suffix) = tarball_pin_hash {
        verify_pin_hash(&tarball, suffix).with_context(|| {
            format!(
                "verifying {pm} {} against the packageManager pin hash",
                dist.version
            )
        })?;
    }
    if let Some(want) = lockfile_integrity {
        registry::verify_integrity(&tarball, want).with_context(|| {
            format!(
                "verifying {pm} {} against the integrity pnpm-lock.yaml records",
                dist.version
            )
        })?;
    }
    registry::verify_integrity(&tarball, &dist.integrity)
        .with_context(|| format!("verifying {pm} {}", dist.version))?;

    extract_and_place(pm, dist, pm_store, final_dir, &tarball, launcher_pin_hash)?;

    line.finish(format_args!(
        "Installed in {:.1}s",
        started.elapsed().as_secs_f64()
    ));
    Ok(())
}

/// Extract a verified `.tgz` into the store and atomically place it — the tail
/// shared by the networked [`install`] (which downloads + verifies first) and the
/// pre-downloaded [`provision_pm_from_tarball`] path (whose caller already
/// downloaded + verified). VERIFICATION IS THE CALLER'S JOB: this runs no integrity
/// check, so every path into it must have verified the tarball against
/// `dist.integrity` (and any tarball pin hash) first. `launcher_pin_hash` is the
/// one check made here, on the extracted launcher before it is placed (Berry's
/// pin hash covers `yarn.js`, not the tarball). The extraction normalizes the
/// publisher's top dir to `package/` and the rename keeps a concurrent install's
/// result if one beat us.
fn extract_and_place(
    pm: super::Pm,
    dist: &VersionDist,
    pm_store: &Path,
    final_dir: &Path,
    tarball: &Path,
    launcher_pin_hash: Option<&str>,
) -> Result<()> {
    // A sibling work dir on the same filesystem → the place is an atomic rename.
    // (The networked `install` already has one for the download; this stands up
    // its own so the pre-downloaded path is self-contained.) Guard cleans up.
    let work = pm_store.join(format!(
        ".tmp-place-{}-{}",
        dist.version,
        crate::rand_suffix()
    ));
    std::fs::create_dir_all(&work).with_context(|| {
        format!(
            "cannot create the package-manager store dir {} — its parent is missing or \
             read-only (set XDG_CACHE_HOME to a writable path)",
            work.display()
        )
    })?;
    let _guard = WorkGuard(work.clone());

    // Extract into a clean sibling, then normalize its single top dir to
    // `package/`; renaming `staging` into place makes the install root
    // `<final_dir>/package/…` (the bin path callers expect) regardless of the
    // publisher's tarball root.
    let staging = work.join("staging");
    let top = extract_tgz(tarball, &staging)?;
    normalize_top_dir(&staging, &top)?;

    let staging_bin = staging.join("package").join(&dist.bin_subpath);
    let final_bin = final_dir.join("package").join(&dist.bin_subpath);
    if !staging_bin.is_file() {
        bail!(
            "cannot install {pm} {}: the verified package is missing the expected launcher {}",
            dist.version,
            final_bin.display()
        );
    }
    if let Some(suffix) = launcher_pin_hash {
        verify_pin_hash(&staging_bin, suffix).with_context(|| {
            format!(
                "verifying {pm} {} against the packageManager pin hash",
                dist.version
            )
        })?;
    }

    if final_bin.is_file() {
        return Ok(());
    }
    if final_dir.exists() {
        return recover_incomplete_version(pm, dist, pm_store, final_dir, &staging);
    }

    #[cfg(test)]
    run_before_initial_rename_test_hook(final_dir);

    match std::fs::rename(&staging, final_dir) {
        Ok(()) => require_launcher(pm, dist, &final_bin),
        Err(_) if final_bin.is_file() => Ok(()),
        Err(_) if final_dir.exists() => {
            recover_incomplete_version(pm, dist, pm_store, final_dir, &staging)
        }
        Err(e) => Err(e).with_context(|| placement_context(pm, dist, final_dir)),
    }
}

fn recover_incomplete_version(
    pm: super::Pm,
    dist: &VersionDist,
    pm_store: &Path,
    final_dir: &Path,
    staging: &Path,
) -> Result<()> {
    let final_bin = final_dir.join("package").join(&dist.bin_subpath);
    if final_bin.is_file() {
        return Ok(());
    }

    let quarantine = match move_to_unique_quarantine(pm_store, final_dir, &dist.version) {
        Ok(path) => path,
        Err(_) if final_bin.is_file() => return Ok(()),
        Err(e) => return Err(e),
    };
    let _quarantine_guard = WorkGuard(quarantine.clone());
    match std::fs::rename(staging, final_dir) {
        Ok(()) => require_launcher(pm, dist, &final_bin),
        Err(_) if final_bin.is_file() => Ok(()),
        Err(e) => Err(e).with_context(|| placement_context(pm, dist, final_dir)),
    }
}

fn move_to_unique_quarantine(pm_store: &Path, final_dir: &Path, version: &str) -> Result<PathBuf> {
    rename_to_unique_sibling(final_dir, || next_quarantine_path(pm_store, version)).with_context(
        || {
            format!(
                "cannot quarantine incomplete package-manager cache entry {}",
                final_dir.display()
            )
        },
    )
}

fn require_launcher(pm: super::Pm, dist: &VersionDist, launcher: &Path) -> Result<()> {
    if !launcher.is_file() {
        bail!(
            "installing {pm} {} did not produce the expected launcher {}",
            dist.version,
            launcher.display()
        );
    }
    Ok(())
}

fn placement_context(pm: super::Pm, dist: &VersionDist, final_dir: &Path) -> String {
    format!(
        "installing {pm} {} into {}",
        dist.version,
        final_dir.display()
    )
}

fn rename_to_unique_sibling(
    source: &Path,
    mut next: impl FnMut() -> PathBuf,
) -> std::io::Result<PathBuf> {
    loop {
        let candidate = next();
        match std::fs::rename(source, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(_)
                if std::fs::symlink_metadata(source).is_ok()
                    && std::fs::symlink_metadata(&candidate).is_ok() =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

fn next_quarantine_path(pm_store: &Path, version: &str) -> PathBuf {
    pm_store.join(format!(".tmp-replaced-{version}-{}", crate::rand_suffix()))
}

#[cfg(test)]
type BeforeInitialRenameHook = Box<dyn Fn(&Path) + Send>;

#[cfg(test)]
static BEFORE_INITIAL_RENAME_HOOK: std::sync::Mutex<Option<BeforeInitialRenameHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn run_before_initial_rename_test_hook(final_dir: &Path) {
    if let Some(hook) = BEFORE_INITIAL_RENAME_HOOK.lock().unwrap().as_ref() {
        hook(final_dir);
    }
}

/// The silent (no announce, no `Installed` line) extract+place for the
/// pre-downloaded pin path — a thin name over [`extract_and_place`] so
/// [`provision_pm_from_tarball`] reads at the same level as `install`.
fn place_verified_tarball(
    pm: super::Pm,
    dist: &VersionDist,
    pm_store: &Path,
    final_dir: &Path,
    tarball: &Path,
) -> Result<()> {
    extract_and_place(pm, dist, pm_store, final_dir, tarball, None)
}

/// Rename an extracted tarball's single top-level dir to `package/` when the
/// publisher used another name: npm/pnpm publish under `package/`, but **yarn
/// classic's tarball root is `yarn-v<version>/`**. The store's uniform
/// `<version>/package/<bin>` layout — what [`cached_bin`], the cache-hit checks,
/// and the returned bin path all assume — depends on this normalization; without
/// it a yarn install lands unrunnable and poisons its store dir.
fn normalize_top_dir(staging: &Path, top: &Path) -> Result<()> {
    let pkg = staging.join("package");
    if top != pkg {
        std::fs::rename(top, &pkg)
            .with_context(|| format!("normalizing {} to package/", top.display()))?;
    }
    Ok(())
}

/// Split a `packageManager`-style version into the bare spec and the optional
/// Corepack `+<algo>.<hex>` hash suffix: `10.0.0+sha512.abc…` →
/// `("10.0.0", Some("sha512.abc…"))`. The bare spec is what reaches the cache
/// scan and the registry; the suffix is the PIN HASH — the registry-independent
/// trust anchor `nub pm use` writes from the artifact it verified — and it gates
/// the download path in [`install`] (see [`verify_pin_hash`]). nub does not
/// honor `COREPACK_INTEGRITY_KEYS` (signature keys are out of scope; the pin
/// hash plus the registry's `dist` integrity are the whole integrity story).
fn split_hash_suffix(version: &str) -> (&str, Option<&str>) {
    match version.split_once('+') {
        Some((v, suffix)) => (v, Some(suffix)),
        None => (version, None),
    }
}

/// Verify a downloaded tarball against the pin's `<algo>.<hex>` suffix. The
/// digest is HEX-encoded (corepack's format — `createHash(algo).digest("hex")`),
/// NOT the registry's base64 SRI. `sha512` (what corepack and `nub pm use` write
/// today) and `sha224` (corepack's older default) are supported; anything else
/// is a fail-closed unsupported-algorithm error — a pin that *claims* a hash nub
/// can't check must never install silently unverified.
fn verify_pin_hash(file: &Path, suffix: &str) -> Result<()> {
    use sha2::{Digest, Sha224, Sha512};

    let (algo, want) = suffix.split_once('.').with_context(|| {
        format!("malformed pin hash suffix \"+{suffix}\" — expected +<algo>.<hex>")
    })?;
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let got = match algo {
        "sha512" => super::hex_lower(&Sha512::digest(&bytes)),
        "sha224" => super::hex_lower(&Sha224::digest(&bytes)),
        other => bail!(
            "unsupported pin hash algorithm \"{other}\" in \"+{suffix}\" — nub verifies \
             sha512 and sha224 (hex digests, corepack's format); refusing to install unverified"
        ),
    };
    if !got.eq_ignore_ascii_case(want) {
        bail!(
            "pin hash mismatch for {}: the packageManager pin expects {algo}.{want}, \
             the download is {algo}.{got}",
            file.display()
        );
    }
    Ok(())
}

/// Resolve `spec` for `pm` on the configured registry. Berry comes from
/// `@yarnpkg/cli-dist`, which has every release from 2.4.1 except 2.4.3: that
/// one (the `yarn` package's `berry` tag) and the 2.0 release candidates were
/// published only as `yarn`, with the same single-file `bin/yarn.js`, so a
/// Berry spec cli-dist can't satisfy falls back there for a 2+ release.
pub fn resolve_pm_dist(
    cfg: &registry::RegistryConfig,
    pm: super::Pm,
    spec: &str,
) -> Result<registry::VersionDist> {
    // A classic-classified range can admit Yarn 2+ too (`>=1 <5`), whose
    // releases live in `@yarnpkg/cli-dist`: the newest match across both
    // packages wins, and a Berry pick provisions as Berry.
    if pm == super::Pm::Yarn
        && semver::Version::parse(aube_semver::js_trim(spec)).is_err()
        && registry::PmRange::parse(spec).is_some()
    {
        let classic = registry::resolve_version_authed(cfg, pm.registry_package(), spec);
        let berry =
            registry::resolve_version_authed(cfg, super::Pm::YarnBerry.registry_package(), spec);
        return match (classic, berry) {
            (Ok(c), Ok(b)) => {
                let newer = |a: &str, b: &str| {
                    semver::Version::parse(a)
                        .ok()
                        .zip(semver::Version::parse(b).ok())
                        .is_some_and(|(a, b)| a > b)
                };
                Ok(if newer(&b.version, &c.version) { b } else { c })
            }
            (Ok(dist), Err(_)) | (Err(_), Ok(dist)) => Ok(dist),
            (Err(err), Err(_)) => Err(err),
        };
    }
    let resolved = registry::resolve_version_authed(cfg, pm.registry_package(), spec);
    if pm != super::Pm::YarnBerry {
        return resolved;
    }
    let Err(err) = resolved else {
        return resolved;
    };
    match registry::resolve_version_authed(cfg, super::Pm::Yarn.registry_package(), spec) {
        Ok(dist) if super::resolve::yarn_range_major(&dist.version).is_some_and(|m| m >= 2) => {
            Ok(dist)
        }
        // Report the cli-dist failure, named for what the user wrote.
        _ => Err(err.context(format!(
            "resolving yarn {spec}: Yarn 2+ releases download from @yarnpkg/cli-dist \
             (2.4.1 onward) or, for 2.4.3, the yarn package; an older one needs a \
             committed release and yarnPath in .yarnrc.yml"
        ))),
    }
}

/// Best-effort cleanup of the temp work dir on any return path (the same guard
/// shape `provision_node` uses; deliberately not shared — it's three lines and
/// lives next to the one flow that owns it).
struct WorkGuard(PathBuf);
impl Drop for WorkGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F0c structural backstop: a legit version stays under the store; an absolute
    /// component (the cross-platform stand-in for the Windows `C:foo` drive-relative
    /// escape, where `Path::join` discards the base) is refused. `validate_version`
    /// blocks both before they reach here — this proves the second line of defense.
    #[test]
    fn store_version_dir_contains_legit_and_rejects_a_base_discarding_join() {
        let store = Path::new("/var/cache/nub/pm/pnpm");
        assert_eq!(
            store_version_dir(store, "11.9.0").unwrap(),
            store.join("11.9.0")
        );
        assert!(
            store_version_dir(store, "/etc/evil").is_err(),
            "an absolute version makes join discard the base — must be refused"
        );
    }
    use crate::pm::Pm;

    #[test]
    fn splits_the_corepack_hash_suffix_into_spec_and_pin_hash() {
        assert_eq!(
            split_hash_suffix("10.0.0+sha512.abc123"),
            ("10.0.0", Some("sha512.abc123"))
        );
        assert_eq!(
            split_hash_suffix("10.0.0"),
            ("10.0.0", None),
            "a hashless pin carries no claim to verify — provisioning is unaffected"
        );
        assert_eq!(
            split_hash_suffix("^9"),
            ("^9", None),
            "a range is untouched"
        );
    }

    #[test]
    fn pin_hash_verification_is_fail_closed_over_hex_digests() {
        let dir = std::env::temp_dir().join(format!("nub-pm-pinhash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("blob.tgz");
        std::fs::write(&f, b"abc").unwrap();

        // Known digests of "abc" — HEX (corepack's format), not base64 SRI.
        const SHA512_ABC: &str = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
        const SHA224_ABC: &str = "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7";

        verify_pin_hash(&f, &format!("sha512.{SHA512_ABC}")).expect("matching sha512 verifies");
        verify_pin_hash(&f, &format!("sha224.{}", SHA224_ABC.to_uppercase()))
            .expect("sha224 is accepted, case-insensitively");

        // A mismatch must fail naming BOTH digests, so a CI failure is
        // self-debugging without a rerun.
        let err = verify_pin_hash(&f, "sha512.deadbeef")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sha512.deadbeef"),
            "mismatch names the pinned digest: {err}"
        );
        assert!(
            err.contains(SHA512_ABC),
            "mismatch names the actual digest: {err}"
        );

        // An algorithm nub can't check is an error, never a silent skip.
        let err = verify_pin_hash(&f, &format!("sha1.{SHA224_ABC}"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unsupported") && err.contains("sha1"),
            "unknown algorithm fails closed naming it: {err}"
        );

        // A suffix with no `<algo>.` separator is malformed — also fail closed.
        assert!(verify_pin_hash(&f, "sha512").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_package_top_dir_is_normalized_to_the_store_layout() {
        // yarn classic's tarball root is `yarn-v<version>/`, not npm's `package/`
        // — the normalizer renames it so `<version>/package/<bin>` holds for
        // every PM (found live: an unnormalized yarn install left a store dir
        // with no `package/`, unrunnable and blocking every later install).
        let staging = std::env::temp_dir().join(format!("nub-pm-topdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        let top = staging.join("yarn-v1.22.19");
        std::fs::create_dir_all(top.join("bin")).unwrap();
        std::fs::write(top.join("bin/yarn.js"), "// yarn\n").unwrap();

        normalize_top_dir(&staging, &top).unwrap();
        assert!(
            staging.join("package/bin/yarn.js").is_file(),
            "a foreign top dir must be renamed to package/ with its contents intact"
        );
        assert!(
            !top.exists(),
            "the original top dir is renamed away, not copied"
        );

        // An already-`package/` top dir (npm/pnpm tarballs) is a no-op.
        normalize_top_dir(&staging, &staging.join("package")).unwrap();
        assert!(staging.join("package/bin/yarn.js").is_file());
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// A fake installed PM at `<store>/pm/<pm>/<version>/package/` with a real
    /// manifest + bin file, plus a `.npmrc` pointing the registry at an unroutable
    /// port — so a test that reaches the network fails fast instead of touching
    /// the real registry. `tag` keeps each test's store distinct: tests share a
    /// process (same pid) and run in parallel, so a version-only name would race.
    fn offline_store_with(tag: &str, version: &str) -> PathBuf {
        let store = std::env::temp_dir().join(format!("nub-pm-cache-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        let pkg = store.join("pm").join("pnpm").join(version).join("package");
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{ "name": "pnpm", "bin": { "pnpm": "bin/pnpm.cjs", "pnpx": "bin/pnpx.cjs" } }"#,
        )
        .unwrap();
        std::fs::write(pkg.join("bin/pnpm.cjs"), "// fake pnpm launcher\n").unwrap();
        std::fs::write(store.join(".npmrc"), "registry=http://127.0.0.1:1/\n").unwrap();
        store
    }

    /// The ambient env can carry `npm_config_registry`, which outranks the test
    /// `.npmrc` and would re-route the must-not-hit-the-network assertions to a
    /// real registry. Process-global env is flaky to mutate under the parallel
    /// harness (same posture as `registry_base`'s test), so those tests skip.
    fn ambient_registry_override() -> bool {
        std::env::var("npm_config_registry").is_ok_and(|v| !v.trim().is_empty())
    }

    #[test]
    fn exact_cached_pin_provisions_offline() {
        // An exact pin with a cached install never consults the registry — the
        // dead-registry `.npmrc` proves it: any fetch would error, not succeed.
        // The pin hash rides along but is NOT re-checked on a cache hit (a hit is
        // trusted — the hash gates the download path only).
        let store = offline_store_with("exact", "9.5.0");
        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("9.5.0+sha512.abc".to_string()),
        };
        let prov = provision_pm(&pin, &store, &store, None).expect("offline cache hit");
        assert_eq!(prov.version, "9.5.0");
        assert!(prov.bin.ends_with("9.5.0/package/bin/pnpm.cjs"));
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn on_resolved_hook_fires_with_the_concrete_version_on_a_warm_cache() {
        // The shim header (`pnpm@9.5.0 (via nub shim)`) is driven by this hook: it
        // must fire even on a warm cache hit (which returns before any install
        // progress) so the notice still prints, and it must carry the concrete
        // resolved version (the exact pin's own version here).
        let store = offline_store_with("hook-warm", "9.5.0");
        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("9.5.0+sha512.abc".to_string()),
        };
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let prov = provision_pm_announced(
            &pin,
            &store,
            &store,
            None,
            Some(&|v: &str| {
                seen.borrow_mut().push(v.to_string());
            }),
        )
        .expect("offline cache hit");
        assert_eq!(prov.version, "9.5.0");
        assert_eq!(
            *seen.borrow(),
            vec!["9.5.0".to_string()],
            "the hook fires exactly once with the concrete version"
        );
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn on_resolved_hook_fires_with_the_concrete_version_on_offline_range_fallback() {
        if ambient_registry_override() {
            return; // env registry outranks the dead-registry .npmrc — see helper
        }
        // The offline range-fallback path (registry unreachable + range pin + cached
        // version present) must fire `on_resolved` with the resolved concrete version
        // so the PM-shim header (`pnpm@9.5.0 (via nub shim)`) still prints even when
        // the registry is down and the version was inferred from the cache.
        let store = offline_store_with("hook-offline-range", "9.5.0");
        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("^9".to_string()),
        };
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let prov = provision_pm_announced(
            &pin,
            &store,
            &store,
            None,
            Some(&|v: &str| {
                seen.borrow_mut().push(v.to_string());
            }),
        )
        .expect("offline range fallback with on_resolved hook");
        assert_eq!(prov.version, "9.5.0");
        assert_eq!(
            *seen.borrow(),
            vec!["9.5.0".to_string()],
            "the hook fires exactly once with the concrete cached version"
        );
        let _ = std::fs::remove_dir_all(&store);
    }

    /// A loopback registry answering EVERY request with 200 + a pnpm@9.9.9
    /// version manifest whose dist.tarball points back at the mock (where a GET
    /// yields this same JSON — never a valid tarball, so any install attempt
    /// against it fails on integrity). This makes the tag-cache tests
    /// DISCRIMINATING: a run that consults the registry observably resolves
    /// 9.9.9 (and then fails to install it), which a cache short-circuit never
    /// does. The accept loop rides a detached thread for the remaining test
    /// process — a few KB, no cleanup needed.
    fn mock_registry_serving_pnpm_9_9_9() -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = format!(
            r#"{{ "name": "pnpm", "version": "9.9.9", "bin": {{ "pnpm": "bin/pnpm.cjs" }},
                 "dist": {{ "tarball": "http://127.0.0.1:{port}/pnpm-9.9.9.tgz", "integrity": "sha512-AAAA" }} }}"#
        );
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { break };
                let mut buf = [0u8; 4096];
                let _ = conn.read(&mut buf); // drain the request head
                let _ = conn.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// A loopback registry serving Berry releases the way npm does: each
    /// `(package, version)` version manifest, and its tarball with a real
    /// `shasum`, so the whole download → verify → extract path runs. Anything
    /// else is a 404, as a release a package never published is.
    fn mock_registry_serving_berry(releases: Vec<(&'static str, &'static str, Vec<u8>)>) -> String {
        use sha1::{Digest as _, Sha1};
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut routes = std::collections::HashMap::new();
        for (package, version, tgz) in releases {
            let tarball = format!("/{}-{version}.tgz", package.replace(['@', '/'], "_"));
            let shasum = super::super::hex_lower(&Sha1::digest(&tgz));
            // The two yarn packages spell the bin path differently, as published.
            let bins = match package {
                "pnpm" => r#"{ "pnpm": "bin/pnpm.cjs" }"#.to_string(),
                "yarn" => r#"{ "yarn": "./bin/yarn.js", "yarnpkg": "./bin/yarn.js" }"#.to_string(),
                _ => r#"{ "yarn": "bin/yarn.js", "yarnpkg": "bin/yarn.js" }"#.to_string(),
            };
            let manifest = format!(
                r#"{{ "name": "{package}", "version": "{version}",
                     "bin": {bins},
                     "dist": {{ "tarball": "http://127.0.0.1:{port}{tarball}",
                                "shasum": "{shasum}" }} }}"#
            );
            routes.insert(format!("/{package}/{version}"), manifest.into_bytes());
            routes.insert(tarball, tgz);
        }
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { break };
                let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                // Read the whole request head and half-close after the reply:
                // closing with unread bytes is an abortive close that drops the
                // response on the client's side.
                let (mut request, mut buf) = (Vec::new(), [0u8; 4096]);
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&request);
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                let (status, body) = match routes.get(path) {
                    Some(body) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", b"{}".as_slice()),
                };
                let _ = conn.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = conn.write_all(body);
                let _ = conn.shutdown(std::net::Shutdown::Write);
                while conn.read(&mut buf).is_ok_and(|n| n > 0) {}
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// A gzipped package holding `package/package.json` (named `name`) and
    /// `package/bin/yarn.js`.
    fn berry_tarball(name: &str, yarn_js: &[u8]) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        let manifest = format!(
            r#"{{ "name": "{name}", "bin": {{ "yarn": "./bin/yarn.js", "yarnpkg": "./bin/yarn.js" }} }}"#
        );
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, body) in [
            ("package/package.json", manifest.as_bytes()),
            ("package/bin/yarn.js", yarn_js),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            tar.append_data(&mut h, path, body).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// `nub pm use pnpm@11.29.0` with no lockfile writes the verified digest on
    /// both pin fields. A fresh checkout's first cold download is checked
    /// against it, and a tampered digest fails closed with nothing installed.
    #[test]
    fn a_hashed_pnpm_11_pair_verifies_the_first_cold_download() {
        use flate2::{Compression, write::GzEncoder};
        use sha2::{Digest as _, Sha512};
        if ambient_registry_override() {
            return; // env registry outranks the test .npmrc — see helper
        }
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let manifest = br#"{ "name": "pnpm", "bin": { "pnpm": "bin/pnpm.cjs" } }"#;
        let launcher = b"#!/usr/bin/env node\n// pnpm 11.29.0\n";
        for (path, body) in [
            ("package/package.json", &manifest[..]),
            ("package/bin/pnpm.cjs", &launcher[..]),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            tar.append_data(&mut h, path, body).unwrap();
        }
        let tgz = tar.into_inner().unwrap().finish().unwrap();
        let hex = super::super::hex_lower(&Sha512::digest(&tgz));

        let root = std::env::temp_dir().join(format!("nub-pm-pnpm11-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (project, store) = (root.join("app"), root.join("store"));
        std::fs::create_dir_all(&project).unwrap();
        let mock = mock_registry_serving_berry(vec![("pnpm", "11.29.0", tgz)]);
        std::fs::write(project.join(".npmrc"), format!("registry={mock}\n")).unwrap();
        std::fs::write(project.join("package.json"), "{\"name\":\"app\"}\n").unwrap();
        super::super::resolve::write_declared_pm("pnpm", "11.29.0", &hex, &project, true).unwrap();
        super::super::resolve::hash_package_manager_pin(&project, "pnpm", "11.29.0", &hex).unwrap();

        let pin = super::super::resolve::resolve_pin(&project).expect("the pin just written");
        assert_eq!(pin.version, Some(format!("11.29.0+sha512.{hex}")));
        let prov = provision_pm(&pin, &store, &project, None)
            .expect("a fresh store verifies the download against the manifest digest");
        assert_eq!(std::fs::read(&prov.bin).unwrap(), launcher);

        let tampered = std::fs::read_to_string(project.join("package.json"))
            .unwrap()
            .replace(&hex, &"0".repeat(128));
        std::fs::write(project.join("package.json"), tampered).unwrap();
        let fresh = root.join("fresh-store");
        let pin = super::super::resolve::resolve_pin(&project).unwrap();
        let err = provision_pm(&pin, &fresh, &project, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("pin hash mismatch"),
            "a tampered digest must fail closed, got: {err:#}"
        );
        assert!(!fresh.join("pm/pnpm/11.29.0").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn berry_downloads_cli_dist_and_checks_the_pin_hash_against_yarn_js() {
        use sha2::{Digest as _, Sha512};
        if ambient_registry_override() {
            return; // env registry outranks the test .npmrc — see helper
        }
        let yarn_js = b"#!/usr/bin/env node\n// berry 4.18.1\n";
        let tgz = berry_tarball("@yarnpkg/cli-dist", yarn_js);
        let tarball_hash = super::super::hex_lower(&Sha512::digest(&tgz));
        let launcher_hash = super::super::hex_lower(&Sha512::digest(yarn_js));
        // 2.4.3 exists only as the `yarn` package, as on the public registry.
        let yarn_243_js = b"#!/usr/bin/env node\n// berry 2.4.3\n";
        let yarn_243_hash = super::super::hex_lower(&Sha512::digest(yarn_243_js));

        let store = std::env::temp_dir().join(format!("nub-pm-berry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        std::fs::create_dir_all(&store).unwrap();
        let mock = mock_registry_serving_berry(vec![
            ("@yarnpkg/cli-dist", "4.18.1", tgz),
            ("yarn", "2.4.3", berry_tarball("yarn", yarn_243_js)),
        ]);
        std::fs::write(store.join(".npmrc"), format!("registry={mock}\n")).unwrap();
        let pin = |version: &str, hash: &str| PmPin {
            pm: Pm::YarnBerry,
            version: Some(format!("{version}+sha512.{hash}")),
        };

        // A hash over the tarball — the npm/pnpm/classic shape — is not what
        // Corepack writes for Berry, so it fails, and nothing is placed.
        let err = provision_pm(&pin("4.18.1", &tarball_hash), &store, &store, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("pin hash mismatch"),
            "a tarball hash must not verify a Berry pin, got: {err:#}"
        );
        assert!(!store.join("pm/yarn-berry/4.18.1").exists());

        // Corepack's hash, over yarn.js, installs into Berry's own store dir.
        let prov = provision_pm(&pin("4.18.1", &launcher_hash), &store, &store, None)
            .expect("a yarn.js hash verifies the Berry pin");
        assert_eq!(
            prov.bin,
            store.join("pm/yarn-berry/4.18.1/package/bin/yarn.js")
        );
        assert_eq!(std::fs::read(&prov.bin).unwrap(), yarn_js);

        // A release cli-dist lacks falls back to the `yarn` package's copy.
        let prov = provision_pm(&pin("2.4.3", &yarn_243_hash), &store, &store, None)
            .expect("2.4.3 provisions from the yarn package");
        assert_eq!(std::fs::read(&prov.bin).unwrap(), yarn_243_js);
        assert!(prov.bin.starts_with(store.join("pm/yarn-berry/2.4.3")));
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn a_first_call_waits_for_the_process_already_installing_that_version() {
        if ambient_registry_override() {
            return; // env registry outranks the test .npmrc — see helper
        }
        let store = std::env::temp_dir().join(format!("nub-pm-turn-{}", crate::rand_suffix()));
        let pm_store = store.join("pm").join("pnpm");
        let turn = crate::install_lock::install_turn(&pm_store, "9.9.9", || false, || {});
        assert!(turn.is_some());
        // This registry's 9.9.9 tarball is not installable, so a call that
        // downloads instead of waiting fails.
        let mock = mock_registry_serving_pnpm_9_9_9();
        std::fs::write(store.join(".npmrc"), format!("registry={mock}\n")).unwrap();
        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("9.9.9".to_string()),
        };

        std::thread::scope(|scope| {
            let call = scope.spawn(|| provision_pm(&pin, &store, &store, None));
            std::thread::sleep(Duration::from_millis(500));
            let ready = store.join("ready");
            std::fs::create_dir_all(ready.join("package/bin")).unwrap();
            std::fs::write(ready.join("package/bin/pnpm.cjs"), "// pnpm\n").unwrap();
            std::fs::rename(&ready, pm_store.join("9.9.9")).unwrap();
            drop(turn);
            let prov = call.join().unwrap().expect("the waited-for install");
            assert_eq!(prov.bin, pm_store.join("9.9.9/package/bin/pnpm.cjs"));
        });
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn fresh_tag_resolution_short_circuits_the_registry() {
        if ambient_registry_override() {
            return; // env registry outranks the test .npmrc — see helper
        }
        // A recorded, TTL-fresh `latest` → 9.5.0 with the version installed must
        // return WITHOUT consulting the registry. The registry is a live mock
        // that resolves `latest` to a DIFFERENT version (9.9.9, uninstallable),
        // so a run that consults it cannot produce Ok(9.5.0) — the assertion
        // distinguishes the short-circuit from the offline-fallback path, which
        // a dead registry alone could not.
        let store = offline_store_with("tag-fresh", "9.5.0");
        let mock = mock_registry_serving_pnpm_9_9_9();
        std::fs::write(store.join(".npmrc"), format!("registry={mock}\n")).unwrap();
        let pm_store = store.join("pm").join("pnpm");
        record_tag_resolution(&pm_store, &mock, "latest", "9.5.0");

        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("latest".to_string()),
        };
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let prov = provision_pm_announced(
            &pin,
            &store,
            &store,
            None,
            Some(&|v: &str| {
                seen.borrow_mut().push(v.to_string());
            }),
        )
        .expect("fresh tag record + cached install must not consult the registry");
        assert_eq!(prov.version, "9.5.0");
        assert_eq!(
            *seen.borrow(),
            vec!["9.5.0".to_string()],
            "the shim-header hook still fires on the tag-cache hit"
        );
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn stale_tag_resolution_is_not_trusted_for_freshness() {
        if ambient_registry_override() {
            return; // env registry outranks the test .npmrc — see helper
        }
        // The TTL boundary: an EXPIRED record must NOT short-circuit — the
        // resolve must run. Against the live mock, `latest` resolves to 9.9.9
        // whose "tarball" is JSON, so the run fails at install; a wrongly-firing
        // short-circuit would instead return Ok(9.5.0). Future-dated records
        // (at > now) are equally untrusted.
        let store = offline_store_with("tag-expired", "9.5.0");
        let mock = mock_registry_serving_pnpm_9_9_9();
        std::fs::write(store.join(".npmrc"), format!("registry={mock}\n")).unwrap();
        let pm_store = store.join("pm").join("pnpm");
        for at in [1u64, u64::MAX] {
            std::fs::write(
                tag_cache_file(&pm_store),
                format!(
                    "{{\"{}\": {{\"version\": \"9.5.0\", \"at\": {at}}}}}",
                    tag_cache_key(&mock, "latest")
                ),
            )
            .unwrap();
            let pin = PmPin {
                pm: Pm::Pnpm,
                version: Some("latest".to_string()),
            };
            let result = provision_pm(&pin, &store, &store, None);
            assert!(
                result.is_err(),
                "an untrusted record (at={at}) must re-resolve, reaching the mock's \
                 uninstallable 9.9.9 — got {result:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn stale_tag_resolution_survives_a_registry_outage() {
        if ambient_registry_override() {
            return; // env registry outranks the dead-registry .npmrc — see helper
        }
        // An EXPIRED record is not trusted for freshness (the resolve runs), but
        // when the registry is unreachable it is the offline answer — stale
        // beats down. Written by hand with at=1 (record_tag_resolution always
        // stamps now).
        let store = offline_store_with("tag-stale", "9.5.0");
        let pm_store = store.join("pm").join("pnpm");
        std::fs::write(
            tag_cache_file(&pm_store),
            format!(
                "{{\"{}\": {{\"version\": \"9.5.0\", \"at\": 1}}}}",
                tag_cache_key("http://127.0.0.1:1/", "latest")
            ),
        )
        .unwrap();

        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("latest".to_string()),
        };
        let prov = provision_pm(&pin, &store, &store, None)
            .expect("stale tag record is the offline fallback");
        assert_eq!(prov.version, "9.5.0");
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn tag_record_round_trips_and_rejects_junk() {
        let store = std::env::temp_dir().join(format!("nub-pm-tagrec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        let pm_store = store.join("pm").join("npm");

        // Round-trip, preserving a sibling registry's entry.
        record_tag_resolution(&pm_store, "https://registry.npmjs.org/", "latest", "12.0.1");
        record_tag_resolution(&pm_store, "https://mirror.example.com", "latest", "11.9.9");
        let (version, age) = read_tag_resolution(&pm_store, "https://registry.npmjs.org", "latest")
            .expect("fresh record reads back");
        assert_eq!(version, "12.0.1");
        assert!(age <= TAG_TTL, "a just-written record is fresh");
        assert_eq!(
            read_tag_resolution(&pm_store, "https://mirror.example.com/", "latest")
                .expect("sibling registry entry preserved")
                .0,
            "11.9.9"
        );

        // A non-semver version value is refused — the string becomes a store
        // path component, so a hand-edited file must not smuggle one in.
        std::fs::write(
            tag_cache_file(&pm_store),
            format!(
                "{{\"{}\": {{\"version\": \"../evil\", \"at\": 999999999999}}}}",
                tag_cache_key("https://registry.npmjs.org", "latest")
            ),
        )
        .unwrap();
        assert!(read_tag_resolution(&pm_store, "https://registry.npmjs.org", "latest").is_none());

        // Corrupt JSON is advisory-cache tolerated: read yields None, no panic.
        std::fs::write(tag_cache_file(&pm_store), "not json").unwrap();
        assert!(read_tag_resolution(&pm_store, "https://registry.npmjs.org", "latest").is_none());
        let _ = std::fs::remove_dir_all(&store);
    }

    const FAKE_PNPM_LAUNCHER: &[u8] = b"// fake pnpm launcher\n";

    /// Author a `package/`-rooted pnpm-shaped `.tgz` (gzip + tar) on disk — what
    /// the registry serves and what `nub pm use` downloads once, then hands to
    /// [`provision_pm_from_tarball`]. Same shape `extract.rs` authors in its own
    /// tests; restated here (three lines) rather than crossing the module seam.
    fn write_pnpm_tgz(archive: &Path) {
        write_pnpm_tgz_with_launcher(archive, Some(FAKE_PNPM_LAUNCHER));
    }

    fn write_pnpm_tgz_with_launcher(archive: &Path, launcher: Option<&[u8]>) {
        use flate2::{Compression, write::GzEncoder};
        let manifest = br#"{ "name": "pnpm", "bin": { "pnpm": "bin/pnpm.cjs" } }"#;
        let gz = GzEncoder::new(std::fs::File::create(archive).unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (path, body) in [("package/package.json", manifest.as_slice())]
            .into_iter()
            .chain(launcher.map(|body| ("package/bin/pnpm.cjs", body)))
        {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            tar.append_data(&mut h, path, body).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    fn fake_pnpm_dist() -> VersionDist {
        VersionDist {
            version: "9.12.0".to_string(),
            tarball: "http://127.0.0.1:1/never-fetched.tgz".to_string(),
            integrity: registry::Integrity::Sha512("unused-caller-already-verified".to_string()),
            bin_subpath: PathBuf::from("bin/pnpm.cjs"),
        }
    }

    fn assert_no_placement_debris(pm_store: &Path) {
        let leftovers = std::fs::read_dir(pm_store)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(".tmp-place-") || name.starts_with(".tmp-replaced-"))
            .collect::<Vec<_>>();
        assert!(
            leftovers.is_empty(),
            "placement work and quarantine dirs are cleaned: {leftovers:?}"
        );
    }

    #[test]
    fn provision_from_tarball_installs_without_a_second_download_and_warm_hits_silently() {
        // The single-download contract: `nub pm use`/`update` fetch + verify the
        // tarball ONCE (for the pin hash), then install into the store FROM THAT
        // FILE — never re-downloading. This is the pre-downloaded entry. The
        // dead-registry `.npmrc` in the store proves no network is consulted: any
        // fetch would error against 127.0.0.1:1, so a passing run means the supplied
        // tarball alone produced a runnable install.
        let store = offline_store_with("from-tarball", "0.0.0-unused"); // seeds a dead .npmrc
        let _ = std::fs::remove_dir_all(store.join("pm")); // drop the seed install; we install fresh

        let tgz = store.join("pnpm-9.12.0.tgz");
        write_pnpm_tgz(&tgz);
        // The bogus URL in this dist fails fast if the pre-downloaded path ever fetches.
        let dist = fake_pnpm_dist();

        // Cold: extracts the supplied tarball into the version-addressed store.
        let cold = provision_pm_from_tarball(Pm::Pnpm, &dist, &tgz, &store)
            .expect("install from the pre-downloaded tarball, no network");
        assert_eq!(cold.version, "9.12.0");
        assert!(
            cold.bin.ends_with("9.12.0/package/bin/pnpm.cjs") && cold.bin.is_file(),
            "the installed bin lands at the store layout and is runnable"
        );

        // Warm re-pin: the version is already in the store, so this is a silent
        // cache hit that extracts nothing — it doesn't even need the tarball. Delete
        // the file first to prove the warm path never touches it.
        std::fs::remove_file(&tgz).unwrap();
        let warm = provision_pm_from_tarball(Pm::Pnpm, &dist, &tgz, &store)
            .expect("warm cache hit needs neither network nor the tarball");
        assert_eq!(
            warm, cold,
            "the warm hit returns the identical bin + version"
        );
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn provision_from_tarball_repairs_an_incomplete_version_entry() {
        let store = offline_store_with("from-tarball-repair", "0.0.0-unused");
        let _ = std::fs::remove_dir_all(store.join("pm"));

        let tgz = store.join("pnpm-9.12.0.tgz");
        write_pnpm_tgz(&tgz);
        let dist = fake_pnpm_dist();
        let final_dir = store.join("pm/pnpm/9.12.0");
        std::fs::create_dir_all(final_dir.join("package")).unwrap();
        std::fs::write(final_dir.join("stale-sentinel"), "stale").unwrap();

        let provisioned = provision_pm_from_tarball(Pm::Pnpm, &dist, &tgz, &store)
            .expect("a verified replacement repairs an incomplete version entry");
        assert_eq!(
            std::fs::read(&provisioned.bin).unwrap(),
            FAKE_PNPM_LAUNCHER,
            "the replacement launcher lands at the returned path"
        );
        assert!(
            !final_dir.join("stale-sentinel").exists(),
            "recovery replaces the whole version entry rather than merging trees"
        );
        assert_no_placement_debris(&store.join("pm/pnpm"));
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn placement_preserves_a_valid_concurrent_winner() {
        let store = offline_store_with("from-tarball-winner", "0.0.0-unused");
        let _ = std::fs::remove_dir_all(store.join("pm"));
        let pm_store = store.join("pm/pnpm");
        let final_dir = pm_store.join("9.12.0");
        let winner_bin = final_dir.join("package/bin/pnpm.cjs");
        assert!(!final_dir.exists());

        let tgz = store.join("pnpm-9.12.0.tgz");
        write_pnpm_tgz_with_launcher(&tgz, Some(b"candidate\n"));
        let hook_target = final_dir.clone();
        *BEFORE_INITIAL_RENAME_HOOK.lock().unwrap() = Some(Box::new(move |current| {
            if current == hook_target.as_path() {
                let winner = current.join("package/bin/pnpm.cjs");
                std::fs::create_dir_all(winner.parent().unwrap()).unwrap();
                std::fs::write(winner, b"winner\n").unwrap();
            }
        }));
        let provisioned = provision_pm_from_tarball(Pm::Pnpm, &fake_pnpm_dist(), &tgz, &store);
        *BEFORE_INITIAL_RENAME_HOOK.lock().unwrap() = None;
        let provisioned = provisioned.expect("a valid concurrent winner is adopted");

        assert_eq!(provisioned.bin, winner_bin);
        assert_eq!(std::fs::read(&winner_bin).unwrap(), b"winner\n");
        assert_no_placement_debris(&pm_store);
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn quarantine_rename_skips_a_stale_name_collision() {
        let store = offline_store_with("quarantine-collision", "0.0.0-unused");
        let source = store.join("9.12.0");
        let stale_quarantine = store.join("stale-quarantine");
        let fresh_quarantine = store.join("fresh-quarantine");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("incumbent"), "incumbent").unwrap();
        std::fs::create_dir_all(&stale_quarantine).unwrap();
        std::fs::write(stale_quarantine.join("sentinel"), "stale").unwrap();
        let mut candidates = [stale_quarantine.clone(), fresh_quarantine.clone()].into_iter();

        let quarantine = rename_to_unique_sibling(&source, || candidates.next().unwrap()).unwrap();
        assert_eq!(quarantine, fresh_quarantine);
        assert!(fresh_quarantine.join("incumbent").is_file());
        assert!(stale_quarantine.join("sentinel").is_file());
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn a_malformed_replacement_does_not_disturb_an_incomplete_incumbent() {
        let store = offline_store_with("from-tarball-incomplete", "0.0.0-unused");
        let _ = std::fs::remove_dir_all(store.join("pm"));
        let pm_store = store.join("pm/pnpm");
        let final_dir = pm_store.join("9.12.0");
        let tgz = store.join("pnpm-9.12.0.tgz");
        write_pnpm_tgz_with_launcher(&tgz, None);
        let dist = fake_pnpm_dist();

        std::fs::create_dir_all(final_dir.join("package")).unwrap();
        std::fs::write(final_dir.join("stale-sentinel"), "stale").unwrap();
        let incumbent_err = provision_pm_from_tarball(Pm::Pnpm, &dist, &tgz, &store)
            .unwrap_err()
            .to_string();
        assert!(
            incumbent_err.contains("verified package is missing the expected launcher"),
            "unexpected error: {incumbent_err}"
        );
        assert_eq!(
            std::fs::read_to_string(final_dir.join("stale-sentinel")).unwrap(),
            "stale",
            "staging validation fails before moving an incomplete incumbent"
        );
        assert_no_placement_debris(&pm_store);
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn offline_range_match_passes_over_an_incomplete_newer_version() {
        // A higher version dir with no runnable install must not hide an older
        // complete one that satisfies the same range.
        let store = offline_store_with("range-incomplete", "9.5.0");
        let pm_store = store.join("pm").join("pnpm");
        std::fs::create_dir_all(pm_store.join("9.6.0").join("package")).unwrap();
        let (version, bin) =
            best_cached_match(&pm_store, "^9").expect("the complete 9.5.0 satisfies ^9");
        assert_eq!(version, "9.5.0");
        assert!(bin.ends_with("9.5.0/package/bin/pnpm.cjs"));
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn range_pin_falls_back_to_best_cached_match_when_registry_is_down() {
        if ambient_registry_override() {
            return; // env registry outranks the dead-registry .npmrc — see helper
        }
        let store = offline_store_with("range", "9.5.0");
        // A second, lower cached version: the fallback must pick the highest match.
        let pkg = store.join("pm").join("pnpm").join("9.1.0").join("package");
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{ "name": "pnpm", "bin": { "pnpm": "bin/pnpm.cjs" } }"#,
        )
        .unwrap();
        std::fs::write(pkg.join("bin/pnpm.cjs"), "// fake\n").unwrap();

        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("^9".to_string()),
        };
        let prov = provision_pm(&pin, &store, &store, None).expect("offline range fallback");
        assert_eq!(
            prov.version, "9.5.0",
            "highest cached satisfying version wins"
        );

        // An EXACT-but-uncached pin must NOT range-match the cache (an exact spec
        // parses as a caret VersionReq — 10.0.0 would falsely match a cached
        // 10.5.0): it surfaces the fetch error instead.
        let exact_miss = PmPin {
            pm: Pm::Pnpm,
            version: Some("9.4.0".to_string()),
        };
        assert!(
            provision_pm(&exact_miss, &store, &store, None).is_err(),
            "uncached exact pin must not be satisfied by a cached sibling version"
        );

        // A dist-tag has no offline answer: fetch error, never a cache guess.
        let tag = PmPin {
            pm: Pm::Pnpm,
            version: Some("latest".to_string()),
        };
        assert!(provision_pm(&tag, &store, &store, None).is_err());
        let _ = std::fs::remove_dir_all(&store);
    }

    /// Real-network e2e: provision pnpm@10.0.0 into a temp store, run the bin under
    /// THIS host's Node, and confirm `--version` prints 10.0.0; a second call is a
    /// silent cache hit returning the identical path. `#[ignore]` — network +
    /// downloads a real PM tarball.
    ///   cargo test -p nub-core --lib pm::provision::tests::provision_real -- --ignored
    #[test]
    #[ignore = "network: provisions real pnpm@10.0.0 and execs it under host Node"]
    fn provision_real_pnpm_and_run_under_node() {
        let store = std::env::temp_dir().join(format!("nub-pm-prov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        let pin = PmPin {
            pm: Pm::Pnpm,
            version: Some("10.0.0".to_string()),
        };

        let prov = provision_pm(&pin, &store, &store, None).expect("provision pnpm");
        assert_eq!(prov.version, "10.0.0");
        assert!(prov.bin.is_file(), "the resolved bin must be on disk");

        // Exec under the project's resolved Node (the contract: never the bare
        // shell `node`). Discovery from the temp store's cwd has no pin, so it uses
        // PATH node here — sufficient to prove the provisioned bin runs.
        let node = crate::node::discovery::discover_node(&store).expect("a node to run pnpm under");
        let out = std::process::Command::new(&node.path)
            .arg(&prov.bin)
            .arg("--version")
            .output()
            .expect("run pnpm --version");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "10.0.0");

        // Second call: silent cache hit, identical path.
        let again = provision_pm(&pin, &store, &store, None).expect("cache hit");
        assert_eq!(again, prov);

        // Wiring check for the pin hash on the real download path: a FRESH store
        // (no cache to satisfy the pin) + a wrong claimed digest must fail closed
        // before anything lands in the store. The match path is the same code
        // minus the bail (unit-covered above), so only the mismatch is exercised
        // against the network.
        let fresh = std::env::temp_dir().join(format!("nub-pm-prov-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&fresh);
        let bad = PmPin {
            pm: Pm::Pnpm,
            version: Some(format!("10.0.0+sha512.{}", "0".repeat(128))),
        };
        let err = format!(
            "{:#}",
            provision_pm(&bad, &fresh, &fresh, None).unwrap_err()
        );
        assert!(
            err.contains("pin hash mismatch"),
            "a wrong pin hash must fail the download path closed, got: {err}"
        );
        assert!(
            !fresh.join("pm").join("pnpm").join("10.0.0").exists(),
            "a failed verification must not leave an install behind"
        );

        let _ = std::fs::remove_dir_all(&fresh);
        let _ = std::fs::remove_dir_all(&store);
    }
}
