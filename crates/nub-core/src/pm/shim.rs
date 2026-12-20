//! The PM-shim library core: everything `nub pm shim` / `nub pm unshim` and the
//! argv0 shim dispatch need, short of argv parsing and the final exec (the CLI
//! owns those). Spec: `package-manager-shims` (no such document) (mechanism +
//! strict-by-default agreement check, both ratified 2026-06-09).
//!
//! Five concerns live here:
//!   1. the shim dir (`~/.local/share/nub/shims`) and its hardlink-to-nub entries,
//!   2. the shell-profile PATH block (a Rust port of `install.sh`'s mechanism),
//!   3. the which-style reachability report (Volta's `check_shim_reachable` idea),
//!   4. the PURE decision core — invoked name × pin state × first verb →
//!      run-pinned / refuse / fall-through,
//!   5. the PATH fall-through scan that skips the shim dir (the recursion guard,
//!      same shape as `node::discovery::which_node`'s `nub-node-shim-` skip).
//!
//! The shims live under the data dir (`~/.local/share/nub/shims`; see
//! [`resolve_shim_dir`]), NOT under `$XDG_CACHE_HOME/nub`: a shim is an installation the user opted into,
//! and wiping a cache must never silently remove entries their PATH points at.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::Pm;

// ---------------------------------------------------------------------------
// Shim names and the decision core
// ---------------------------------------------------------------------------

/// The binaries the shim dir intercepts — the PM-shaped names. `nub` itself is
/// NOT shimmed: it is already on PATH via `~/.nub/bin` and a `nub` argv0 is
/// dispatched by the existing `Argv0` machinery, not by this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShimName {
    Npm,
    Npx,
    Pnpm,
    Pnpx,
    Yarn,
    Yarnpkg,
}

impl ShimName {
    /// Parse an argv0 file stem (`npm`, `pnpx`; the CLI already strips `.exe`
    /// via `file_stem`). `None` means "not a PM shim name" — the caller falls
    /// back to the existing nub/nubx/node dispatch.
    pub fn parse(stem: &str) -> Option<Self> {
        Some(match stem {
            "npm" => Self::Npm,
            "npx" => Self::Npx,
            "pnpm" => Self::Pnpm,
            "pnpx" => Self::Pnpx,
            "yarn" => Self::Yarn,
            "yarnpkg" => Self::Yarnpkg,
            _ => return None,
        })
    }

    /// The binary name as invoked — what the PATH fall-through searches for.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Npx => "npx",
            Self::Pnpm => "pnpm",
            Self::Pnpx => "pnpx",
            Self::Yarn => "yarn",
            Self::Yarnpkg => "yarnpkg",
        }
    }

    /// The package this name belongs to, at the NAME level (yarn never resolves
    /// to [`Pm::YarnBerry`] here — Berry is a property of the *pin*, not of the
    /// invoked binary).
    pub fn pm(self) -> Pm {
        match self {
            Self::Npm | Self::Npx => Pm::Npm,
            Self::Pnpm | Self::Pnpx => Pm::Pnpm,
            Self::Yarn | Self::Yarnpkg => Pm::Yarn,
        }
    }

    /// The entry to pick from the package's `bin` MAP: `npx` lives in the npm
    /// package, `pnpx` in pnpm, `yarnpkg` in yarn — see [`sibling_bin`].
    pub fn bin_entry(self) -> &'static str {
        self.as_str()
    }

    /// `npx` / `pnpx` are runner binaries — transparent ALWAYS, whatever the
    /// first verb (corepack's allowlist shape; ratified 2026-06-09).
    fn always_transparent(self) -> bool {
        matches!(self, Self::Npx | Self::Pnpx)
    }
}

/// Verbs that bypass the strict agreement check for npm|pnpm|yarn alike —
/// `npm create vite` in a pnpm repo must work (corepack's allowlist shape).
/// Matched against the FIRST argv token verbatim; a flag before the verb
/// (`npm --yes create x`) is not recognized — strictness errs toward refusing.
const TRANSPARENT_VERBS: [&str; 4] = ["init", "create", "dlx", "exec"];

/// npm's registry and account verbs, aliases included: they talk to the
/// registry or the user's credentials and never touch the project's lockfile or
/// node_modules. Absent: `publish`/`pack`, which pack THIS project — npm leaves
/// pnpm's `workspace:` and `catalog:` specs unrewritten, so a cross-PM publish
/// ships a broken manifest — `version`/`pkg`, which write package.json, and
/// `star`, which npm 11 dropped: npm expands a unique prefix, so `npm star` is
/// now `npm start`. npm never runs a project script for an unknown name, so a
/// verb missing from an older npm (`trust`) only errors.
const NPM_REGISTRY_VERBS: [&str; 32] = [
    "access",
    "adduser",
    "author",
    "bugs",
    "deprecate",
    "dist-tag",
    "dist-tags",
    "docs",
    "find",
    "home",
    "info",
    "issues",
    "login",
    "logout",
    "ogr",
    "org",
    "owner",
    "ping",
    "profile",
    "repo",
    "s",
    "se",
    "search",
    "show",
    "team",
    "token",
    "trust",
    "undeprecate",
    "unpublish",
    "v",
    "view",
    "whoami",
];

/// The subset pnpm 8 through 11 all treat as builtins: 8–10 forward them to npm
/// (`pnpm/src/pnpm.ts`'s passthrough switch) and 11 implements them or rejects
/// them as not implemented. Unlike npm, pnpm runs a same-named package.json
/// script for a name it does not know, so a verb any of those majors lacks
/// (`author`, `find`, `org`) would run project code and stays strict.
const PNPM_REGISTRY_VERBS: [&str; 23] = [
    "access",
    "adduser",
    "bugs",
    "deprecate",
    "dist-tag",
    "docs",
    "info",
    "login",
    "logout",
    "owner",
    "ping",
    "profile",
    "repo",
    "s",
    "se",
    "search",
    "show",
    "team",
    "token",
    "unpublish",
    "v",
    "view",
    "whoami",
];

/// The opt-in marker `nub pm shim --route-installs` leaves in the shim dir.
/// While it is present, the `npm` shim runs the install verbs on nub's
/// engine ([`npm_install_route`]); every other invocation keeps the ratified
/// matrix above. A file rather than config so the opt-in lives and dies with
/// the shims: `nub pm unshim` removes the dir and the routing with it, and a
/// project checkout carries nothing.
pub const ROUTE_INSTALLS_MARKER: &str = ".route-installs";

/// Whether the shim dir carries the [`ROUTE_INSTALLS_MARKER`].
pub fn route_installs_enabled(shim_dir: &Path) -> bool {
    shim_dir.join(ROUTE_INSTALLS_MARKER).is_file()
}

/// Write or remove the [`ROUTE_INSTALLS_MARKER`]. Idempotent either way.
pub fn set_route_installs(shim_dir: &Path, on: bool) -> Result<()> {
    set_marker(shim_dir, ROUTE_INSTALLS_MARKER, on)
}

/// Marker for `--no-modify-path`: the shim install leaves shell config files
/// alone. Same reasoning as [`ROUTE_INSTALLS_MARKER`]: it lives in the shim dir,
/// so a re-run after `nub upgrade` keeps the choice without the flag, and an
/// unshim forgets it. Shared by the PM shims and the `node` shim, each in its
/// own dir.
pub const NO_MODIFY_PATH_MARKER: &str = ".no-modify-path";

/// Whether the shim install in `shim_dir` edits shell config files.
pub fn modify_path_enabled(shim_dir: &Path) -> bool {
    !shim_dir.join(NO_MODIFY_PATH_MARKER).is_file()
}

/// Record `--modify-path` (`on`) or `--no-modify-path` for `shim_dir`.
pub fn set_modify_path(shim_dir: &Path, on: bool) -> Result<()> {
    set_marker(shim_dir, NO_MODIFY_PATH_MARKER, !on)
}

fn set_marker(shim_dir: &Path, name: &str, present: bool) -> Result<()> {
    nub_host_guard::check_persistent_write(shim_dir, "shim directory")?;
    let marker = shim_dir.join(name);
    if present {
        std::fs::create_dir_all(shim_dir)
            .with_context(|| format!("creating shim dir {}", shim_dir.display()))?;
        std::fs::write(&marker, "").with_context(|| format!("writing {}", marker.display()))?;
    } else if marker.is_file() {
        std::fs::remove_file(&marker).with_context(|| format!("removing {}", marker.display()))?;
    }
    Ok(())
}

/// Which npm install verb the shim is routing: `ci` (frozen, node_modules
/// removed first — `nub ci`) or a bare `install` (the lockfile is updated on
/// drift — `nub install --no-frozen-lockfile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NpmInstallVerb {
    Ci,
    Install,
}

/// An `npm ci` / `npm install` the shim runs on nub's engine, with npm's
/// flags translated to the engine's knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NpmEngineInstall {
    pub verb: NpmInstallVerb,
    /// `--ignore-scripts[=bool]` as given on the command line; `None` when
    /// absent, so the caller can fall back to npm's config
    /// ([`npm_ignore_scripts_configured`]) — the command line outranks it.
    pub ignore_scripts: Option<bool>,
    /// Dev dependencies effectively omitted: `--omit=dev`, `--production`,
    /// `--only=prod`, or `NODE_ENV=production`, unless `--include=dev` or
    /// `--production=false` takes them back. npm also hands lifecycle
    /// scripts `NODE_ENV=production` exactly then.
    pub prod: bool,
    /// Optional dependencies effectively omitted: `--omit=optional`,
    /// `--no-optional`, `--optional=false`, unless `--include=optional`.
    pub no_optional: bool,
}

/// npm's boolean spellings: a bare flag is `true`, `=true`/`=1` and
/// `=false`/`=0` are explicit; anything else is not a boolean npm accepts
/// here, and the caller falls through.
fn npm_bool(value: Option<&str>) -> Option<bool> {
    match value {
        None | Some("true") | Some("1") => Some(true),
        Some("false") | Some("0") => Some(false),
        _ => None,
    }
}

/// Classify an `npm` argv for install routing. Pure over the argv, like
/// [`decide`]. `Some` only for the install verbs with no positional and no
/// flag outside the translated set below; anything else — `npm install
/// react`, `--legacy-peer-deps`, `--workspace`, `--prefix`, an unknown flag
/// or an unknown value — is `None`, and the caller hands the argv to the real
/// npm as it always did. Falling through on an unmapped flag costs the
/// speedup, never the result.
///
/// The dependency axis follows npm's own contract: `--omit` and
/// `--include` accumulate, `include` wins over `omit` whatever the order,
/// `NODE_ENV=production` is an ambient `omit=dev` that `--include=dev` or
/// `--production=false` overrides, and `omit=peer` is not something the
/// engine does, so it falls through. Ignored, because they shape npm's
/// output or its own cache rather than the tree: `--audit`, `--fund`,
/// `--prefer-offline`, `--loglevel`, `--silent`, `--quiet`, `-s`, `-q`,
/// `-d`/`-dd`/`-ddd`, `--progress`, `--color`, `--foreground-scripts`.
pub fn npm_install_route(args: &[String], node_env_production: bool) -> Option<NpmEngineInstall> {
    let mut verb: Option<NpmInstallVerb> = None;
    let mut ignore_scripts: Option<bool> = None;
    let (mut omit_dev, mut include_dev) = (node_env_production, false);
    let (mut omit_optional, mut include_optional) = (false, false);
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, value) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg, None),
        };
        // `--omit dev` and `--loglevel warn`: the value as the next token
        // when it was not attached.
        let take_value = |i: &mut usize| -> Option<String> {
            match value {
                Some(v) => Some(v.to_string()),
                None => {
                    *i += 1;
                    args.get(*i).cloned()
                }
            }
        };
        match flag {
            "--ignore-scripts" => ignore_scripts = Some(npm_bool(value)?),
            "--production" | "--prod" => {
                if npm_bool(value)? {
                    omit_dev = true;
                } else {
                    include_dev = true;
                }
            }
            "--only" => match take_value(&mut i)?.as_str() {
                "prod" | "production" => omit_dev = true,
                _ => return None,
            },
            "--omit" => match take_value(&mut i)?.as_str() {
                "dev" => omit_dev = true,
                "optional" => omit_optional = true,
                _ => return None,
            },
            "--include" => match take_value(&mut i)?.as_str() {
                "dev" => include_dev = true,
                "optional" => include_optional = true,
                "prod" => {}
                _ => return None,
            },
            "--no-optional" => omit_optional = true,
            "--optional" => {
                if npm_bool(value)? {
                    include_optional = true;
                } else {
                    omit_optional = true;
                }
            }
            "--audit" | "--fund" | "--prefer-offline" | "--progress" | "--foreground-scripts" => {
                npm_bool(value)?;
            }
            "--loglevel" => {
                take_value(&mut i)?;
            }
            "--no-audit" | "--no-fund" | "--silent" | "--quiet" | "-s" | "-q" | "-d" | "-dd"
            | "-ddd" | "--no-progress" | "--color" | "--no-color" => {}
            _ if flag.starts_with('-') => return None,
            // npm's own alias table for the two verbs, `lib/utils/cmd-list.js`
            // (npm 12.0.2) — the misspellings are npm's, not ours.
            "ci" | "clean-install" | "ic" | "install-clean" | "isntall-clean" if verb.is_none() => {
                verb = Some(NpmInstallVerb::Ci);
            }
            "install" | "add" | "i" | "in" | "ins" | "inst" | "insta" | "instal" | "isnt"
            | "isnta" | "isntal" | "isntall"
                if verb.is_none() =>
            {
                verb = Some(NpmInstallVerb::Install)
            }
            // A second positional is a package spec (`npm install react`) or
            // a verb that is not an install.
            _ => return None,
        }
        i += 1;
    }
    Some(NpmEngineInstall {
        verb: verb?,
        ignore_scripts,
        prod: omit_dev && !include_dev,
        no_optional: omit_optional && !include_optional,
    })
}

/// npm's effective `ignore-scripts` outside the command line: the
/// environment (`npm_config_ignore_scripts`, any letter case, as npm reads
/// it) outranks the project `.npmrc`, which outranks the user's. A routed
/// install honors it because npm would have, and the routed path otherwise
/// runs every build script.
pub fn npm_ignore_scripts_configured(project_root: &Path) -> bool {
    // `vars_os`: `std::env::vars` panics on any non-UTF-8 variable in the
    // environment, whatever its name.
    if let Some((_, v)) = std::env::vars_os().find(|(k, _)| {
        k.to_str()
            .is_some_and(|k| k.eq_ignore_ascii_case("npm_config_ignore_scripts"))
    }) {
        return v.to_str().is_some_and(|v| matches!(v.trim(), "true" | "1"));
    }
    crate::workspace::scripts::npmrc_value(project_root, "ignore-scripts")
        .is_some_and(|v| matches!(v.as_str(), "true" | "1"))
}

/// Whether this shim invocation was spawned by an already-running package
/// manager (a nested call), versus typed by the user at a shell (a top-level
/// call). Decides whether a NAME-MISMATCH is a hard refusal (top-level — the
/// user can fix their command) or a silent fall-through (nested — a lifecycle
/// script three layers down invoked a different PM, and refusing would break an
/// install the user never directly issued).
///
/// The signal is `npm_config_user_agent` / `npm_execpath` in the environment:
/// every package manager sets `npm_config_user_agent` for the children it
/// spawns (it is THE ecosystem-standard "a PM is running above me" marker — what
/// `ni` / `package-manager-detector` read), so its presence means we were spawned
/// by a running PM, not invoked from a bare shell. This is brand-safe: it is an
/// `npm_*` variable the npm ecosystem owns, never a `NUB_*` sentinel of our own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nesting {
    /// No `npm_config_user_agent`/`npm_execpath` in the environment — the user
    /// typed `pnpm`/`npm`/`yarn` at a shell. Full strict refusal applies.
    TopLevel,
    /// A running PM set `npm_config_user_agent`/`npm_execpath` — we are a child
    /// of an install in progress. A name mismatch falls through instead of
    /// refusing, so a `pnpm` postinstall that shells out to `npm` is not broken.
    Nested,
}

impl Nesting {
    /// Read the nesting context from an env-var lookup. `getenv("npm_config_user_agent")`
    /// or `getenv("npm_execpath")` being present (and non-empty) ⇒ [`Nesting::Nested`].
    /// Pure over the lookup so the decision core stays testable without touching
    /// the process environment.
    pub fn from_env(mut getenv: impl FnMut(&str) -> Option<String>) -> Self {
        let mut present = |k: &str| getenv(k).is_some_and(|v| !v.is_empty());
        if present("npm_config_user_agent") || present("npm_execpath") {
            Self::Nested
        } else {
            Self::TopLevel
        }
    }
}

/// Where a project's PM pin came from — named in the refusal message so the
/// user knows which file to look at. The caller derives this when it resolves
/// the pin (`resolve::committed_yarn_path` → [`PinProvenance::YarnPath`]; else
/// which manifest field carried it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinProvenance {
    /// `package.json#packageManager` (the corepack field).
    PackageManagerField,
    /// `package.json#devEngines.packageManager`.
    DevEngines,
    /// `.yarnrc.yml`'s `yarnPath:` — a committed Berry release.
    YarnPath,
}

impl fmt::Display for PinProvenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PackageManagerField => "package.json#packageManager",
            Self::DevEngines => "package.json#devEngines.packageManager",
            Self::YarnPath => ".yarnrc.yml#yarnPath",
        })
    }
}

/// The project's pin state, as the caller resolved it (workspace root —
/// `resolve::resolve_target`). A committed `yarnPath` project is
/// `Pinned { pm: YarnBerry, provenance: YarnPath }`. A pin naming an
/// out-of-scope manager (bun) resolves as unpinned at the resolve layer
/// (warned there), so it is `Unpinned` here and falls through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinState {
    Unpinned,
    Pinned {
        pm: Pm,
        provenance: PinProvenance,
    },
    /// The project pins nub itself (`packageManager: "nub@…"` /
    /// `devEngines.packageManager` naming nub) — nub IS the active manager
    /// here. A foreign-PM shim invocation must refuse and redirect to `nub`,
    /// never provision a competing PM (the resolve layer can't classify `nub`
    /// as a [`Pm`] — nub doesn't provision itself — so the shim carries this
    /// state directly).
    NubPinned {
        provenance: PinProvenance,
    },
}

/// What the shim does with an invocation — decision 1's matrix, encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShimDecision {
    /// Name match: provision the pinned PM (cache-first) and exec `bin_entry`
    /// from its bin map under the PROJECT's Node. Same-PM version drift never
    /// refuses — running the pinned version IS the shim's job. A committed
    /// `yarnPath` release (the resolved target, not `pm`) is exec'd instead of
    /// provisioning.
    RunPinned { pm: Pm, bin_entry: &'static str },
    /// Strict by default: a non-transparent invocation of the WRONG PM in a
    /// pinned project exits nonzero, naming the pinned PM + its provenance and
    /// the command to paste (message text is the CLI's).
    Refuse {
        pinned_pm: Pm,
        provenance: PinProvenance,
    },
    /// The project pins nub itself: a foreign-PM shim invocation exits nonzero,
    /// telling the user to run `nub` instead (`nub install`, …). Distinct from
    /// [`Self::Refuse`] because the redirect is to nub, not to a sibling PM, and
    /// nub never provisions a competing manager just to have it reject the pin.
    RefuseNubPinned { provenance: PinProvenance },
    /// Transparent or unpinned: search PATH past the shim dir for the invoked
    /// binary ([`find_system_pm`]) and exec it; on a PATH miss provision a
    /// dynamic default of the INVOKED PM (`lockfile_version::infer`, else the
    /// registry's `latest`), announced on stderr. NEVER the pinned PM, never a
    /// baked version, and the shim never writes a pin.
    FallThrough { invoked: ShimName },
}

/// Classify one shim invocation. Pure — the unit-tested heart of the shim.
///
/// The matrix (ratified 2026-06-09, do not re-litigate):
///   - unpinned → fall through, always (transparency is irrelevant);
///   - pinned + name match → run pinned, always (a transparent verb in a
///     MATCHED project still runs the pin — `pnpm dlx` in a pnpm repo uses the
///     pinned pnpm). Nesting is irrelevant here: a same-PM nested call still
///     runs the pin, exactly as a top-level one does;
///   - pinned + name mismatch → refuse, UNLESS transparent (`npx`/`pnpx`
///     binaries, or a first-token verb in [`TRANSPARENT_VERBS`]) → fall
///     through to the system PM on PATH, NOT the pinned PM;
///   - pinned + name mismatch + [`Nesting::Nested`] → fall through, NOT refuse:
///     a running PM spawned this (a lifecycle script invoking a different PM),
///     so refusing would break an install the user never directly typed. Only a
///     TOP-LEVEL mismatch — one the user can actually fix — stays strict;
///   - pinned + name mismatch + `global` → fall through, NOT refuse (2026-06-26):
///     a GLOBAL op (`npm install -g`, `yarn global add`, `npm ls -g`) targets the
///     user's global prefix and never the project's lockfile/node_modules, so the
///     refusal's whole rationale ("a competing lockfile and node_modules here")
///     does not apply. The project pin is project-scoped; a global op is not.
///     `global` is computed from the argv by [`is_global_invocation`];
///   - pinned + name mismatch + a registry or account verb (`npm login`,
///     `npm whoami`, `npm view`) → fall through (2026-10-21), for the same
///     reason: it talks to the registry, never to this project's dependency
///     tree. The caller folds [`is_registry_invocation`] into `outside_project`
///     alongside `global`.
pub fn decide(
    invoked: ShimName,
    pin: &PinState,
    first_arg: Option<&str>,
    nesting: Nesting,
    outside_project: bool,
) -> ShimDecision {
    // A nub-pinned project: nub is the manager. Foreign-PM shims refuse and
    // redirect to nub, with the same transparent/nested/outside-project escapes
    // a sibling-PM mismatch gets (a `npm create vite`, a nested lifecycle call,
    // a global install or an `npm login` still reaches the system PM).
    if let PinState::NubPinned { provenance } = pin {
        let transparent = invoked.always_transparent()
            || first_arg.is_some_and(|verb| TRANSPARENT_VERBS.contains(&verb));
        return if transparent || nesting == Nesting::Nested || outside_project {
            ShimDecision::FallThrough { invoked }
        } else {
            ShimDecision::RefuseNubPinned {
                provenance: *provenance,
            }
        };
    }
    let PinState::Pinned {
        pm: pinned,
        provenance,
    } = pin
    else {
        return ShimDecision::FallThrough { invoked };
    };
    if same_pm_name(invoked.pm(), *pinned) {
        return ShimDecision::RunPinned {
            pm: *pinned,
            bin_entry: invoked.bin_entry(),
        };
    }
    // A name mismatch: transparent verbs always escape; a NESTED invocation
    // (spawned by a running PM, e.g. a pnpm postinstall calling `npm`) escapes
    // too — refusing there breaks an install the user issued at one layer up,
    // never typed `npm` for, and can't fix from the failing command; an op
    // OUTSIDE the project escapes too — a global op writes the global prefix, a
    // registry verb the registry. Only a top-level, non-transparent,
    // project-scoped mismatch stays strict.
    let transparent = invoked.always_transparent()
        || first_arg.is_some_and(|verb| TRANSPARENT_VERBS.contains(&verb));
    if transparent || nesting == Nesting::Nested || outside_project {
        ShimDecision::FallThrough { invoked }
    } else {
        ShimDecision::Refuse {
            pinned_pm: *pinned,
            provenance: *provenance,
        }
    }
}

/// Whether this shim invocation targets the user's GLOBAL prefix rather than the
/// current project — `npm install -g`, `pnpm add --global`, `yarn global add`,
/// `npm ls -g`, … A global op writes the global prefix and NEVER the project's
/// lockfile or node_modules, so the cross-PM project-pin refusal — whose entire
/// rationale is "a different package manager here would write a competing
/// lockfile and node_modules" — does not apply to it; [`decide`] lets a global
/// mismatch fall through to the system PM instead of refusing. Pure over the
/// argv (no env / FS), matching the rest of the decision core.
pub fn is_global_invocation(invoked: ShimName, args: &[String]) -> bool {
    match invoked {
        // npm / pnpm (and their npx/pnpx runners) spell global as the `-g` /
        // `--global` boolean flag, placeable anywhere in the command (`npm -g
        // ls`, `npm install -g <pkg>`). A `--` separator ends option parsing —
        // everything after is a literal operand (`npm install -- -g` installs a
        // package literally named `-g`), so the flag is only honored before it.
        // Match the BARE flag only — never a `--global=<val>` form: nopt accepts
        // `--global=false` as an explicit LOCAL install, and treating that as
        // global would wrongly bypass the refusal (a dangerous false positive).
        // `--global=true` becoming a harmless false-negative is the safe trade.
        ShimName::Npm | ShimName::Npx | ShimName::Pnpm | ShimName::Pnpx => args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| matches!(a.as_str(), "-g" | "--global")),
        // yarn classic spells global as a `global` SUBCOMMAND (`yarn global
        // add`); it has no `-g` flag, and Berry dropped global entirely. Only
        // the FIRST token counts — a later `global` is an operand.
        ShimName::Yarn | ShimName::Yarnpkg => args.first().is_some_and(|a| a == "global"),
    }
}

/// Whether this shim invocation is a registry or account command — `npm login`,
/// `npm whoami`, `pnpm view react` — which reads and writes the registry and
/// the user's credentials, never this project's lockfile or node_modules. Like
/// [`is_global_invocation`], it lets a mismatch fall through: refusing
/// `npm login` in a pnpm project only to suggest `pnpm login`, which pnpm 10
/// hands straight back to npm, guards nothing. Matched on the first argv token
/// verbatim, as [`TRANSPARENT_VERBS`] is, so a flag before the verb or an
/// abbreviation npm would expand (`npm whoa`) still refuses. yarn is never a
/// registry invocation: classic and Berry each run a project script for the
/// other's registry syntax (`yarn login` vs `yarn npm login`), and the shim
/// cannot tell which one the system yarn is.
pub fn is_registry_invocation(invoked: ShimName, args: &[String]) -> bool {
    let Some(verb) = args.first().map(String::as_str) else {
        return false;
    };
    match invoked {
        ShimName::Npm => NPM_REGISTRY_VERBS.contains(&verb),
        ShimName::Pnpm => PNPM_REGISTRY_VERBS.contains(&verb),
        // The runner binaries are transparent already.
        ShimName::Npx | ShimName::Pnpx | ShimName::Yarn | ShimName::Yarnpkg => false,
    }
}

/// NAME-level PM equality: classic yarn and Berry are both "yarn" — the
/// agreement check keys on the printed name, never the classic/Berry split.
fn same_pm_name(a: Pm, b: Pm) -> bool {
    let yarn = |pm| matches!(pm, Pm::Yarn | Pm::YarnBerry);
    a == b || (yarn(a) && yarn(b))
}

/// Verbs that exist on `npm` but have NO equivalent of the same name on the
/// target PM — suggesting `<pm> <verb>` for these would propose a command that
/// errors. The canonical case is `ci`: npm-only (pnpm uses `install
/// --frozen-lockfile`, yarn `install --immutable`), so `pnpm ci` / `yarn ci`
/// are not real commands. We deliberately keep this list to the verbs we are
/// CERTAIN diverge rather than trying to enumerate every PM's full surface — a
/// false "unsupported" only costs a slightly less specific suggestion, while a
/// false "supported" reintroduces the bug (a redirect to a command that fails).
fn verb_absent_on(pinned: Pm, verb: &str) -> bool {
    match pinned {
        // pnpm and yarn have no `ci`; npm and (defensively) anything else do.
        Pm::Pnpm | Pm::Yarn | Pm::YarnBerry => verb == "ci",
        Pm::Npm => false,
    }
}

/// What the refusal should tell the user to run instead. The redirect must never
/// invent a verb the pinned PM lacks (the bug: a blind `<pm> <args…>` swap that
/// suggested `pnpm ci`). The rule:
///   - empty argv, or a first token that is a flag, not a verb (`npm --version`)
///     → `None`: there is no command to honestly redirect, and echoing argv back
///     produced nonsense advice ("run instead: pnpm --version") for a read-only
///     invocation — the caller drops its "run instead" line entirely;
///   - a first verb the pinned PM also implements → the project PM with the SAME
///     verb and its remaining args (`pnpm install react`);
///   - a first verb the pinned PM does NOT implement → just `use <pinned-pm>`,
///     with no synthesized verb mapping (`pnpm ci` → "use pnpm").
///
/// Returns the redirect TEXT (without the surrounding message framing) so the
/// CLI owns the prose and this stays a pure, unit-testable decision.
pub fn safe_redirect(pinned: Pm, args: &[String]) -> Option<String> {
    let verb = args.first().filter(|a| !a.starts_with('-'))?;
    Some(if verb_absent_on(pinned, verb) {
        // No honest same-verb suggestion exists — don't fabricate one.
        format!("use {pinned}")
    } else {
        format!("{pinned} {}", args.join(" "))
    })
}

// ---------------------------------------------------------------------------
// Shim dir management
// ---------------------------------------------------------------------------

/// The PM names the shim dir intercepts — also the set [`install_shims`] links
/// and the reachability-check set. `nub` itself is deliberately NOT shimmed:
/// `install.sh` already puts `~/.nub/bin/nub` on PATH, and a `nub` argv0 is
/// dispatched by [`Argv0`](../../../nub_cli/cli/enum.Argv0.html) regardless of
/// the shim dir, so a `nub` hardlink in the shim dir intercepts nothing.
const PM_SHIM_NAMES: [&str; 6] = ["npm", "npx", "pnpm", "pnpx", "yarn", "yarnpkg"];

/// Everything [`install_shims`] links — the six PM names. Kept as a named alias
/// of [`PM_SHIM_NAMES`] so the install/report path reads as "the full shim set"
/// while the reachability path reads as "the PM set"; they are now identical.
pub const SHIM_NAMES: [&str; 6] = PM_SHIM_NAMES;

/// `$XDG_DATA_HOME/nub/shims`, else `%LOCALAPPDATA%\nub\shims` on Windows, else
/// `~/.local/share/nub/shims` — see [`resolve_shim_dir`] for the one rule.
pub fn shim_dir() -> Result<PathBuf> {
    let home = dirs_next::home_dir()
        .context("cannot locate the home directory for the package-manager shims")?;
    Ok(resolve_shim_dir(
        &home,
        xdg_data_home().as_deref(),
        local_app_data().as_deref(),
        SHIMS_LEAF,
    ))
}

/// Every directory an `unshim` must clear, not just the one [`resolve_shim_dir`]
/// picks right now.
///
/// Removal cannot use the resolution rule. Resolution answers "where do shims go
/// for THIS process", and it depends on `XDG_DATA_HOME` — so a user who installed
/// with the variable set and unshimmed from a shell without it got "already gone"
/// and kept six orphaned shim binaries on disk, with the PATH line stripped so
/// nothing pointed at them any more. Sweeping every candidate makes the removal
/// idempotent under either root, and under a change of root between the two runs.
///
/// The one case this still cannot cover is a CUSTOM `XDG_DATA_HOME` that is unset
/// by the time unshim runs: that path is unknowable, so the XDG default is
/// included as the best available guess. In practice the variable is exported
/// from the user's own profile and is set in both runs.
pub fn shim_dirs_for_removal(
    home: &Path,
    xdg_data: Option<&Path>,
    local_app_data: Option<&Path>,
    leaf: &str,
) -> Vec<PathBuf> {
    let mut dirs = vec![resolve_shim_dir(home, xdg_data, local_app_data, leaf)];
    for candidate in [
        // The PRE-MOVE location. An unshim has to clean up an install made before
        // the shim dir moved, or those binaries stay on disk forever with their
        // PATH line stripped.
        legacy_shim_dir(home, leaf),
        // The XDG default, for a custom XDG_DATA_HOME that was set at install and
        // is unset now — the resolution above cannot name that path.
        home.join(".local").join("share").join("nub").join(leaf),
    ] {
        if !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

/// [`shim_dirs_for_removal`] for the PM shims, with the environment read.
pub fn pm_shim_dirs_for_removal() -> Result<Vec<PathBuf>> {
    let home = dirs_next::home_dir()
        .context("cannot locate the home directory for the package-manager shims")?;
    Ok(shim_dirs_for_removal(
        &home,
        xdg_data_home().as_deref(),
        local_app_data().as_deref(),
        SHIMS_LEAF,
    ))
}

/// The `<leaf>` basename for each shim family.
pub(crate) const SHIMS_LEAF: &str = "shims";

/// [`SHIMS_LEAF`] for callers outside this crate (the CLI's migration path).
pub const SHIMS_LEAF_PUBLIC: &str = SHIMS_LEAF;

/// `$XDG_DATA_HOME`, ignoring an empty value the way every other XDG read here
/// does (an exported-but-empty variable means "unset", not "the root").
///
/// Read on EVERY platform, deliberately. An explicitly-set `XDG_DATA_HOME` wins
/// on Windows too, matching `node::discovery::cache_dir` ("an explicit
/// `XDG_CACHE_HOME` still wins everywhere"), `pm_engine::nub_data_dir_from`, and
/// the tools nub sits beside — pnpm's `getDataDir` reads it above its
/// darwin/win32 switch, and corepack reads `XDG_CACHE_HOME` above `LOCALAPPDATA`.
/// The platform only ever supplies the FALLBACK default.
pub(crate) fn xdg_data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `%LOCALAPPDATA%`, the Windows fallback default when no XDG variable is set.
pub(crate) fn local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Where a shim family lives, with the environment made explicit (the testable
/// body of [`shim_dir`] / [`crate::node::shim::node_shim_dir`]).
///
/// ONE rule, in the shape every comparable tool uses — explicit XDG first, then
/// the platform default:
///
/// 1. `$XDG_DATA_HOME/nub/<leaf>` when that variable is set, on any platform
/// 2. `%LOCALAPPDATA%\nub\<leaf>` on Windows
/// 3. `~/.local/share/nub/<leaf>` everywhere else
///
/// There is deliberately NO "keep an existing `~/.nub/<leaf>` if you find one"
/// branch. That rule bought migration-freedom and cost a permanent second
/// location every consumer had to know about — two PATH-block variants, a
/// widened strip marker, multi-candidate removal, and a dual sweep in three
/// installers. nub is pre-1.0 and takes breaking changes between minor versions,
/// so the shim dir MOVES once and the install path migrates it
/// ([`legacy_shim_dir`]) instead of the codebase carrying both forever.
///
/// macOS gets `~/.local/share`, not `~/Library`: nub already puts its cache in
/// `~/.cache/nub` and its config in `~/.config/nub` on every unix, and uv and
/// mise do the same. pnpm is the outlier here, not us.
pub(crate) fn resolve_shim_dir(
    home: &Path,
    xdg_data: Option<&Path>,
    local_app_data: Option<&Path>,
    leaf: &str,
) -> PathBuf {
    if let Some(xdg) = xdg_data {
        return xdg.join("nub").join(leaf);
    }
    if cfg!(windows)
        && let Some(local) = local_app_data
    {
        return local.join("nub").join(leaf);
    }
    home.join(".local").join("share").join("nub").join(leaf)
}

/// The pre-move `~/.nub/<leaf>` location. Retained ONLY so the install path can
/// migrate it and the removal sweep can still clean it up; nothing resolves here
/// any more.
pub(crate) fn legacy_shim_dir(home: &Path, leaf: &str) -> PathBuf {
    home.join(".nub").join(leaf)
}

/// What happened to one shim entry during [`install_shims`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShimAction {
    /// The name did not exist — a fresh link was created.
    Created,
    /// An existing entry pointed at OTHER bytes (a pre-upgrade nub, a stray
    /// file) and was replaced — the post-`nub upgrade` re-link story.
    Relinked,
    /// Already a hardlink of these bytes (same device + inode) — left in place.
    Current,
}

/// One installed shim entry, for the CLI's "created/refreshed" report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledShim {
    pub name: &'static str,
    pub path: PathBuf,
    pub action: ShimAction,
    /// The hardlink failed (shim dir on a different filesystem than the
    /// binary) and a full copy landed instead — costs one binary of disk.
    pub copied: bool,
}

/// How long a shim-dir lockfile may sit before it's deemed stale and stolen —
/// the holder crashed or was killed between create and cleanup. Install/remove
/// is a handful of `link`/`unlink` syscalls (sub-millisecond); 30s is orders of
/// magnitude past the longest honest hold, so stealing it can only happen after
/// a real abandonment, never mid-operation.
const LOCK_STALE: std::time::Duration = std::time::Duration::from_secs(30);

/// A best-effort advisory lock on the shim dir, held for the duration of an
/// install/remove. Created `O_EXCL` so exactly one creator wins the race; a
/// lockfile older than [`LOCK_STALE`] is stolen (the previous holder died). The
/// guard removes the file on drop. Lives at `<dir>.lock` in the shim dir's
/// parent (created first) so it also covers the shim dir's own
/// `create_dir_all` / `remove_dir_all`.
///
/// What it closes: `nub pm shim`'s remove-then-link is NOT atomic per entry
/// ([`install_shims_into`]'s documented ENOENT window). A re-link (e.g. the
/// `nub upgrade` post-swap re-link) racing a parallel `pnpm -r` shim storm —
/// many children exec'ing the same shim names while one process rewrites them —
/// could otherwise catch an entry mid-swap. Serializing every install/remove on
/// this lock means at most one process is rewriting the dir at a time, so a
/// concurrent re-link can't interleave with another's remove-then-link. It does
/// NOT make a single entry's swap atomic against a *reader* exec'ing that exact
/// name — that window (microseconds, documented on [`install_shims_into`])
/// stands; the lock only serializes WRITERS against each other.
struct ShimLock {
    path: PathBuf,
}

impl ShimLock {
    /// Acquire the lock for `dir`. Best-effort: if every attempt fails for a
    /// reason other than "already held" (e.g. a read-only parent), proceed
    /// UNLOCKED rather than blocking a legitimate install — the lock is a
    /// race-narrowing convenience, not a correctness gate. `None` = proceeding
    /// without a held lock; `Some(guard)` = held, released on drop.
    fn acquire(dir: &Path) -> Option<Self> {
        let parent = dir.parent()?;
        // The parent must exist to hold the lockfile; this also pre-creates it
        // for the install path's own create_dir_all.
        std::fs::create_dir_all(parent).ok()?;
        let path = parent.join(format!(
            "{}.lock",
            dir.file_name().unwrap_or_default().to_string_lossy()
        ));
        // Spin for up to LOCK_STALE: a live holder finishes in sub-ms, so a
        // wait this long means the holder is gone — steal and retry once.
        let deadline = std::time::Instant::now() + LOCK_STALE;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true) // O_EXCL: exactly one creator wins
                .open(&path)
            {
                Ok(_) => return Some(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Steal a stale lock (holder died mid-operation). Re-read
                    // the mtime each iteration so a freshly-touched lock isn't
                    // stolen out from under a live holder.
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .map(|t| t.elapsed().unwrap_or_default() > LOCK_STALE)
                        .unwrap_or(true);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    if std::time::Instant::now() > deadline {
                        // Waited a full stale-window for a lock that keeps
                        // looking fresh — proceed unlocked rather than hang.
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                // Any other error (read-only parent, etc.): give up on locking
                // and let the caller proceed — the lock is best-effort.
                Err(_) => return None,
            }
        }
    }
}

impl Drop for ShimLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Populate [`shim_dir`] with hardlinks to `nub_binary` under every
/// [`SHIM_NAMES`] entry. Idempotent — re-running re-links, which is also how
/// shims are refreshed after `nub upgrade` (the upgrade writes a new inode, so
/// the old links keep the old bytes until re-linked).
pub fn install_shims(nub_binary: &Path) -> Result<Vec<InstalledShim>> {
    install_shims_into(&shim_dir()?, nub_binary)
}

/// Clear a pre-move `~/.nub/<leaf>` install, if one is there.
///
/// The shim dir moved out of `~/.nub` (see [`resolve_shim_dir`]). Installing
/// without clearing the old one leaves TWO shim dirs on PATH: the stale one
/// still shadows `npm`/`pnpm`/`yarn`, still points at the pre-upgrade binary,
/// and — because it sits earlier in PATH for anyone whose profile carries both
/// blocks — wins. Removing it is what makes the move a migration rather than a
/// silent duplicate.
///
/// Returns the dir if it removed one, so the CLI can tell the user their shims
/// moved. Best-effort on the profile block: the dir is what shadows commands.
pub fn migrate_legacy_shim_dir(home: &Path, leaf: &str) -> Result<Option<PathBuf>> {
    let legacy = legacy_shim_dir(home, leaf);
    if !legacy.exists() {
        return Ok(None);
    }
    remove_shims_from(&legacy)?;
    Ok(Some(legacy))
}

/// [`install_shims`] with an explicit target dir (the testable body).
///
/// Replacement is remove-then-link, NOT atomic: between the two syscalls a
/// concurrent exec of that shim name fails ENOENT. The window is microseconds,
/// re-linking is a rare explicit action, and a rename-based swap would need a
/// staging link with its own failure modes — documented risk over doubled
/// complexity. The same-inode check skips the window entirely when the entry
/// is already current. The Windows naming/dispatch of this body runs on the
/// windows-latest CI leg (nub-cli's `pm_shim_windows.rs`); what that leg does
/// NOT cover: replacing a RUNNING shim `.exe` fails (the OS locks executing
/// images) — still unverified, no test swaps a live image.
pub fn install_shims_into(dir: &Path, nub_binary: &Path) -> Result<Vec<InstalledShim>> {
    install_named_shims(dir, &SHIM_NAMES, nub_binary)
}

/// Link an explicit set of names in `dir` to `nub_binary` — the generalized body
/// of [`install_shims_into`]. The PM shim installs all six [`SHIM_NAMES`]; the
/// persistent `node` shim (`crate::node::shim`) installs the single `["node"]`
/// through the SAME lock + hardlink-then-copy + same-inode-idempotency path.
pub(crate) fn install_named_shims(
    dir: &Path,
    names: &[&'static str],
    nub_binary: &Path,
) -> Result<Vec<InstalledShim>> {
    // Before the lock: acquiring it already creates the parent directory.
    nub_host_guard::check_persistent_write(dir, "shim directory")?;
    // Serialize concurrent writers (a re-link racing a `pnpm -r` shim storm) on
    // a best-effort advisory lock — see [`ShimLock`]. Held until this returns.
    let _lock = ShimLock::acquire(dir);
    std::fs::create_dir_all(dir).with_context(|| format!("creating shim dir {}", dir.display()))?;
    let mut report = Vec::with_capacity(names.len());
    for name in names.iter().copied() {
        let target = dir.join(shim_file_name(name));
        // Already a hardlink of these exact bytes (same device + inode) — leave
        // it in place and skip the remove-then-link window entirely. This is the
        // common idempotent re-run / `nub upgrade` no-op-entry case.
        if same_file(nub_binary, &target) {
            report.push(InstalledShim {
                name,
                path: target,
                action: ShimAction::Current,
                copied: false,
            });
            continue;
        }
        let existed = target.symlink_metadata().is_ok();
        if existed {
            std::fs::remove_file(&target)
                .with_context(|| format!("removing stale shim {}", target.display()))?;
        }
        // Hardlink first (zero disk, signature travels); copy across
        // filesystems. `fs::copy` carries the source's permission bits on
        // Unix, so a copied shim stays executable.
        let copied = match std::fs::hard_link(nub_binary, &target) {
            Ok(()) => false,
            Err(_) => {
                std::fs::copy(nub_binary, &target)
                    .map(|_| ())
                    .with_context(|| {
                        format!(
                            "linking {} -> {} (tried hard_link, then copy)",
                            target.display(),
                            nub_binary.display()
                        )
                    })?;
                true
            }
        };
        report.push(InstalledShim {
            name,
            path: target,
            action: if existed {
                ShimAction::Relinked
            } else {
                ShimAction::Created
            },
            copied,
        });
    }
    Ok(report)
}

/// Delete the shim dirs. Removing the dir that holds the RUNNING nub hardlink is
/// fine on Unix — the inode outlives its last name for as long as the process
/// runs.
///
/// Returns the directories actually removed (empty = already clean), so the CLI
/// can name them (an XDG
/// install unshimmed from a shell without the variable would otherwise be
/// reported as "already gone" while its binaries stayed on disk — see
/// [`shim_dirs_for_removal`]).
pub fn remove_shims() -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for dir in pm_shim_dirs_for_removal()? {
        // An absent candidate is a no-op that creates nothing — `remove_shims_from`
        // returns before taking the lock, which is what stops the sweep
        // materializing a root the user never installed into.
        if remove_shims_from(&dir)? {
            removed.push(dir);
        }
    }
    Ok(removed)
}

/// Remove one shim dir. The testable seam under [`remove_shims`], which sweeps
/// several candidate roots through this.
pub(crate) fn remove_shims_from(dir: &Path) -> Result<bool> {
    // An absent dir returns BEFORE the lock, and that ordering is the whole
    // point: `ShimLock::acquire` does `create_dir_all(parent)`, so locking a
    // candidate root the user never installed into would MATERIALIZE it — an
    // unshim on a clean home used to leave `~/.local/share/nub/` behind. The
    // check lives here rather than in the two sweeps that call this, so they
    // cannot drift apart on it. Semantics are unchanged: `remove_dir_all`
    // already mapped NotFound to `Ok(false)`.
    if !dir.exists() {
        return Ok(false);
    }
    nub_host_guard::check_persistent_write(dir, "shim directory")?;
    // Same writer-serializing lock as [`install_shims_into`]: an `unshim`
    // racing a re-link must not remove the dir mid-link. Held until return.
    let _lock = ShimLock::acquire(dir);
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing shim dir {}", dir.display())),
    }
}

/// `pnpm` on Unix, `pnpm.exe` on Windows (same shape as the node shim's A-WIN2
/// hardlink in `node::spawn::setup_path_shim`).
fn shim_file_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Same underlying file? Unix compares device + inode (so an already-linked
/// shim is recognized whatever path it's reached by); Windows falls back to
/// canonical-path equality (good enough for the self-link guard).
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (a.metadata(), b.metadata()) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        match (a.canonicalize(), b.canonicalize()) {
            (Ok(ca), Ok(cb)) => ca == cb,
            _ => false,
        }
    }
}

/// Whether `dir` sits on a filesystem mounted `noexec` — there the shims
/// install cleanly (linking is allowed) and then EVERY invocation dies with a
/// bare "Permission denied" (the kernel refuses the exec). The CLI probes this
/// once after [`install_shims`] and warns naming the dir and the fix, instead
/// of letting every later `pnpm`/`npm` call fail cryptically.
///
/// Mechanism: the filesystem-stat mount-flag word — cheap (one syscall) and
/// direct, where the plausible alternatives both fail: access(2)/`X_OK` PASSES
/// on a noexec mount (it checks permission bits, not mount flags), and actually
/// exec'ing a probe binary costs a spawn per install. The flag word differs
/// per OS — note the same bit value means different things on each:
///   - **macOS**: statfs(2)'s `f_flags` (u32) carries the BSD `MNT_*` mount
///     flags — `MNT_NOEXEC` is 0x4. (macOS statvfs exposes only
///     RDONLY/NOSUID, so statfs is the only road here.)
///   - **Linux**: statvfs(3)'s `f_flag` (`c_ulong`) carries the `ST_*` flags —
///     `ST_NOEXEC` is 0x8, a DIFFERENT bit than the BSD value. statvfs is the
///     glibc/musl-portable surface (libc's raw `statfs` struct doesn't expose
///     `f_flags` on every Linux target — aarch64-gnu lacks it — and libc
///     doesn't export `ST_NOEXEC` for gnu/musl, so the POSIX constant is
///     named locally). Both libcs populate it from the kernel's mount flags.
///
/// Best-effort by contract: any probe failure (unstattable dir, interior NUL,
/// other unixes, Windows) returns `false` — a missed warning is acceptable,
/// a false alarm or a failed install over the probe is not.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn dir_is_noexec(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c_path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } != 0 {
            return false;
        }
        st.f_flags & (libc::MNT_NOEXEC as u32) != 0
    }
    #[cfg(target_os = "linux")]
    {
        // POSIX statvfs: ST_NOEXEC in f_flag. Not exported by libc for gnu/musl.
        const ST_NOEXEC: libc::c_ulong = 0x8;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
            return false;
        }
        st.f_flag & ST_NOEXEC != 0
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn dir_is_noexec(_dir: &Path) -> bool {
    false
}

// ---------------------------------------------------------------------------
// Shell-profile PATH block (the install.sh mechanism, ported)
// ---------------------------------------------------------------------------

/// The PATH lines. ONE pair, matching [`resolve_shim_dir`]'s single rule, and
/// still environment-relative rather than absolute so the profile stays portable
/// across machines the way install.sh's own block is.
///
/// Both spell the XDG default inline rather than using a bare `$XDG_DATA_HOME`,
/// so a profile sourced in a shell where the variable happens to be unset still
/// puts a real directory on PATH instead of `/nub/shims`. Windows never reaches
/// these — profile editing is skipped there, and the CLI prints the dir instead.
const SHIMS_POSIX_PATH_LINE: &str =
    r#"export PATH="${XDG_DATA_HOME:-$HOME/.local/share}/nub/shims:$PATH""#;
/// `test -n`, not fish's `set -q`: `set -q` is true for a variable that is DEFINED
/// but empty, which would take the `and` branch, substitute nothing, and leave
/// `/nub/shims` on PATH — the exact outcome spelling the default inline exists to
/// prevent. The quotes are load-bearing too: unquoted, an unset variable expands
/// to no argument at all and `test -n` then tests the literal `-n`.
const SHIMS_FISH_PATH_LINE: &str = concat!(
    "set -gx PATH (test -n \"$XDG_DATA_HOME\"; and echo $XDG_DATA_HOME; ",
    "or echo $HOME/.local/share)/nub/shims $PATH"
);

/// The block's marker comment. install.sh writes `# nub` above its `~/.nub/bin`
/// line; this is deliberately DISTINCT so `nub pm unshim` strips exactly the
/// shims block and never the installer's.
const BLOCK_MARKER: &str = "# nub shims";

/// Descriptor for one shim family's shell-profile PATH block, so the intricate
/// all-shells add/strip engine ([`add_path_block_for`] /
/// [`remove_path_block_from_profiles`]) serves BOTH the PM shims and the
/// persistent `node` shim (`crate::node::shim`) without duplicating it. Each
/// family carries a DISTINCT marker so an unshim strips exactly its own block —
/// never a sibling's, never install.sh's `# nub` block.
///
/// Fields are [`Cow`] because not every family's directory is known at compile
/// time: the global-bin block's path is RESOLVED AT RUNTIME (it follows
/// `XDG_BIN_HOME` and friends), so its lines cannot be `&'static str` the way
/// the two fixed families' can.
pub(crate) struct ShimBlock {
    /// The marker comment written on its own line above the PATH line.
    pub(crate) marker: Cow<'static, str>,
    /// The POSIX (bash/zsh) `export PATH="…:$PATH"` line.
    pub(crate) posix_line: Cow<'static, str>,
    /// The fish `set -gx PATH … $PATH` line.
    pub(crate) fish_line: Cow<'static, str>,
    /// A substring the PATH line must contain for [`strip_block`]'s defensive
    /// "is this really our line" guard.
    ///
    /// Deliberately `nub/shims`, not `.nub/shims`: it has to match a legacy
    /// block (`$HOME/.nub/shims`, which contains it) AND an XDG one
    /// (`…/nub/shims`). Without that, an unshim run in the other mode would
    /// leave the PATH line behind pointing at a directory it had just deleted.
    /// The guard is only a defensive check on a line already identified by its
    /// own `marker` comment, so matching one character less costs nothing.
    pub(crate) dir_marker: Cow<'static, str>,
}

/// The PM shims' block (`# nub shims`). One descriptor: the resolution rule has
/// one branch, so the written line does too. `dir_marker` stays `nub/shims`
/// rather than `.nub/shims` so a `strip_block` still recognizes a PRE-MOVE line
/// (`$HOME/.nub/shims`, which contains it) and an unshim can clean up an install
/// that predates the move.
pub(crate) const PM_SHIM_BLOCK: ShimBlock = ShimBlock {
    marker: Cow::Borrowed(BLOCK_MARKER),
    posix_line: Cow::Borrowed(SHIMS_POSIX_PATH_LINE),
    fish_line: Cow::Borrowed(SHIMS_FISH_PATH_LINE),
    dir_marker: Cow::Borrowed("nub/shims"),
};

/// Build the global-bin family's block for a directory resolved at runtime.
///
/// Unlike the two fixed families this one cannot be a `const`: the directory
/// follows `XDG_BIN_HOME` and the user's settings, so it is only known once the
/// engine has resolved it. The marker is distinct from both `# nub shims` and
/// install.sh's `# nub`, so each family adds and strips exactly its own block.
///
/// The emitted line stays `$HOME`-relative when the directory is under the home
/// directory, matching install.sh, so a profile synced between machines keeps
/// working. Both dialects quote the path so a directory containing a space
/// survives fish's word splitting.
pub fn global_bin_block(dir: &Path, home: &Path) -> ShimBlockSpec {
    let shown = match dir.strip_prefix(home) {
        Ok(rel) => format!("$HOME/{}", rel.display()),
        Err(_) => dir.display().to_string(),
    };
    global_bin_block_shown(shown)
}

/// The global-bin block for a directory already spelled as it is to appear.
fn global_bin_block_shown(shown: String) -> ShimBlockSpec {
    ShimBlockSpec {
        inner: ShimBlock {
            marker: Cow::Borrowed(GLOBAL_BIN_MARKER),
            posix_line: Cow::Owned(format!(r#"export PATH="{shown}:$PATH""#)),
            fish_line: Cow::Owned(format!(r#"set -gx PATH "{shown}" $PATH"#)),
            dir_marker: Cow::Owned(shown),
        },
    }
}

/// The global-bin family's marker. Distinct from `# nub shims` and from
/// install.sh's `# nub` so the three never strip or rewrite each other.
const GLOBAL_BIN_MARKER: &str = "# nub global bin";

/// Opaque wrapper so [`ShimBlock`] stays crate-private while callers outside
/// this module can still name a block they built.
pub struct ShimBlockSpec {
    inner: ShimBlock,
}

/// Wire `dir` into every profile the current shell reads, idempotently.
///
/// Adds the block when absent, REWRITES the line when our marker is there with
/// a different directory beneath it, and does nothing when it already matches.
/// A profile is never given a second copy of this block.
pub fn add_global_bin_path_block(dir: &Path) -> Result<ProfileOutcome> {
    let Some(home) = profile_home() else {
        let spec = global_bin_block_shown(dir.display().to_string());
        return Ok(ProfileOutcome::Manual {
            line: path_line_for_current_shell(&spec.inner),
        });
    };
    let spec = global_bin_block(dir, &home);
    add_path_block_current_shell(&spec.inner, dir)
}

/// The home whose shell profiles are edited: `$HOME` (`%USERPROFILE%` on
/// Windows), and nothing else. A process without it (a test runner that
/// scrubbed its environment, a service) is not standing in anyone's shell, so it
/// edits no profile. `dirs_next::home_dir` would fall back to the account
/// database instead, and that is how a test suite run with a scrubbed
/// environment once appended PATH lines to the real `~/.bashrc` of whoever ran
/// it.
pub(crate) fn profile_home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()));
    home.map(PathBuf::from)
}

/// Outcome of [`add_path_block`], for the CLI's "what changed" report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileOutcome {
    /// The marked block was appended to this profile (CLI prints a source hint).
    Added(PathBuf),
    /// The profile already carries the PATH line — adding twice is a no-op.
    AlreadyPresent(PathBuf),
    /// The profile carried our marker with a DIFFERENT line beneath it, and the
    /// line was rewritten in place; appending instead is what would accumulate a
    /// stale block per relocation. Reached both by a family whose directory is
    /// resolved at runtime and by a FIXED one across an upgrade that moved its
    /// constant — #752 moving the shims under `XDG_DATA_HOME` is the latter.
    Rewritten(PathBuf),
    /// No known profile exists / is writable for this shell — the CLI prints
    /// `line` as "add this to your shell config yourself" and exits 0.
    Manual { line: String },
    /// The directory is in the temp directory and a profile is not, so nothing
    /// was edited: a persistent PATH entry would outlive the directory, and on a
    /// shared `/tmp` anyone could later create it and shadow real commands.
    /// `line` puts it on PATH for the current session.
    Ephemeral { line: String },
}

/// `$SHELL`'s basename, or `bash` when it is unset or empty (install.sh parity:
/// the CI/container default, not a Manual bailout).
fn current_shell() -> String {
    let shell = std::env::var("SHELL").unwrap_or_default();
    Path::new(&shell)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "bash".to_string())
}

/// `block`'s PATH line in the current shell's dialect, for the CLI to print
/// when it was told not to write one.
pub(crate) fn path_line_for_current_shell(block: &ShimBlock) -> String {
    if current_shell() == "fish" {
        block.fish_line.to_string()
    } else {
        block.posix_line.to_string()
    }
}

/// The PM shims' PATH line, printed in place of the profile edit under
/// `nub pm shim --no-modify-path`.
pub fn path_line() -> String {
    path_line_for_current_shell(&PM_SHIM_BLOCK)
}

/// Wire `block`, which puts `dir` on PATH, into the profiles of the shell in
/// `$SHELL`.
pub(crate) fn add_path_block_current_shell(
    block: &ShimBlock,
    dir: &Path,
) -> Result<ProfileOutcome> {
    let shell = current_shell();
    let Some(home) = profile_home() else {
        return Ok(ProfileOutcome::Manual {
            line: path_line_for_current_shell(block),
        });
    };
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    add_path_block_for_dir(&shell, &home, xdg.as_deref(), block, dir)
}

/// [`add_path_block_for`] for a block that puts `dir` on PATH, except that a
/// directory in the temp directory is never recorded in a profile outside it
/// ([`ProfileOutcome::Ephemeral`]). A run whose data directories were pointed at
/// a scratch directory while HOME was left alone otherwise leaves the real
/// profiles naming a directory that is about to be deleted.
pub(crate) fn add_path_block_for_dir(
    shell: &str,
    home: &Path,
    xdg_config: Option<&Path>,
    block: &ShimBlock,
    dir: &Path,
) -> Result<ProfileOutcome> {
    if nub_host_guard::is_inside_temp(dir) {
        let targets = shell_profiles(shell, home, xdg_config, block);
        if targets
            .iter()
            .any(|target| !nub_host_guard::is_inside_temp(&target.path))
        {
            let line = if shell == "fish" {
                block.fish_line.to_string()
            } else {
                block.posix_line.to_string()
            };
            return Ok(ProfileOutcome::Ephemeral { line });
        }
    }
    add_path_block_for(shell, home, xdg_config, block)
}

/// Append the marked PATH block to ALL of the current shell's profile files —
/// both the INTERACTIVE rc and the NON-INTERACTIVE/LOGIN files a GUI-app-spawned
/// shell, an IDE integrated terminal, an `ssh host command`, or a build tool's
/// bare `pnpm` actually reads. install.sh only wires the interactive rc; the
/// shim widens coverage (mise's lesson — [`shell_profiles`] documents which
/// files and why), since intercepting tool-spawned bare PMs is the shim's whole
/// reason to exist and those processes never source an interactive rc.
///
/// File selection per shell (`$SHELL` basename):
///   - **zsh** → `~/.zshrc` (interactive) **and** `~/.zshenv` (read by ALL zsh
///     invocations, incl. non-interactive/login) — both created if missing.
///   - **bash** → `~/.bashrc` (interactive, only if it already exists+writable —
///     install.sh parity, never created) **and** a login file: `~/.bash_profile`
///     if it exists+writable, else `~/.profile` (CREATED if neither exists, so a
///     fresh container HOME with no dotfile still gets working shims).
///   - **fish** → `$XDG_CONFIG_HOME|~/.config`/`fish/config.fish` (read by every
///     fish invocation — no interactive/login split), created if missing.
///   - anything else → Manual.
pub fn add_path_block() -> Result<ProfileOutcome> {
    add_path_block_current_shell(&PM_SHIM_BLOCK, &shim_dir()?)
}

/// [`add_path_block`] with the environment made explicit (the testable body).
///
/// Writes the block to every target [`shell_profiles`] yields and folds their
/// per-file outcomes into one (the result cli.rs prints, kept a single
/// [`ProfileOutcome`] so the CLI surface is unchanged): the FIRST file actually
/// added is reported as `Added` (the interactive rc, the one the user sources to
/// pick the shims up in their current shell); if every target already carried
/// the line it's `AlreadyPresent` (naming the first); if nothing could be
/// written it's `Manual`. Non-interactive files are wired silently as extra
/// coverage — the per-file detail isn't surfaced to keep one headline outcome.
pub(crate) fn add_path_block_for(
    shell: &str,
    home: &Path,
    xdg_config: Option<&Path>,
    block: &ShimBlock,
) -> Result<ProfileOutcome> {
    let targets = shell_profiles(shell, home, xdg_config, block);
    if targets.is_empty() {
        return Ok(ProfileOutcome::Manual {
            line: block.posix_line.to_string(),
        });
    }
    let mut first_added: Option<PathBuf> = None;
    let mut first_rewritten: Option<PathBuf> = None;
    let mut first_present: Option<PathBuf> = None;
    for target in &targets {
        match append_block(target, &block.marker)? {
            ProfileOutcome::Added(p) => {
                first_added.get_or_insert(p);
            }
            ProfileOutcome::Rewritten(p) => {
                first_rewritten.get_or_insert(p);
            }
            ProfileOutcome::AlreadyPresent(p) => {
                first_present.get_or_insert(p);
            }
            // A single target that can't be written (e.g. an unwritable, already
            // existing login file) doesn't sink the whole operation — another
            // target may still have landed. A target-level Manual is absorbed.
            // (append_block never answers Ephemeral; that is decided per directory.)
            ProfileOutcome::Manual { .. } | ProfileOutcome::Ephemeral { .. } => {}
        }
    }
    Ok(match (first_added, first_rewritten, first_present) {
        (Some(p), _, _) => ProfileOutcome::Added(p),
        (None, Some(p), _) => ProfileOutcome::Rewritten(p),
        (None, None, Some(p)) => ProfileOutcome::AlreadyPresent(p),
        (None, None, None) => ProfileOutcome::Manual {
            line: block.posix_line.to_string(),
        },
    })
}

/// One profile-file target: which file, which line dialect, and whether a
/// missing file may be created.
struct ProfileTarget {
    path: PathBuf,
    line: String,
    may_create: bool,
}

/// The set of profile files to wire for `shell`, interactive first. See
/// [`add_path_block`] for the per-shell rationale. Empty = unknown shell
/// (Manual). The order matters: the first element is the one cli.rs reports as
/// the "source this" file, so it must be the interactive rc.
fn shell_profiles(
    shell: &str,
    home: &Path,
    xdg_config: Option<&Path>,
    block: &ShimBlock,
) -> Vec<ProfileTarget> {
    let posix = |path: PathBuf, may_create: bool| ProfileTarget {
        path,
        line: block.posix_line.to_string(),
        may_create,
    };
    match shell {
        // `.zshrc` is interactive-only; `.zshenv` is sourced by EVERY zsh
        // (interactive, login, and bare non-interactive `zsh -c`), so it is the
        // single file that guarantees a GUI/IDE-spawned shell sees the shims.
        // Both are canonical zsh files — created if missing.
        "zsh" => vec![
            posix(home.join(".zshrc"), true),
            posix(home.join(".zshenv"), true),
        ],
        "bash" => {
            let mut targets = Vec::with_capacity(2);
            // Interactive: install.sh parity — edit `.bashrc` ONLY if it already
            // exists and is writable; never created here (the login file below
            // is what a fresh HOME gets).
            let bashrc = home.join(".bashrc");
            if bashrc.is_file() && appendable(&bashrc) {
                targets.push(posix(bashrc, false));
            }
            // Login / non-interactive: bash reads `.bash_profile` (then
            // `.bash_login`, then `.profile`) for login shells. Prefer an
            // existing+writable `.bash_profile`; otherwise `.profile` — CREATED
            // when neither is present, so a fresh container HOME (the dominant
            // CI/first-run case) actually gets working shims instead of a
            // silent Manual punt.
            let bash_profile = home.join(".bash_profile");
            if bash_profile.is_file() && appendable(&bash_profile) {
                targets.push(posix(bash_profile, false));
            } else {
                targets.push(posix(home.join(".profile"), true));
            }
            targets
        }
        "fish" => {
            let base = xdg_config
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".config"));
            vec![ProfileTarget {
                path: base.join("fish").join("config.fish"),
                line: block.fish_line.to_string(),
                may_create: true,
            }]
        }
        _ => Vec::new(),
    }
}

/// Writability probe: opening for append is the honest check (touches nothing).
fn appendable(path: &Path) -> bool {
    std::fs::OpenOptions::new().append(true).open(path).is_ok()
}

/// Replace a profile's whole contents without ever truncating it.
///
/// `std::fs::write` is create + TRUNCATE + `write_all`, so a crash, SIGKILL or
/// ENOSPC between those steps leaves the user's `.zshrc` empty or holding a
/// partial prefix — and everything else in it goes too. This is not a file nub
/// owns, so write beside it and rename, which is atomic.
///
/// The rename targets the CANONICALIZED path — a `~/.zshrc` that is a symlink
/// into a dotfiles repo must stay a symlink, with the edit landing in the
/// linked-to file; renaming onto the symlink path would replace the link with a
/// regular file and orphan the dotfiles copy. Permissions are copied over so a
/// 600 profile stays 600.
fn replace_profile_atomically(path: &Path, contents: &str, tag: &str) -> Result<()> {
    nub_host_guard::check_persistent_write(path, "shell profile")?;
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let tmp = target.with_file_name(format!(
        "{}.nub-{tag}-{}",
        target.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
    if let Ok(meta) = std::fs::metadata(&target) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", target.display()));
    }
    Ok(())
}

/// Append `\n# nub shims\n<line>\n` — byte-for-byte what install.sh's three
/// `echo`s produce for its own block. Idempotency keys on the PATH line itself
/// (trimmed line equality), so a hand-added identical line also counts as
/// present — and is then deliberately NOT ours to remove.
fn append_block(target: &ProfileTarget, marker: &str) -> Result<ProfileOutcome> {
    nub_host_guard::check_persistent_write(&target.path, "shell profile")?;
    let existing = match std::fs::read_to_string(&target.path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !target.may_create {
                return Ok(ProfileOutcome::Manual {
                    line: target.line.clone(),
                });
            }
            String::new()
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(ProfileOutcome::Manual {
                line: target.line.clone(),
            });
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.path.display())),
    };
    if existing.lines().any(|l| l.trim() == target.line) {
        return Ok(ProfileOutcome::AlreadyPresent(target.path.clone()));
    }
    // Our marker is here but the line under it differs, so the directory moved
    // between runs (a resolved-at-runtime family: `XDG_BIN_HOME` changed, the
    // setting changed, a different HOME). Replace that line rather than append
    // a second block — appending is what silently accumulates one stale PATH
    // entry per relocation, and the user never sees it because a shell only
    // reports the winning entry.
    if let Some(rewritten) = rewrite_marked_line(&existing, marker, &target.line) {
        replace_profile_atomically(&target.path, &rewritten, "shim")?;
        return Ok(ProfileOutcome::Rewritten(target.path.clone()));
    }
    if target.may_create {
        if let Some(parent) = target.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    let mut file = match std::fs::OpenOptions::new()
        .append(true)
        .create(target.may_create)
        .open(&target.path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(ProfileOutcome::Manual {
                line: target.line.clone(),
            });
        }
        Err(e) => return Err(e).with_context(|| format!("opening {}", target.path.display())),
    };
    write!(file, "\n{marker}\n{}\n", target.line)
        .with_context(|| format!("appending to {}", target.path.display()))?;
    Ok(ProfileOutcome::Added(target.path.clone()))
}

/// Replace the line directly beneath `marker` with `line`, returning the new
/// file contents — or `None` when the marker is absent, or is present but is
/// the last line, or already carries `line`.
///
/// Anchoring on the MARKER rather than on the line text is the whole point: a
/// runtime-resolved directory spells differently between runs (`$HOME`-relative
/// against absolute, a different `HOME` under `sudo`, a relocated
/// `XDG_BIN_HOME`), so line-equality misses and appends a duplicate. The marker
/// is the stable identity.
///
/// Only the FIRST occurrence is rewritten; a file that somehow carries two of
/// our blocks keeps the second, which a later run then reports as already
/// present rather than silently deleting a line we may not have written.
fn rewrite_marked_line(existing: &str, marker: &str, line: &str) -> Option<String> {
    let mut lines: Vec<&str> = existing.lines().collect();
    let at = lines.iter().position(|l| l.trim() == marker)?;
    let target = lines.get(at + 1)?;
    if target.trim() == line {
        return None;
    }
    lines[at + 1] = line;
    let mut out = lines.join("\n");
    if existing.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

/// Strip the marked block from EVERY profile [`add_path_block`] may have
/// written — across all shells, both the interactive rc and the
/// non-interactive/login files — not just the current `$SHELL`'s, since the user
/// may have switched shells since `nub pm shim` ran. Returns the files that
/// changed. Unreadable / missing profiles are skipped (nothing of ours to
/// strip); write failures propagate. Must keep working when the official nub is
/// gone — it touches only profile files, never `current_exe`'s install dir.
pub fn remove_path_block() -> Result<Vec<PathBuf>> {
    // No HOME, no profile of ours to strip; see [`profile_home`].
    let Some(home) = profile_home() else {
        return Ok(Vec::new());
    };
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    // Either block is stripped by this one descriptor: `strip_block` reads only
    // `marker` and `dir_marker`, and the legacy and XDG blocks share both. So an
    // unshim removes whichever line is present without having to work out which
    // mode installed it — including after the user set or unset XDG_DATA_HOME.
    remove_path_block_from_profiles(&home, xdg.as_deref(), &PM_SHIM_BLOCK)
}

/// [`remove_path_block`] with the environment made explicit (the testable body).
pub(crate) fn remove_path_block_from_profiles(
    home: &Path,
    xdg_config: Option<&Path>,
    block: &ShimBlock,
) -> Result<Vec<PathBuf>> {
    let fish_base = xdg_config
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".config"));
    // The full set [`shell_profiles`] can write, across every shell: the zsh
    // pair (.zshrc interactive + .zshenv all-invocations), the bash trio
    // (.bashrc interactive + the .bash_profile/.profile login files), and fish.
    let candidates = [
        home.join(".zshrc"),
        home.join(".zshenv"),
        home.join(".bashrc"),
        home.join(".bash_profile"),
        home.join(".profile"),
        fish_base.join("fish").join("config.fish"),
    ];
    let mut changed = Vec::new();
    for path in candidates {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(stripped) = strip_block(&content, block) else {
            continue;
        };
        replace_profile_atomically(&path, &stripped, "unshim")?;
        changed.push(path);
    }
    Ok(changed)
}

/// Remove exactly the bytes [`append_block`] wrote — `"\n{BLOCK_MARKER}\n{line}\n"`
/// — and nothing else. `None` = no block, file untouched. A hand-added PATH line
/// without the marker is NOT removed (we only strip what we wrote).
///
/// This is byte-exact string-slicing, NOT a line-split/rejoin, specifically so
/// the result preserves the ORIGINAL file's trailing-newline state: a profile
/// that had no trailing newline before `nub pm shim` ran must regain none after
/// `unshim` (the old line-rejoin gained one — the breaker's byte-cleanliness
/// nit). The block carries its own leading `\n` separator and a trailing `\n`
/// after the path line; we excise that whole span, so whatever surrounded it —
/// including "the file ended right here, no newline" — is restored verbatim.
fn strip_block(content: &str, block: &ShimBlock) -> Option<String> {
    let marker: &str = &block.marker;
    // The marker as it sits on its own line: find a line whose trimmed text is
    // exactly the block's marker. We scan line starts so an in-prose mention of
    // the string can't be mistaken for the marker.
    let marker_line_start = content
        .match_indices(marker)
        .map(|(idx, _)| idx)
        .find(|&idx| {
            let at_line_start = idx == 0 || content.as_bytes()[idx - 1] == b'\n';
            let rest = &content[idx + marker.len()..];
            let to_eol_blank = rest.starts_with('\n') || rest.is_empty();
            at_line_start && to_eol_blank
        })?;

    // The block starts at the single `\n` separator we appended right before the
    // marker (if present — the marker can be the very first byte of the file).
    let block_start = if marker_line_start > 0 && content.as_bytes()[marker_line_start - 1] == b'\n'
    {
        marker_line_start - 1
    } else {
        marker_line_start
    };

    // The block end: past the marker's newline, then past our PATH line's
    // newline — but only consume that next line when it carries the block's
    // `dir_marker` (defensive: a malformed half-block without the line stops at
    // the marker rather than eating an unrelated following line).
    let after_marker = marker_line_start + marker.len();
    let mut block_end = after_marker;
    if content.as_bytes().get(block_end) == Some(&b'\n') {
        block_end += 1; // the marker's trailing newline
        let path_line_end = content[block_end..]
            .find('\n')
            .map(|n| block_end + n + 1)
            .unwrap_or(content.len());
        if content[block_end..path_line_end].contains(&*block.dir_marker) {
            block_end = path_line_end; // our PATH line + its newline
        }
    }

    let mut stripped = String::with_capacity(content.len());
    stripped.push_str(&content[..block_start]);
    stripped.push_str(&content[block_end..]);
    Some(stripped)
}

// ---------------------------------------------------------------------------
// Reachability + PATH fall-through
// ---------------------------------------------------------------------------

/// One shim name's which-style resolution, for the post-install warning
/// ("pnpm resolves to /opt/homebrew/bin/pnpm, which shadows the shim").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimReachability {
    pub name: &'static str,
    /// The first executable PATH hit (shim dir included in the scan).
    /// `None` = the name resolves nowhere — the shim dir isn't on PATH yet.
    pub first_hit: Option<PathBuf>,
    /// The first hit IS the shim. `false` + a `first_hit` = shadowed by an
    /// earlier PATH entry; `false` + `None` = shim dir not on PATH.
    pub ok: bool,
}

/// Resolve each PM shim name against the current `PATH` (`nub` itself is not
/// checked — the official `~/.nub/bin/nub` resolving first is benign).
pub fn check_shims_reachable(shim_dir: &Path) -> Vec<ShimReachability> {
    check_shims_reachable_in(shim_dir, &std::env::var_os("PATH").unwrap_or_default())
}

/// [`check_shims_reachable`] against an explicit PATH (the testable body).
fn check_shims_reachable_in(shim_dir: &Path, path_var: &OsStr) -> Vec<ShimReachability> {
    PM_SHIM_NAMES
        .into_iter()
        .map(|name| shim_reachability_in(shim_dir, name, path_var))
        .collect()
}

/// One shim name's which-style reachability against the current `PATH` — is the
/// first PATH hit for `name` the entry in `shim_dir`? The single-name check the
/// persistent `node` shim's post-install warning uses (parity with the PM
/// sweep's per-name diagnosis).
pub(crate) fn check_shim_reachable(shim_dir: &Path, name: &'static str) -> ShimReachability {
    shim_reachability_in(
        shim_dir,
        name,
        &std::env::var_os("PATH").unwrap_or_default(),
    )
}

/// [`check_shim_reachable`] against an explicit PATH (the shared per-name body).
fn shim_reachability_in(shim_dir: &Path, name: &'static str, path_var: &OsStr) -> ShimReachability {
    let canon_shim = shim_dir.canonicalize().ok();
    let first_hit = scan_path(name, path_var, None, None);
    let ok = first_hit
        .as_ref()
        .zip(canon_shim.as_deref())
        .is_some_and(|(hit, shim)| {
            hit.parent().and_then(|p| p.canonicalize().ok()).as_deref() == Some(shim)
        });
    ShimReachability {
        name,
        first_hit,
        ok,
    }
}

/// The unpinned/transparent fall-through: the first executable `invoked` on
/// PATH, SKIPPING the shim dir itself — the recursion guard (mirrors
/// `discovery::which_node`'s skip of nub's own shim dirs, but by canonical
/// path equality — the caller passes the resolved dir, so this needs no shape
/// fallback even though the path is no longer fixed once XDG moves it).
/// `None` = a true PATH miss; the caller provisions a dynamic default.
pub fn find_system_pm(invoked: &str, shim_dir: &Path) -> Option<PathBuf> {
    find_system_pm_in(
        invoked,
        shim_dir,
        &std::env::var_os("PATH").unwrap_or_default(),
    )
}

/// [`find_system_pm`] against an explicit PATH (the testable body). Besides the
/// shim-dir skip, the running binary itself is skipped by file identity — the
/// last-ditch recursion guard for shim entries reachable through PATH spellings
/// the dir comparison can't see (relative entries, bind mounts).
fn find_system_pm_in(invoked: &str, shim_dir: &Path, path_var: &OsStr) -> Option<PathBuf> {
    let self_exe = std::env::current_exe().ok();
    scan_path(invoked, path_var, Some(shim_dir), self_exe.as_deref())
}

/// First executable hit for `name` across `path_var`'s entries, optionally
/// skipping one directory (compared canonicalized, so a symlinked PATH entry
/// to the shim dir is still skipped) and one file identity (inode-compared via
/// [`same_file`]). Empty PATH entries are skipped outright: POSIX treats them
/// as the cwd, which a fall-through must never search — an empty entry with
/// cwd == the shim dir would defeat the recursion guard (canonicalizing `""`
/// fails, so the dir comparison alone can't catch it).
fn scan_path(
    name: &str,
    path_var: &OsStr,
    skip_dir: Option<&Path>,
    skip_file: Option<&Path>,
) -> Option<PathBuf> {
    let skip = skip_dir.and_then(|d| d.canonicalize().ok());
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(skip) = skip.as_deref() {
            if dir.canonicalize().ok().as_deref() == Some(skip) {
                continue;
            }
        }
        for candidate in candidate_names(name) {
            let path = dir.join(candidate);
            if is_executable(&path) {
                if skip_file.is_some_and(|me| same_file(me, &path)) {
                    continue;
                }
                return Some(path);
            }
        }
    }
    None
}

/// When the running `nub` IS the shim dir's own hardlink (the dir is prepended
/// to PATH, so post-`nub pm shim` a bare `nub` resolves there), defer to the
/// SELF-OWNED official binary — the sibling `<~/.nub>/bin/nub`, never "whatever
/// nub turns up next on PATH". After a self-owned upgrade swaps that binary (new
/// inode) the shim-dir link still carries the OLD bytes, so without this
/// passthrough `nub` (including `nub pm shim` itself, the re-link) would run
/// stale code forever.
///
/// The target MUST be the sibling `bin/nub`, not a PATH scan. A PATH scan was
/// the original implementation and it is unsound: when the shim hardlink and the
/// upgraded `bin/nub` share an inode (the normal post-relink steady state, and
/// the state every fresh install starts in), the scan's "skip self by inode"
/// guard skipped the *correct* `bin/nub` and fell through to the FIRST OTHER nub
/// anywhere on PATH — a foreign npm-global / homebrew / dev-tree install, often
/// an OLDER version. The observed failure (2026-06-13): a self-owned upgrade to
/// 0.0.37 succeeded and relinked the shims, but a stale npm-global 0.0.31 lower
/// on PATH made `nub` (resolving to the shim) silently run 0.0.31 — `nub upgrade`
/// reported success while `nub -v` showed the old version. Resolving the sibling
/// directly removes the foreign-binary hazard entirely.
///
/// `None` (= run self) when: not running from the shim dir; the sibling
/// `bin/nub` doesn't exist (post-uninstall — keep running so `unshim` works); or
/// the sibling is the SAME file as self (already relinked / never upgraded — no
/// point exec'ing, and exec'ing self would loop).
pub fn nub_passthrough_target() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let parent = exe.parent()?.canonicalize().ok()?;
    // Recognize the PRE-MOVE dir as well as the resolved one. A user midway
    // through the migration still has `~/.nub/shims/nub` on PATH, and if that
    // copy stops deferring it runs its own stale bytes — the precise failure
    // this passthrough exists to prevent, aimed at the people most likely to be
    // upgrading right now.
    let home = dirs_next::home_dir();
    let is_a_shim_dir = [
        shim_dir().ok(),
        home.as_ref().map(|h| legacy_shim_dir(h, SHIMS_LEAF)),
    ]
    .into_iter()
    .flatten()
    .any(|d| d.canonicalize().is_ok_and(|d| d == parent));
    if !is_a_shim_dir {
        return None;
    }
    // The official self-owned binary lives in the INSTALL root's `bin`, which is
    // no longer the shim dir's parent — the shims moved to the XDG data root while
    // the install stayed at `~/.nub` (or $NUB_INSTALL_DIR). Deriving it from
    // `dir.parent()` used to work only because the two shared a parent; after the
    // move that yielded `<xdg>/nub/bin/nub`, which does not exist, so the shim-dir
    // `nub` silently ran ITS OWN stale bytes instead of deferring — the exact
    // staleness this passthrough exists to prevent.
    let official = nub_install_bin_dir()?.join(nub_exe_name());
    if !is_executable(&official) {
        return None;
    }
    // Same file as self → the shim already points at the official binary (the
    // post-relink steady state). Run self rather than exec a copy of ourselves.
    if same_file(&exe, &official) {
        return None;
    }
    Some(official)
}

/// The install root's `bin`, where the official self-owned binary lives:
/// `$NUB_INSTALL_DIR/bin` when set, else `~/.nub/bin` (install.sh's default).
/// Independent of the shim dir, which now resolves to the XDG data root.
fn nub_install_bin_dir() -> Option<PathBuf> {
    let root = std::env::var_os("NUB_INSTALL_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs_next::home_dir().map(|h| h.join(".nub")))?;
    Some(root.join("bin"))
}

/// The on-disk file name of the `nub` executable for this platform — `nub` on
/// Unix, `nub.exe` on Windows.
fn nub_exe_name() -> &'static str {
    #[cfg(windows)]
    {
        "nub.exe"
    }
    #[cfg(unix)]
    {
        "nub"
    }
}

/// The on-disk spellings to probe per PATH dir. Windows additionally probes
/// the launcher extensions npm-on-Windows actually ships (`.cmd`): the
/// `.exe`-miss → `.cmd`-hit probe runs for real on the windows-latest CI leg
/// (nub-cli's `pm_shim_windows.rs` fall-through resolves a `pnpm.cmd`); the
/// `.bat` spelling is probed by the same loop but no test plants one.
#[cfg(unix)]
fn candidate_names(name: &str) -> [String; 1] {
    [name.to_string()]
}
#[cfg(windows)]
fn candidate_names(name: &str) -> [String; 3] {
    [
        format!("{name}.exe"),
        format!("{name}.cmd"),
        format!("{name}.bat"),
    ]
}

/// Executable-file check: on Unix a regular file with any exec bit; on Windows
/// existence (executability is extension-driven there).
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        path.is_file()
    }
}

// ---------------------------------------------------------------------------
// Sibling bin resolution (the npx / pnpx seam)
// ---------------------------------------------------------------------------

/// Resolve a SIBLING bin entry (`npx` in the npm package, `pnpx` in pnpm,
/// `yarnpkg` in yarn) from a provisioned PM's primary bin path.
///
/// `provision_pm` returns the entry named for the PACKAGE
/// (`registry::bin_subpath`); a shim invoked as `npx` needs a different entry
/// from the same install. Rather than widening provisioning, this walks up
/// from the primary bin to the package root (the nearest ancestor carrying a
/// `package.json` — the store's normalized `<version>/package/` dir) and picks
/// the named entry from the cached manifest's bin map
/// (`registry::named_bin_subpath`) — the smallest seam, zero extra network.
pub fn sibling_bin(primary_bin: &Path, entry: &str) -> Result<PathBuf> {
    let pkg_root = primary_bin
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("package.json").is_file())
        .with_context(|| {
            format!(
                "no package.json above {} to read a bin map from",
                primary_bin.display()
            )
        })?;
    let manifest_path = pkg_root.join("package.json");
    let manifest_raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: serde_json::Value = serde_json::from_str(crate::strip_utf8_bom(&manifest_raw))
        .with_context(|| format!("parsing {}", manifest_path.display()))?;
    let subpath = super::registry::named_bin_subpath(&manifest, entry).with_context(|| {
        format!(
            "{} declares no bin entry named \"{entry}\"",
            manifest_path.display()
        )
    })?;
    let bin = pkg_root.join(subpath);
    if !bin.is_file() {
        bail!(
            "bin entry \"{entry}\" points at {}, which does not exist",
            bin.display()
        );
    }
    Ok(bin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Unique temp dir under the system temp root (mirrors `resolve.rs`'s
    /// `tmpdir` — never under $HOME, so nothing here can touch real profiles
    /// or the real ~/.nub/shims). The startup-nanos component keeps names
    /// unique ACROSS suite runs, not just within one: stale dirs are never
    /// cleaned, PIDs recycle, and a recycled-PID run re-entering a stale
    /// sibling finds last run's links/files (the tests/pm_shim.rs `tmp` flake
    /// — see its doc for the full post-mortem).
    fn route(args: &[&str]) -> Option<NpmEngineInstall> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        npm_install_route(&args, false)
    }

    #[test]
    fn npm_install_route_translates_the_install_verbs_and_falls_through_on_the_rest() {
        let ci = route(&["ci"]).unwrap();
        assert_eq!(ci.verb, NpmInstallVerb::Ci);
        assert!(ci.ignore_scripts.is_none() && !ci.prod && !ci.no_optional);
        for alias in ["clean-install", "ic", "install-clean", "isntall-clean"] {
            assert_eq!(route(&[alias]).unwrap().verb, NpmInstallVerb::Ci, "{alias}");
        }
        for alias in ["i", "add", "in", "instal", "isntall"] {
            assert_eq!(
                route(&[alias]).unwrap().verb,
                NpmInstallVerb::Install,
                "{alias}"
            );
        }

        // The flags CI workflows carry, translated or ignored.
        let ava = route(&["install", "--no-audit", "--ignore-scripts"]).unwrap();
        assert_eq!(ava.verb, NpmInstallVerb::Install);
        assert_eq!(ava.ignore_scripts, Some(true));
        assert_eq!(
            route(&["ci", "--ignore-scripts=false"])
                .unwrap()
                .ignore_scripts,
            Some(false)
        );
        assert!(route(&["ci", "--omit=dev"]).unwrap().prod);
        assert!(route(&["ci", "--omit", "dev"]).unwrap().prod);
        assert!(route(&["ci", "--production"]).unwrap().prod);
        assert!(route(&["ci", "--only=prod"]).unwrap().prod);
        assert!(route(&["ci", "--omit=optional"]).unwrap().no_optional);
        assert!(route(&["ci", "--optional=false"]).unwrap().no_optional);
        let ignored = route(&[
            "ci",
            "--no-fund",
            "--audit=false",
            "--prefer-offline",
            "--loglevel",
            "error",
            "--loglevel=warn",
        ])
        .unwrap();
        assert!(!ignored.prod && !ignored.no_optional && ignored.ignore_scripts.is_none());

        // include wins over omit in either order, and over the ambient
        // NODE_ENV=production; an explicit false is false.
        assert!(!route(&["ci", "--omit=dev", "--include=dev"]).unwrap().prod);
        assert!(!route(&["ci", "--include=dev", "--omit=dev"]).unwrap().prod);
        assert!(
            !route(&["ci", "--omit=optional", "--include=optional"])
                .unwrap()
                .no_optional
        );
        let env_prod = |argv: &[&str]| {
            let args: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            npm_install_route(&args, true).unwrap().prod
        };
        assert!(env_prod(&["ci"]), "NODE_ENV=production is npm's --omit=dev");
        assert!(
            !env_prod(&["install", "--production=false"]),
            "--production=false restores dev"
        );
        assert!(!env_prod(&["ci", "--include=dev"]));

        // Anything the engine cannot honor verbatim runs on the real npm.
        for argv in [
            vec!["install", "react"],
            vec!["ci", "--legacy-peer-deps"],
            vec!["ci", "--workspace=a"],
            vec!["ci", "-w", "a"],
            vec!["install", "--no-package-lock"],
            vec!["ci", "--prefix", "sub"],
            vec!["ci", "--omit=peer"],
            vec!["ci", "--include=peer"],
            vec!["ci", "--production=maybe"],
            vec!["ci", "--ignore-scripts=yes"],
            vec!["ci", "--only=dev"],
            vec!["ci", "--loglevel"],
            vec!["install", "-g", "npm"],
            vec!["--version"],
            vec!["run", "build"],
            vec![],
        ] {
            assert!(
                route(&argv).is_none(),
                "{argv:?} must fall through to the real npm"
            );
        }
    }

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        static STARTED_NANOS: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
        let nanos = STARTED_NANOS.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        });
        let dir = std::env::temp_dir().join(format!(
            "nub-shim-{tag}-{}-{nanos:x}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_exec(path: &Path, content: &str) {
        crate::test_support::write_executable(path, content);
    }

    #[test]
    fn decision_matrix_is_strict_by_default_with_transparent_escapes() {
        use PinProvenance::*;
        use ShimDecision::*;
        use ShimName::*;
        let pnpm = PinState::Pinned {
            pm: Pm::Pnpm,
            provenance: PackageManagerField,
        };
        let npm = PinState::Pinned {
            pm: Pm::Npm,
            provenance: DevEngines,
        };
        let berry = PinState::Pinned {
            pm: Pm::YarnBerry,
            provenance: YarnPath,
        };
        let yarn1 = PinState::Pinned {
            pm: Pm::Yarn,
            provenance: PackageManagerField,
        };
        let nub = PinState::NubPinned {
            provenance: PackageManagerField,
        };
        let none = PinState::Unpinned;

        let cases: &[(ShimName, &PinState, Option<&str>, ShimDecision, &str)] = &[
            // Pinned + name match → run the pin, whatever the verb.
            (
                Pnpm,
                &pnpm,
                Some("install"),
                RunPinned {
                    pm: Pm::Pnpm,
                    bin_entry: "pnpm",
                },
                "name match runs the pinned PM",
            ),
            (
                Pnpm,
                &pnpm,
                Some("dlx"),
                RunPinned {
                    pm: Pm::Pnpm,
                    bin_entry: "pnpm",
                },
                "a transparent verb in a MATCHED project still runs the pin",
            ),
            (
                Yarnpkg,
                &yarn1,
                Some("install"),
                RunPinned {
                    pm: Pm::Yarn,
                    bin_entry: "yarnpkg",
                },
                "yarnpkg is yarn's alias — a name match with its own bin entry",
            ),
            (
                Npx,
                &npm,
                Some("cowsay"),
                RunPinned {
                    pm: Pm::Npm,
                    bin_entry: "npx",
                },
                "npx in an npm-pinned project runs the PINNED npm's npx",
            ),
            (
                Yarn,
                &berry,
                Some("install"),
                RunPinned {
                    pm: Pm::YarnBerry,
                    bin_entry: "yarn",
                },
                "yarn in a committed-yarnPath project execs the committed release (pm = YarnBerry)",
            ),
            // Pinned + name mismatch, not transparent → refuse.
            (
                Npm,
                &pnpm,
                Some("install"),
                Refuse {
                    pinned_pm: Pm::Pnpm,
                    provenance: PackageManagerField,
                },
                "npm install in a pnpm project refuses, naming pin + provenance",
            ),
            (
                Npm,
                &pnpm,
                None,
                Refuse {
                    pinned_pm: Pm::Pnpm,
                    provenance: PackageManagerField,
                },
                "a bare `npm` (no argv) is not transparent",
            ),
            (
                Npm,
                &pnpm,
                Some("--version"),
                Refuse {
                    pinned_pm: Pm::Pnpm,
                    provenance: PackageManagerField,
                },
                "a flag is not a transparent verb — strictness errs toward refusing",
            ),
            (
                Pnpm,
                &berry,
                Some("install"),
                Refuse {
                    pinned_pm: Pm::YarnBerry,
                    provenance: YarnPath,
                },
                "pnpm in a yarnPath project is a name mismatch",
            ),
            // Transparent escapes in a MISMATCHED project → the system PM, never the pin.
            (
                Npm,
                &pnpm,
                Some("create"),
                FallThrough { invoked: Npm },
                "`npm create vite` in a pnpm repo must work",
            ),
            (
                Npm,
                &pnpm,
                Some("init"),
                FallThrough { invoked: Npm },
                "init is transparent",
            ),
            (
                Npm,
                &pnpm,
                Some("exec"),
                FallThrough { invoked: Npm },
                "exec is transparent",
            ),
            (
                Yarn,
                &pnpm,
                Some("dlx"),
                FallThrough { invoked: Yarn },
                "dlx is transparent for yarn too",
            ),
            (
                Npx,
                &pnpm,
                Some("cowsay"),
                FallThrough { invoked: Npx },
                "the npx BINARY is always transparent",
            ),
            (
                Pnpx,
                &npm,
                None,
                FallThrough { invoked: Pnpx },
                "pnpx is always transparent, even with no argv",
            ),
            // Unpinned → fall through, always.
            (
                Pnpm,
                &none,
                Some("install"),
                FallThrough { invoked: Pnpm },
                "unpinned never refuses and never provisions the pin",
            ),
            (
                Npm,
                &none,
                Some("create"),
                FallThrough { invoked: Npm },
                "unpinned + transparent is still a plain fall-through",
            ),
            // nub-pinned (`pm use nub`) → a foreign-PM shim refuses to nub,
            // never provisions a competing PM just to have it reject the pin.
            (
                Pnpm,
                &nub,
                Some("install"),
                RefuseNubPinned {
                    provenance: PackageManagerField,
                },
                "pnpm install in a nub-pinned project refuses and redirects to nub",
            ),
            (
                Npm,
                &nub,
                None,
                RefuseNubPinned {
                    provenance: PackageManagerField,
                },
                "a bare `npm` in a nub-pinned project refuses (not transparent)",
            ),
            (
                Npm,
                &nub,
                Some("create"),
                FallThrough { invoked: Npm },
                "`npm create vite` still escapes in a nub-pinned project",
            ),
            (
                Npx,
                &nub,
                Some("cowsay"),
                FallThrough { invoked: Npx },
                "the npx binary is transparent in a nub-pinned project too",
            ),
        ];
        // Every row in this matrix is a TOP-LEVEL invocation (no PM running
        // above us). The nested-call relaxation is exercised separately in
        // `nested_mismatch_falls_through_top_level_still_refuses`.
        for (invoked, pin, arg, want, why) in cases {
            assert_eq!(
                decide(*invoked, pin, *arg, Nesting::TopLevel, false),
                *want,
                "{why} (invoked {invoked:?}, first arg {arg:?})"
            );
        }
    }

    #[test]
    fn nested_mismatch_falls_through_top_level_still_refuses() {
        use ShimDecision::*;
        use ShimName::*;
        let pnpm = PinState::Pinned {
            pm: Pm::Pnpm,
            provenance: PinProvenance::PackageManagerField,
        };

        // The bug: a pnpm postinstall shells out to `npm install` (a name
        // mismatch). TOP-LEVEL that refuses — the user typed it and can fix it.
        assert_eq!(
            decide(Npm, &pnpm, Some("install"), Nesting::TopLevel, false),
            Refuse {
                pinned_pm: Pm::Pnpm,
                provenance: PinProvenance::PackageManagerField,
            },
            "a top-level npm-in-a-pnpm-project mismatch stays strict"
        );
        // NESTED (a running PM set npm_config_user_agent) it must fall through,
        // not refuse — otherwise the pnpm-driven install breaks on its own hook.
        assert_eq!(
            decide(Npm, &pnpm, Some("install"), Nesting::Nested, false),
            FallThrough { invoked: Npm },
            "a nested mismatch falls through to the system PM instead of refusing"
        );
        // A nested SAME-PM call is unchanged: it still runs the pin. Nesting only
        // relaxes the mismatch refusal, never the run-the-pin path.
        assert_eq!(
            decide(Pnpm, &pnpm, Some("install"), Nesting::Nested, false),
            RunPinned {
                pm: Pm::Pnpm,
                bin_entry: "pnpm",
            },
            "a nested same-PM call still runs the pinned PM"
        );

        // The env reader: any non-empty PM marker means nested; absence/empty is
        // top-level. (Either npm_config_user_agent or npm_execpath suffices.)
        assert_eq!(
            Nesting::from_env(|k| (k == "npm_config_user_agent").then(|| "pnpm/9.0.0".into())),
            Nesting::Nested
        );
        assert_eq!(
            Nesting::from_env(|k| (k == "npm_execpath").then(|| "/x/npm-cli.js".into())),
            Nesting::Nested
        );
        assert_eq!(
            Nesting::from_env(|k| (k == "npm_config_user_agent").then(String::new)),
            Nesting::TopLevel,
            "an empty marker is not a running PM"
        );
        assert_eq!(Nesting::from_env(|_| None), Nesting::TopLevel);
    }

    #[test]
    fn global_mismatch_falls_through_local_still_refuses() {
        use ShimDecision::*;
        use ShimName::*;
        let pnpm = PinState::Pinned {
            pm: Pm::Pnpm,
            provenance: PinProvenance::PackageManagerField,
        };
        let nub = PinState::NubPinned {
            provenance: PinProvenance::PackageManagerField,
        };

        // A GLOBAL mismatch in a pnpm-pinned project falls through to the system
        // npm — it writes the global prefix, not the project. The LOCAL form of
        // the SAME command still refuses (unchanged): only `global` is toggled.
        assert_eq!(
            decide(Npm, &pnpm, Some("install"), Nesting::TopLevel, true),
            FallThrough { invoked: Npm },
            "a top-level global mismatch falls through, not refuse"
        );
        assert_eq!(
            decide(Npm, &pnpm, Some("install"), Nesting::TopLevel, false),
            Refuse {
                pinned_pm: Pm::Pnpm,
                provenance: PinProvenance::PackageManagerField,
            },
            "the LOCAL form still refuses — the bypass is global-only"
        );
        // A nub-pinned project gets the same global escape (nub never owns the
        // user's global prefix either).
        assert_eq!(
            decide(Npm, &nub, Some("install"), Nesting::TopLevel, true),
            FallThrough { invoked: Npm },
            "a global mismatch in a nub-pinned project also falls through"
        );
        assert_eq!(
            decide(Npm, &nub, Some("install"), Nesting::TopLevel, false),
            RefuseNubPinned {
                provenance: PinProvenance::PackageManagerField,
            },
            "the LOCAL form in a nub-pinned project still refuses"
        );
    }

    #[test]
    fn is_global_invocation_detects_the_global_forms_only() {
        use ShimName::*;
        let v = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<String>>();

        // npm / pnpm: the `-g` / `--global` flag anywhere in the command.
        assert!(is_global_invocation(Npm, &v(&["install", "-g", "tldr"])));
        assert!(is_global_invocation(Npm, &v(&["-g", "ls"])));
        assert!(is_global_invocation(Pnpm, &v(&["add", "--global", "tldr"])));
        assert!(is_global_invocation(Npm, &v(&["ls", "-g"])));
        // Other global-ish read ops carry the same flag and bypass alike.
        assert!(is_global_invocation(Npm, &v(&["root", "-g"])));

        // yarn classic: the `global` SUBCOMMAND (no `-g` flag exists).
        assert!(is_global_invocation(Yarn, &v(&["global", "add", "tldr"])));
        assert!(is_global_invocation(Yarnpkg, &v(&["global", "list"])));

        // NOT global: a plain local install, or `global` appearing as a later
        // operand rather than the yarn subcommand.
        assert!(!is_global_invocation(Npm, &v(&["install", "react"])));
        assert!(!is_global_invocation(Yarn, &v(&["add", "global"])));
        // A `--` separator makes a trailing `-g` a literal operand, not the flag.
        assert!(!is_global_invocation(Npm, &v(&["install", "--", "-g"])));
        // `-g` is not a yarn flag, so a bare yarn `-g` is not treated as global.
        assert!(!is_global_invocation(Yarn, &v(&["-g"])));
        // `--global=false` is an explicit LOCAL install (nopt boolean form);
        // misreading it as global would WRONGLY bypass the refusal, so only the
        // BARE `--global` flag counts — never a `--global=<val>` form.
        assert!(!is_global_invocation(
            Npm,
            &v(&["install", "--global=false", "react"])
        ));
        // npm's local-layout `--global-style` is a near-miss that must NOT match.
        assert!(!is_global_invocation(
            Npm,
            &v(&["install", "--global-style", "react"])
        ));
    }

    #[test]
    fn is_registry_invocation_admits_registry_verbs_and_keeps_project_verbs_strict() {
        use ShimName::*;
        let v = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<String>>();

        // Account and registry builtins, aliases included.
        assert!(is_registry_invocation(
            Npm,
            &v(&["login", "--auth-type=web"])
        ));
        assert!(is_registry_invocation(Npm, &v(&["whoami"])));
        assert!(is_registry_invocation(
            Npm,
            &v(&["info", "react", "version"])
        ));
        assert!(is_registry_invocation(Npm, &v(&["author", "ls"])));
        assert!(is_registry_invocation(Pnpm, &v(&["login"])));
        assert!(is_registry_invocation(Pnpm, &v(&["dist-tag", "ls", "x"])));

        // Commands that read or write THIS project stay strict: publishing packs
        // it (npm would ship pnpm's `workspace:` specs unrewritten) and `version`
        // writes package.json.
        assert!(!is_registry_invocation(Npm, &v(&["publish"])));
        assert!(!is_registry_invocation(Npm, &v(&["version", "patch"])));
        assert!(!is_registry_invocation(Npm, &v(&["install"])));
        // A name a manager does not know can run project code instead: npm 11+
        // expands `star` to `start`, pnpm runs a package.json script for an
        // unknown name (pnpm 10 has no `author`), and yarn classic and Berry
        // each fall back to a script for the other's registry syntax.
        assert!(!is_registry_invocation(Npm, &v(&["star", "react"])));
        assert!(!is_registry_invocation(Pnpm, &v(&["author", "ls"])));
        assert!(!is_registry_invocation(Yarn, &v(&["login"])));
        assert!(!is_registry_invocation(Yarnpkg, &v(&["npm", "whoami"])));
        // The verb must come first, as for the transparent verbs: a flag ahead
        // of it, or a registry word as an operand, is not a registry command.
        assert!(!is_registry_invocation(
            Npm,
            &v(&["--registry", "x", "login"])
        ));
        assert!(!is_registry_invocation(Npm, &v(&["install", "login"])));
        assert!(!is_registry_invocation(Npm, &v(&[])));
    }

    #[test]
    fn matched_global_runs_the_pin_not_fallthrough() {
        use ShimDecision::*;
        use ShimName::*;
        let pnpm = PinState::Pinned {
            pm: Pm::Pnpm,
            provenance: PinProvenance::PackageManagerField,
        };
        // The ordering guarantee: a MATCHED-PM global (`pnpm add -g` in a pnpm
        // pin) still RUNS THE PIN — global relaxes only the mismatch refusal,
        // never the run-the-pin path (same_pm_name short-circuits first).
        assert_eq!(
            decide(Pnpm, &pnpm, Some("add"), Nesting::TopLevel, true),
            RunPinned {
                pm: Pm::Pnpm,
                bin_entry: "pnpm",
            },
            "a matched-PM global runs the pinned PM, not the system fall-through"
        );
    }

    #[test]
    fn safe_redirect_keeps_real_verbs_and_never_invents_a_missing_one() {
        let v = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<String>>();

        // A verb the pinned PM implements is suggested verbatim with its args.
        assert_eq!(
            safe_redirect(Pm::Pnpm, &v(&["install", "react"])).as_deref(),
            Some("pnpm install react")
        );
        // `ci` is npm-only: the OLD code blindly suggested `pnpm ci`, which is
        // not a real command. The redirect now drops to a verbless `use pnpm`
        // rather than fabricating a verb pnpm/yarn lack.
        assert_eq!(
            safe_redirect(Pm::Pnpm, &v(&["ci"])).as_deref(),
            Some("use pnpm"),
            "pnpm has no `ci` — suggest the PM, not a nonexistent verb"
        );
        assert_eq!(
            safe_redirect(Pm::YarnBerry, &v(&["ci"])).as_deref(),
            Some("use yarn"),
            "yarn has no `ci` either; Berry still prints `yarn`"
        );
        // npm DOES have `ci` — there the same-verb suggestion is honest.
        assert_eq!(
            safe_redirect(Pm::Npm, &v(&["ci"])).as_deref(),
            Some("npm ci")
        );
        // No verb to redirect → None, the caller drops its "run instead" line:
        // a bare `npm` names nothing to swap, and a flags-only `npm --version`
        // must not be echoed back as "run instead: pnpm --version".
        assert_eq!(safe_redirect(Pm::Pnpm, &[]), None);
        assert_eq!(
            safe_redirect(Pm::Pnpm, &v(&["--version"])),
            None,
            "a flags-only invocation has no honest redirect"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_shims_hardlinks_relinks_after_upgrade_and_survives_self_link() {
        use std::os::unix::fs::MetadataExt;
        let root = tmpdir("install");
        let bin = root.join("fake-nub");
        write_exec(&bin, "#!/bin/sh\necho v1\n");
        let shims = root.join("shims");

        // Fresh install: every PM name created as a hardlink (same inode, no copy).
        let first = install_shims_into(&shims, &bin).unwrap();
        assert_eq!(first.len(), SHIM_NAMES.len());
        let src_ino = std::fs::metadata(&bin).unwrap().ino();
        for shim in &first {
            assert_eq!(
                shim.action,
                ShimAction::Created,
                "{} must be fresh",
                shim.name
            );
            assert!(
                !shim.copied,
                "{} must be a hardlink on the same fs",
                shim.name
            );
            assert_eq!(
                std::fs::metadata(&shim.path).unwrap().ino(),
                src_ino,
                "{} must share the nub binary's inode",
                shim.name
            );
        }

        // Idempotent re-run against the same bytes: everything already current.
        let second = install_shims_into(&shims, &bin).unwrap();
        assert!(
            second.iter().all(|s| s.action == ShimAction::Current),
            "re-linking unchanged bytes must be a no-op, got {second:?}"
        );

        // "Upgrade": a NEW inode lands at the nub path → every entry relinks.
        std::fs::remove_file(&bin).unwrap();
        write_exec(&bin, "#!/bin/sh\necho v2\n");
        let new_ino = std::fs::metadata(&bin).unwrap().ino();
        assert_ne!(src_ino, new_ino, "the rewrite must produce a new inode");
        let third = install_shims_into(&shims, &bin).unwrap();
        for shim in &third {
            assert_eq!(
                shim.action,
                ShimAction::Relinked,
                "{} must relink",
                shim.name
            );
            assert_eq!(std::fs::metadata(&shim.path).unwrap().ino(), new_ino);
        }

        // Self-link guard: re-running with the nub binary path pointing AT an
        // existing shim entry (same inode) must take the same-bytes no-op path
        // and never delete its own link source — the `same_file` short-circuit.
        let fourth = install_shims_into(&shims, &shims.join("pnpm")).unwrap();
        assert!(
            fourth.iter().all(|s| s.action == ShimAction::Current),
            "self-link re-run leaves the already-linked entries alone, got {fourth:?}"
        );
        assert!(
            shims.join("pnpm").is_file() && shims.join("npm").is_file(),
            "the shim dir survives a re-link from one of its own entries"
        );
    }

    #[cfg(unix)]
    #[test]
    fn noexec_probe_never_false_alarms_and_detects_a_real_noexec_mount() {
        // Negative: the temp dir is exec-allowed on every dev/CI box — the
        // probe must not warn there. Best-effort contract: an unstattable
        // path is also "not noexec", never an error.
        assert!(
            !dir_is_noexec(&tmpdir("noexec")),
            "the temp dir must not read as noexec"
        );
        assert!(
            !dir_is_noexec(Path::new("/nonexistent-nub-noexec-probe")),
            "a missing path is a silent miss, not a warning"
        );

        // Positive: only reachable on a real noexec mount. Virtually every
        // Linux system has one (/proc, /sys/fs/cgroup, /dev/shm variants) —
        // find one in /proc/self/mounts and assert the probe sees it. macOS
        // has no noexec mount by default and creating one needs root, so the
        // positive arm is Linux-only (the Docker/CI legs run it).
        #[cfg(target_os = "linux")]
        {
            let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
            let noexec_mount = mounts.lines().find_map(|line| {
                let mut fields = line.split_whitespace();
                let (_dev, point, _fs, opts) = (
                    fields.next()?,
                    fields.next()?,
                    fields.next()?,
                    fields.next()?,
                );
                (opts.split(',').any(|o| o == "noexec") && Path::new(point).is_dir())
                    .then(|| PathBuf::from(point))
            });
            match noexec_mount {
                Some(dir) => assert!(
                    dir_is_noexec(&dir),
                    "{} is mounted noexec but the probe missed it",
                    dir.display()
                ),
                // Honest skip beats a ceremonial fake — but say so in the log.
                None => eprintln!("no noexec mount on this system; positive arm not exercised"),
            }
        }
    }

    #[test]
    fn remove_shims_deletes_the_dir_and_is_idempotent() {
        let root = tmpdir("rm");
        let shims = root.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("pnpm"), "x").unwrap();
        assert!(
            remove_shims_from(&shims).unwrap(),
            "an existing dir is removed"
        );
        assert!(!shims.exists());
        assert!(
            !remove_shims_from(&shims).unwrap(),
            "a second removal reports nothing-to-do, not an error"
        );
    }

    #[test]
    fn shim_lock_is_exclusive_then_released_and_steals_a_stale_holder() {
        let root = tmpdir("lock");
        let shims = root.join("shims");
        let lockfile = root.join("shims.lock"); // sibling: <parent>/<name>.lock

        // First acquirer holds it; a second concurrent acquire of the SAME dir
        // sees a fresh lock and — rather than block the suite — returns None
        // (best-effort: proceed unlocked after the wait). We assert the held
        // lockfile exists while the guard is alive, and is gone after drop.
        let held = ShimLock::acquire(&shims).expect("first acquire wins");
        assert!(lockfile.is_file(), "the lockfile exists while held");
        drop(held);
        assert!(!lockfile.exists(), "drop releases (removes) the lockfile");

        // A STALE lock (mtime older than the window) is stolen: backdate the
        // file's mtime past LOCK_STALE and confirm acquire reclaims it.
        let f = std::fs::File::create(&lockfile).unwrap();
        let old = std::time::SystemTime::now() - (LOCK_STALE + std::time::Duration::from_secs(5));
        f.set_modified(old).unwrap();
        drop(f);
        let reclaimed = ShimLock::acquire(&shims).expect("a stale lock is stolen, not waited on");
        assert!(lockfile.is_file(), "the reclaimed lock is freshly created");
        drop(reclaimed);
        assert!(!lockfile.exists());
    }

    #[test]
    fn profile_block_appends_marked_block_idempotently_and_strips_exactly() {
        let home = tmpdir("profile");
        let zshrc = home.join(".zshrc");
        let zshenv = home.join(".zshenv");
        // A realistic interactive rc that ALREADY carries install.sh's own
        // `# nub` block — unshim must never strip that one.
        let original = "# mine\nexport PATH=\"$HOME/bin:$PATH\"\n\n# nub\nexport PATH=\"$HOME/.nub/bin:$PATH\"\n";
        std::fs::write(&zshrc, original).unwrap();

        // zsh writes the block to BOTH the interactive rc and `.zshenv` (the
        // file every zsh invocation reads — the non-interactive coverage). The
        // reported outcome is the interactive rc, the file the user sources.
        assert_eq!(
            add_path_block_for("zsh", &home, None, &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::Added(zshrc.clone()),
            "the headline outcome names the interactive rc the user sources"
        );
        let with_block = std::fs::read_to_string(&zshrc).unwrap();
        assert_eq!(
            with_block,
            format!("{original}\n# nub shims\n{SHIMS_POSIX_PATH_LINE}\n"),
            "the appended block must be byte-for-byte install.sh's shape"
        );
        // .zshenv was created from scratch and carries the same block — this is
        // what a GUI/IDE-spawned non-interactive zsh actually reads.
        assert_eq!(
            std::fs::read_to_string(&zshenv).unwrap(),
            format!("\n# nub shims\n{SHIMS_POSIX_PATH_LINE}\n"),
            ".zshenv gets the block so non-interactive shells see the shims"
        );

        // Adding twice is a no-op on every target.
        assert_eq!(
            add_path_block_for("zsh", &home, None, &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::AlreadyPresent(zshrc.clone())
        );
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), with_block);

        // Removal strips BOTH files and restores the rc byte-for-byte — the
        // installer's `# nub` bin block left intact.
        let mut changed = remove_path_block_from_profiles(&home, None, &PM_SHIM_BLOCK).unwrap();
        changed.sort();
        let mut want = vec![zshrc.clone(), zshenv.clone()];
        want.sort();
        assert_eq!(changed, want, "unshim sweeps both zsh files it wrote");
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(&zshenv).unwrap(),
            "",
            ".zshenv (created solely for the block) is left empty after strip"
        );

        // Removing again: no block left, no files changed.
        assert!(
            remove_path_block_from_profiles(&home, None, &PM_SHIM_BLOCK)
                .unwrap()
                .is_empty()
        );
    }

    // A second, distinct ShimBlock standing in for the node shim's — kept local
    // so the test asserts the ENGINE's block-independence without depending on
    // `node::shim`'s constant (this is the pm layer's own test).
    const TEST_NODE_BLOCK: ShimBlock = ShimBlock {
        marker: Cow::Borrowed("# nub node shim"),
        posix_line: Cow::Borrowed(r#"export PATH="$HOME/.nub/node-shim:$PATH""#),
        fish_line: Cow::Borrowed("set -gx PATH $HOME/.nub/node-shim $PATH"),
        dir_marker: Cow::Borrowed(".nub/node-shim"),
    };

    #[test]
    fn two_shim_blocks_coexist_and_unshim_strips_only_its_own() {
        // The dedicated-marker design's load-bearing property: `nub pm shim` and
        // `nub node shim` write DISTINCT blocks to the same profiles, and
        // unshimming one must leave the other (and install.sh's `# nub`) intact.
        let home = tmpdir("two-blocks");
        let zshrc = home.join(".zshrc");
        std::fs::write(&zshrc, "# nub\nexport PATH=\"$HOME/.nub/bin:$PATH\"\n").unwrap();

        add_path_block_for("zsh", &home, None, &PM_SHIM_BLOCK).unwrap();
        add_path_block_for("zsh", &home, None, &TEST_NODE_BLOCK).unwrap();
        let both = std::fs::read_to_string(&zshrc).unwrap();
        assert!(both.contains("# nub shims") && both.contains("# nub node shim"));

        // Strip the node block: the PM block and the installer block survive.
        remove_path_block_from_profiles(&home, None, &TEST_NODE_BLOCK).unwrap();
        let after = std::fs::read_to_string(&zshrc).unwrap();
        assert!(after.contains("# nub shims"), "PM block survives");
        assert!(
            after.contains(".nub/bin"),
            "install.sh's bin block survives"
        );
        assert!(!after.contains("# nub node shim"), "the node block is gone");

        // Strip the PM block too: back to exactly the original installer block.
        remove_path_block_from_profiles(&home, None, &PM_SHIM_BLOCK).unwrap();
        assert_eq!(
            std::fs::read_to_string(&zshrc).unwrap(),
            "# nub\nexport PATH=\"$HOME/.nub/bin:$PATH\"\n"
        );
    }

    #[test]
    fn profile_selection_covers_interactive_and_non_interactive_files_per_shell() {
        let home = tmpdir("select");

        // zsh: both .zshrc (interactive) and .zshenv (all invocations) are
        // created; the headline outcome is the interactive rc.
        let outcome = add_path_block_for("zsh", &home, None, &PM_SHIM_BLOCK).unwrap();
        assert_eq!(outcome, ProfileOutcome::Added(home.join(".zshrc")));
        let zsh_block = format!("\n# nub shims\n{SHIMS_POSIX_PATH_LINE}\n");
        assert_eq!(
            std::fs::read_to_string(home.join(".zshrc")).unwrap(),
            zsh_block
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".zshenv")).unwrap(),
            zsh_block,
            ".zshenv is wired so a non-interactive/GUI-spawned zsh sees the shims"
        );

        // fish: XDG_CONFIG_HOME wins, parents are created, the FISH line lands.
        let xdg = home.join("xdg");
        let fish_config = xdg.join("fish").join("config.fish");
        assert_eq!(
            add_path_block_for("fish", &home, Some(&xdg), &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::Added(fish_config.clone())
        );
        let fish_content = std::fs::read_to_string(&fish_config).unwrap();
        assert!(
            fish_content.contains(SHIMS_FISH_PATH_LINE) && !fish_content.contains("export PATH"),
            "fish gets `set -gx`, never the posix line, got: {fish_content}"
        );

        // An unknown shell still can only be handled manually.
        assert_eq!(
            add_path_block_for("tcsh", &home, None, &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::Manual {
                line: SHIMS_POSIX_PATH_LINE.to_string()
            }
        );
    }

    #[test]
    fn fresh_bash_home_creates_and_wires_a_login_profile_instead_of_punting() {
        // The breaker's should-fix: a fresh container HOME with no dotfile got
        // shims linked but NO PATH wiring (the old bash branch only edited an
        // EXISTING rc, then fell to Manual), leaving them silently dead — the
        // dominant CI/first-run case. Now bash CREATES ~/.profile so the shims
        // actually work.
        let home = tmpdir("fresh-bash");
        assert_eq!(
            add_path_block_for("bash", &home, None, &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::Added(home.join(".profile")),
            "a fresh bash HOME must get a created+wired login profile, not Manual"
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".profile")).unwrap(),
            format!("\n# nub shims\n{SHIMS_POSIX_PATH_LINE}\n")
        );
        // .bashrc is NOT conjured (install.sh parity — interactive rc is only
        // touched when it already exists); the login file alone carries it.
        assert!(
            !home.join(".bashrc").exists(),
            "the interactive rc is never created out of thin air"
        );

        // With an existing .bashrc, BOTH it (interactive) and the login file get
        // the block; the headline outcome is the interactive rc.
        let home = tmpdir("bash-with-rc");
        std::fs::write(home.join(".bashrc"), "# rc\n").unwrap();
        assert_eq!(
            add_path_block_for("bash", &home, None, &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::Added(home.join(".bashrc"))
        );
        assert!(
            std::fs::read_to_string(home.join(".bashrc"))
                .unwrap()
                .contains(SHIMS_POSIX_PATH_LINE),
            "the existing interactive rc is wired"
        );
        assert!(
            std::fs::read_to_string(home.join(".profile"))
                .unwrap()
                .contains(SHIMS_POSIX_PATH_LINE),
            "and the login file too, for non-interactive coverage"
        );

        // An existing .bash_profile is the login file chosen over .profile.
        let home = tmpdir("bash-with-profile");
        std::fs::write(home.join(".bash_profile"), "# hello\n").unwrap();
        assert_eq!(
            add_path_block_for("bash", &home, None, &PM_SHIM_BLOCK).unwrap(),
            ProfileOutcome::Added(home.join(".bash_profile")),
            "an existing .bash_profile is preferred as the login target"
        );
        assert!(
            !home.join(".profile").exists(),
            ".profile is not created when .bash_profile already exists"
        );
    }

    #[test]
    fn unshim_sweeps_every_profile_file_across_all_shells() {
        // unshim must strip from EVERY file add_path_block may have written —
        // across shells AND across the interactive/non-interactive split — since
        // the user may have switched shells since `nub pm shim` ran.
        let home = tmpdir("sweep");
        let xdg = home.join("xdg");

        add_path_block_for("zsh", &home, None, &PM_SHIM_BLOCK).unwrap(); // .zshrc + .zshenv
        add_path_block_for("fish", &home, Some(&xdg), &PM_SHIM_BLOCK).unwrap(); // config.fish
        std::fs::write(home.join(".bashrc"), "# rc\n").unwrap();
        add_path_block_for("bash", &home, None, &PM_SHIM_BLOCK).unwrap(); // .bashrc + .profile

        let mut changed =
            remove_path_block_from_profiles(&home, Some(&xdg), &PM_SHIM_BLOCK).unwrap();
        changed.sort();
        let mut want = vec![
            home.join(".zshrc"),
            home.join(".zshenv"),
            home.join(".bashrc"),
            home.join(".profile"),
            xdg.join("fish").join("config.fish"),
        ];
        want.sort();
        assert_eq!(
            changed, want,
            "every interactive + non-interactive file must be swept"
        );
        // A second sweep is a clean no-op.
        assert!(
            remove_path_block_from_profiles(&home, Some(&xdg), &PM_SHIM_BLOCK)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unshim_preserves_a_profile_with_no_trailing_newline() {
        // The breaker's byte-cleanliness nit: a profile that had NO trailing
        // newline before `nub pm shim` must regain none after `unshim`. The old
        // line-split/rejoin strip silently added one.
        let home = tmpdir("no-trailing-nl");
        let zshrc = home.join(".zshrc");
        let original = "export EDITOR=vi"; // deliberately no trailing newline
        std::fs::write(&zshrc, original).unwrap();

        add_path_block_for("zsh", &home, None, &PM_SHIM_BLOCK).unwrap();
        // Sanity: the block landed after the original's last byte.
        assert_eq!(
            std::fs::read_to_string(&zshrc).unwrap(),
            format!("{original}\n# nub shims\n{SHIMS_POSIX_PATH_LINE}\n")
        );

        remove_path_block_from_profiles(&home, None, &PM_SHIM_BLOCK).unwrap();
        assert_eq!(
            std::fs::read_to_string(&zshrc).unwrap(),
            original,
            "the no-trailing-newline state must survive shim+unshim byte-for-byte"
        );
    }

    #[test]
    fn the_shim_dir_follows_one_rule_with_no_legacy_branch() {
        // XDG first on EVERY platform, then the platform default — the shape
        // pnpm's getDataDir and corepack both use, and the one nub's own
        // cache_dir already had. There is deliberately no "keep an existing
        // ~/.nub/<leaf>" branch: that second location is what forced two PATH
        // blocks, a widened strip marker and a dual sweep in three installers.
        let home = tmpdir("xdg-resolve");
        let xdg = home.join("xdg-data");
        let local = home.join("AppData").join("Local");

        assert_eq!(
            resolve_shim_dir(&home, Some(&xdg), Some(&local), SHIMS_LEAF),
            xdg.join("nub").join("shims"),
            "an explicitly-set XDG_DATA_HOME wins, platform default or not"
        );
        assert_eq!(
            resolve_shim_dir(&home, None, None, SHIMS_LEAF),
            home.join(".local").join("share").join("nub").join("shims"),
            "no XDG variable falls back to the ~/.local/share default"
        );

        // An existing pre-move dir changes NOTHING — the branch is gone, and the
        // install path migrates that dir instead of resolving to it.
        std::fs::create_dir_all(legacy_shim_dir(&home, SHIMS_LEAF)).unwrap();
        assert_eq!(
            resolve_shim_dir(&home, Some(&xdg), None, SHIMS_LEAF),
            xdg.join("nub").join("shims"),
            "a pre-move dir on disk must not drag resolution back to ~/.nub"
        );
    }

    #[test]
    fn migrating_moves_a_pre_move_install_out_of_the_way() {
        // The breaking change is a MOVE, not a second supported location: the
        // pre-move dir has to go, or it keeps shadowing npm/pnpm/yarn from
        // earlier in PATH while holding the pre-upgrade binary.
        let home = tmpdir("xdg-migrate");
        let legacy = legacy_shim_dir(&home, SHIMS_LEAF);

        assert!(
            migrate_legacy_shim_dir(&home, SHIMS_LEAF)
                .unwrap()
                .is_none(),
            "nothing to migrate when no pre-move install exists"
        );

        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("npm"), b"stale").unwrap();
        assert_eq!(
            migrate_legacy_shim_dir(&home, SHIMS_LEAF).unwrap().as_ref(),
            Some(&legacy),
            "an existing pre-move install is reported so the CLI can name it"
        );
        assert!(!legacy.exists(), "and it is actually gone");
    }

    #[test]
    fn removing_shims_never_creates_a_root_that_was_not_there() {
        // `ShimLock::acquire` does `create_dir_all(parent)`, so sweeping every
        // candidate would make `nub pm unshim` MATERIALIZE `~/.local/share/nub/`
        // on a machine that never installed there. A remove-only command must
        // leave no directories behind.
        let home = tmpdir("unshim-litter");
        let xdg = home.join("xdg-data");

        // Called UNCONDITIONALLY — no existence check here, or the test would be
        // re-implementing the guard it is meant to prove. Deleting the early
        // return from `remove_shims_from` must turn this red.
        for dir in shim_dirs_for_removal(&home, Some(&xdg), None, SHIMS_LEAF) {
            assert!(
                !remove_shims_from(&dir).unwrap(),
                "an absent dir reports nothing removed: {}",
                dir.display()
            );
        }

        for root in [xdg, home.join(".local"), home.join(".nub")] {
            assert!(
                !root.exists(),
                "a removal sweep must not create {}",
                root.display()
            );
        }
    }

    #[test]
    fn unshim_strips_an_xdg_block_using_the_one_descriptor() {
        // `dir_marker` is `nub/shims`, not `.nub/shims`, precisely so a single
        // descriptor strips EITHER line. Without that, a user who installed
        // under XDG and then unshimmed would keep a PATH entry naming the
        // directory the same command had just deleted.
        let home = tmpdir("xdg-strip");
        let zshrc = home.join(".zshrc");
        std::fs::write(
            &zshrc,
            format!("# mine\n\n# nub shims\n{SHIMS_POSIX_PATH_LINE}\n"),
        )
        .unwrap();

        let changed = remove_path_block_from_profiles(&home, None, &PM_SHIM_BLOCK).unwrap();
        assert!(
            changed.contains(&zshrc),
            "the XDG block must be found and stripped by the legacy descriptor"
        );
        assert_eq!(
            std::fs::read_to_string(&zshrc).unwrap(),
            "# mine\n",
            "stripping an XDG block must be byte-exact, same as a legacy one"
        );
    }

    #[test]
    fn strip_block_is_byte_exact_across_block_positions_and_newline_states() {
        let line = SHIMS_POSIX_PATH_LINE;
        let block = format!("\n# nub shims\n{line}\n");

        // No block present → None, file untouched.
        assert_eq!(strip_block("just some config\n", &PM_SHIM_BLOCK), None);
        // A `# nub` (installer) block is NOT our `# nub shims` marker → untouched.
        assert_eq!(
            strip_block(
                "# nub\nexport PATH=\"$HOME/.nub/bin:$PATH\"\n",
                &PM_SHIM_BLOCK
            ),
            None
        );

        // Original with trailing newline: restored exactly.
        let orig = "a\nb\n";
        assert_eq!(
            strip_block(&format!("{orig}{block}"), &PM_SHIM_BLOCK).as_deref(),
            Some(orig)
        );
        // Original without trailing newline: restored exactly (no NL gained).
        let orig = "a\nb";
        assert_eq!(
            strip_block(&format!("{orig}{block}"), &PM_SHIM_BLOCK).as_deref(),
            Some(orig)
        );
        // Empty original (a file we created solely for the block): back to empty.
        assert_eq!(strip_block(&block, &PM_SHIM_BLOCK).as_deref(), Some(""));
        // Block followed by later user content: only our bytes are excised.
        assert_eq!(
            strip_block(&format!("a\n{block}c\n"), &PM_SHIM_BLOCK).as_deref(),
            Some("a\nc\n"),
            "content appended after our block survives the strip"
        );
        // A half-block (marker but the line was hand-deleted) stops at the
        // marker rather than eating the unrelated next line.
        assert_eq!(
            strip_block("a\n\n# nub shims\nunrelated line\n", &PM_SHIM_BLOCK).as_deref(),
            Some("a\nunrelated line\n"),
            "a marker without our PATH line must not consume the following line"
        );
    }

    #[cfg(unix)]
    #[test]
    fn find_system_pm_skips_the_shim_dir_and_requires_the_exec_bit() {
        let root = tmpdir("scan");
        let shims = root.join("shims");
        let system = root.join("system");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        write_exec(&shims.join("pnpm"), "#!/bin/sh\n");
        write_exec(&system.join("pnpm"), "#!/bin/sh\n");

        // PATH reaches the shim dir through a SYMLINK — canonical-path
        // equality must still skip it (the recursion guard).
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&shims, &alias).unwrap();
        let path_var = std::env::join_paths([alias.clone(), system.clone()]).unwrap();
        assert_eq!(
            find_system_pm_in("pnpm", &shims, &path_var),
            Some(system.join("pnpm")),
            "the shim dir (reached via symlink) is skipped; the system pnpm is the hit"
        );

        // A file without the exec bit is not a hit.
        std::fs::write(system.join("npm"), "not executable").unwrap();
        assert_eq!(
            find_system_pm_in("npm", &shims, &path_var),
            None,
            "a mode-644 file must not satisfy the PATH scan"
        );

        // A true PATH miss is None — the caller's provision-a-default signal.
        assert_eq!(find_system_pm_in("yarn", &shims, &path_var), None);
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_empty_path_entries_and_the_running_binary() {
        let root = tmpdir("scan-guard");
        let system = root.join("system");
        std::fs::create_dir_all(&system).unwrap();
        write_exec(&system.join("pnpm"), "#!/bin/sh\n");

        // An EMPTY PATH entry means cwd in POSIX lookup — a fall-through must
        // never search it (with cwd == the shim dir it would re-enter the shim
        // forever; canonicalizing "" fails, so the skip-dir comparison alone
        // can't catch it). The entry is skipped, the later real entry wins.
        // (The cwd-equals-shim-dir loop itself is exercised end-to-end in
        // nub-cli's pm_shim integration tests, where the CHILD's cwd is
        // controlled — mutating this process's cwd would race parallel tests.)
        let path_var: std::ffi::OsString = format!(":{}", system.display()).into();
        assert_eq!(
            scan_path("pnpm", &path_var, None, None),
            Some(system.join("pnpm")),
            "the empty entry contributes nothing; the real entry is the hit"
        );

        // skip_file: a candidate that IS the given file (same inode, any path
        // spelling) is passed over — the last-ditch self-recursion guard.
        let me = system.join("pnpm");
        let hardlinked = root.join("elsewhere");
        std::fs::create_dir_all(&hardlinked).unwrap();
        std::fs::hard_link(&me, hardlinked.join("pnpm")).unwrap();
        let path_var = std::env::join_paths([hardlinked.clone(), system.clone()]).unwrap();
        assert_eq!(
            scan_path("pnpm", &path_var, None, Some(&me)),
            None,
            "both candidates are the same inode as skip_file — no hit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unshim_edits_through_a_symlinked_profile_without_replacing_the_link() {
        let home = tmpdir("symlink-profile");
        // A dotfiles setup: ~/.zshrc is a symlink into a repo checkout.
        let dotfiles = home.join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("zshrc");
        std::fs::write(
            &real,
            format!("export EDITOR=vi\n\n{BLOCK_MARKER}\n{SHIMS_POSIX_PATH_LINE}\n"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, home.join(".zshrc")).unwrap();

        let changed = remove_path_block_from_profiles(&home, None, &PM_SHIM_BLOCK).unwrap();
        assert_eq!(changed, vec![home.join(".zshrc")]);
        assert!(
            home.join(".zshrc").symlink_metadata().unwrap().is_symlink(),
            "the profile must still be a symlink — replacing it orphans the dotfiles copy"
        );
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "export EDITOR=vi\n",
            "the block is stripped from the linked-to file"
        );
    }

    /// What temp + rename BUYS on this path is torn-write safety, and what it
    /// COSTS is this: `rename` onto a symlinked `~/.zshrc` replaces the link
    /// with a regular file and orphans the dotfiles copy, where the plain
    /// `std::fs::write` it replaces followed the link. Canonicalizing first is
    /// what keeps the old behaviour, and this test is what holds it — dropping
    /// the `canonicalize` in `replace_profile_atomically` turns it red, as it
    /// does the strip-path test above.
    ///
    /// The torn write itself has no unit test: it needs the process to die
    /// between truncate and `write_all`. The atomicity is argued from `rename`,
    /// not measured here.
    #[cfg(unix)]
    #[test]
    fn rewriting_edits_through_a_symlinked_profile_without_replacing_the_link() {
        let home = tmpdir("symlink-rewrite");
        let home = home.as_path();
        let dotfiles = home.join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("zshrc");
        // The pre-#752 line, so wiring the current block rewrites rather than appends.
        std::fs::write(
            &real,
            format!("export EDITOR=vi\n\n{BLOCK_MARKER}\nexport PATH=\"$HOME/.nub/shims:$PATH\"\n"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, home.join(".zshrc")).unwrap();
        // The sibling zsh profile carries the same old line, as a pre-#752 nub
        // wrote it. An empty one would be an `Added`, which outranks
        // `Rewritten` in the fold and would hide the case under test.
        std::fs::write(
            home.join(".zshenv"),
            format!("{BLOCK_MARKER}\nexport PATH=\"$HOME/.nub/shims:$PATH\"\n"),
        )
        .unwrap();

        let outcome = add_path_block_for("zsh", home, None, &PM_SHIM_BLOCK).unwrap();
        assert!(
            matches!(outcome, ProfileOutcome::Rewritten(_)),
            "expected a rewrite, got {outcome:?}"
        );
        assert!(
            home.join(".zshrc").symlink_metadata().unwrap().is_symlink(),
            "the profile must still be a symlink — replacing it orphans the dotfiles copy"
        );
        let after = std::fs::read_to_string(&real).unwrap();
        assert!(
            after.starts_with("export EDITOR=vi\n"),
            "the rest of the profile must survive the rewrite:\n{after}"
        );
        assert!(
            after.contains("XDG_DATA_HOME") && !after.contains(".nub/shims"),
            "the line under the marker must be the new one:\n{after}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reachability_reports_the_first_hit_and_flags_shadowing() {
        let root = tmpdir("reach");
        let shims = root.join("shims");
        let brew = root.join("brew");
        std::fs::create_dir_all(&brew).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        for name in PM_SHIM_NAMES {
            write_exec(&shims.join(name), "#!/bin/sh\n");
        }
        write_exec(&brew.join("pnpm"), "#!/bin/sh\n"); // a Homebrew pnpm earlier on PATH

        let path_var = std::env::join_paths([brew.clone(), shims.clone()]).unwrap();
        let report = check_shims_reachable_in(&shims, &path_var);
        let by_name = |n: &str| report.iter().find(|r| r.name == n).unwrap();
        let pnpm = by_name("pnpm");
        assert_eq!(
            pnpm.first_hit.as_deref(),
            Some(brew.join("pnpm").as_path()),
            "the shadowing binary is named so the CLI can print the exact fix"
        );
        assert!(!pnpm.ok, "a shadowed shim is not ok");
        let npm = by_name("npm");
        assert!(npm.ok, "an unshadowed shim resolves to itself: {npm:?}");

        // Shim dir not on PATH at all: no hit, not ok.
        let off_path = std::env::join_paths([brew]).unwrap();
        let report = check_shims_reachable_in(&shims, &off_path);
        let npm = report.iter().find(|r| r.name == "npm").unwrap();
        assert_eq!(npm.first_hit, None);
        assert!(!npm.ok);
    }

    #[test]
    fn sibling_bin_picks_the_named_entry_from_the_cached_manifest() {
        // The store shape provision_pm produces: <version>/package/{package.json,bin/*}.
        let pkg = tmpdir("sibling")
            .join("pm")
            .join("pnpm")
            .join("9.5.0")
            .join("package");
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{ "name": "pnpm", "bin": { "pnpm": "bin/pnpm.cjs", "pnpx": "bin/pnpx.cjs", "ghost": "bin/ghost.cjs" } }"#,
        )
        .unwrap();
        std::fs::write(pkg.join("bin/pnpm.cjs"), "// pnpm\n").unwrap();
        std::fs::write(pkg.join("bin/pnpx.cjs"), "// pnpx\n").unwrap();
        let primary = pkg.join("bin/pnpm.cjs");

        assert_eq!(
            sibling_bin(&primary, "pnpx").unwrap(),
            pkg.join("bin/pnpx.cjs"),
            "the pnpx entry resolves from pnpm's primary bin"
        );
        assert_eq!(
            sibling_bin(&primary, "pnpm").unwrap(),
            primary,
            "asking for the package-named entry round-trips to the primary"
        );

        // A missing entry errors naming it.
        let err = sibling_bin(&primary, "nope").unwrap_err().to_string();
        assert!(
            err.contains("\"nope\""),
            "a missing bin entry must be named, got: {err}"
        );
        // An entry whose file never landed errors naming the dead path.
        let err = sibling_bin(&primary, "ghost").unwrap_err().to_string();
        assert!(
            err.contains("ghost.cjs") && err.contains("does not exist"),
            "a dangling bin entry must name the missing file, got: {err}"
        );
    }

    /// The global-bin block's directory is resolved at runtime, so it is the one
    /// family whose line can legitimately CHANGE between runs. Wiring it twice
    /// must leave one block, and wiring a different directory must REPLACE the
    /// line rather than add a second — a profile that accumulates PATH entries
    /// is invisible to the user, because a shell only ever reports the winner.
    /// The 2026-12-19 shape: a global install with `XDG_DATA_HOME` pointed at a
    /// scratch directory and HOME left alone put the scratch bin dir on PATH in
    /// the real zsh profiles. A temp directory is never recorded in a profile
    /// outside temp; the line comes back for the session instead. The home here
    /// is root-anchored and absent, so a regression fails on the host guard (or
    /// on permissions) rather than writing anywhere.
    #[test]
    fn a_temp_bin_dir_is_never_recorded_in_a_profile_outside_temp() {
        let dir = tmpdir("ephemeral-bin").join("bin");
        let home = Path::new("/nub-host-guard-probe/home");
        let block = global_bin_block(&dir, home);
        let outcome = add_path_block_for_dir("zsh", home, None, &block.inner, &dir).unwrap();
        match outcome {
            ProfileOutcome::Ephemeral { line } => assert!(
                line.contains(&dir.display().to_string()),
                "the session line must name the directory: {line}"
            ),
            other => panic!("expected Ephemeral, got {other:?}"),
        }
        assert!(
            !home.exists(),
            "nothing may be created under the profile home"
        );
    }

    /// A fully sandboxed run (HOME in temp too) still gets its profile wired, so
    /// tests exercise the real write path.
    #[test]
    fn a_temp_bin_dir_is_recorded_when_the_profile_is_in_temp_too() {
        let home = tmpdir("ephemeral-home");
        let dir = home.join(".local/bin");
        let block = global_bin_block(&dir, &home);
        let outcome = add_path_block_for_dir("zsh", &home, None, &block.inner, &dir).unwrap();
        assert!(
            matches!(&outcome, ProfileOutcome::Added(p) if p == &home.join(".zshrc")),
            "got {outcome:?}"
        );
    }

    #[test]
    fn global_bin_block_is_written_once_and_rewritten_in_place() {
        let home = tmpdir("global-bin-idem");
        let home = home.as_path();
        let first = home.join(".local/bin");
        let block = global_bin_block(&first, home);

        let added = add_path_block_for("zsh", home, None, &block.inner).unwrap();
        assert!(matches!(added, ProfileOutcome::Added(_)), "got {added:?}");

        let again = add_path_block_for("zsh", home, None, &block.inner).unwrap();
        assert!(
            matches!(again, ProfileOutcome::AlreadyPresent(_)),
            "a second identical wiring must be a no-op, got {again:?}"
        );

        let zshrc = std::fs::read_to_string(home.join(".zshrc")).unwrap();
        assert_eq!(
            zshrc.matches(GLOBAL_BIN_MARKER).count(),
            1,
            "two wirings must leave exactly one block:\n{zshrc}"
        );

        // Relocate: same marker, different directory.
        let moved = home.join("elsewhere/bin");
        let moved_block = global_bin_block(&moved, home);
        let rewritten = add_path_block_for("zsh", home, None, &moved_block.inner).unwrap();
        assert!(
            matches!(rewritten, ProfileOutcome::Rewritten(_)),
            "a changed directory must rewrite, got {rewritten:?}"
        );

        let zshrc = std::fs::read_to_string(home.join(".zshrc")).unwrap();
        assert_eq!(
            zshrc.matches(GLOBAL_BIN_MARKER).count(),
            1,
            "relocating must not add a second block:\n{zshrc}"
        );
        assert!(
            zshrc.contains("elsewhere/bin"),
            "the new directory must be present:\n{zshrc}"
        );
        assert!(
            !zshrc.contains("$HOME/.local/bin"),
            "the stale directory must be gone, not merely outranked:\n{zshrc}"
        );
    }

    /// `Rewritten` is reachable for a FIXED-directory family too, which is why
    /// cli.rs handles it rather than treating it as dead. The directory is a
    /// compile-time constant within one build, but the CONSTANT ITSELF changed
    /// between releases (#752 moved the shims under `XDG_DATA_HOME`), so a
    /// profile written by an older nub carries a different line under the same
    /// marker. cli.rs strips the block instead only when the legacy DIRECTORY
    /// still exists, so a synced dotfile on a machine that never had
    /// `~/.nub/shims` lands here — with the live shell still pointing at the
    /// old directory, which is why that arm prints the re-source hint.
    #[test]
    fn an_upgraded_profile_rewrites_the_pre_xdg_shims_line() {
        let home = tmpdir("shims-upgrade");
        let home = home.as_path();
        // What a pre-#752 nub wrote: BOTH zsh profiles, since `Added` on any one
        // target outranks `Rewritten` in the fold and would mask this.
        let legacy = format!("{BLOCK_MARKER}\nexport PATH=\"$HOME/.nub/shims:$PATH\"\n");
        std::fs::write(home.join(".zshrc"), &legacy).unwrap();
        std::fs::write(home.join(".zshenv"), &legacy).unwrap();

        let outcome = add_path_block_for("zsh", home, None, &PM_SHIM_BLOCK).unwrap();
        assert!(
            matches!(outcome, ProfileOutcome::Rewritten(_)),
            "a profile carrying the pre-XDG line must be rewritten, got {outcome:?}"
        );

        let zshrc = std::fs::read_to_string(home.join(".zshrc")).unwrap();
        assert!(
            !zshrc.contains(".nub/shims"),
            "the pre-XDG directory must be gone, not merely outranked:\n{zshrc}"
        );
        assert!(
            zshrc.contains("XDG_DATA_HOME"),
            "the XDG line must replace it:\n{zshrc}"
        );
        assert_eq!(
            zshrc.matches(BLOCK_MARKER).count(),
            1,
            "an upgrade must not add a second block:\n{zshrc}"
        );
    }

    /// A directory under the home dir is emitted `$HOME`-relative so a profile
    /// synced between machines keeps working, and both dialects quote it so a
    /// path containing a space survives fish's word splitting.
    #[test]
    fn global_bin_block_lines_are_home_relative_and_quoted() {
        let home = Path::new("/home/u");
        let block = global_bin_block(&home.join(".local/bin"), home);
        assert_eq!(
            &*block.inner.posix_line,
            r#"export PATH="$HOME/.local/bin:$PATH""#
        );
        assert_eq!(
            &*block.inner.fish_line,
            r#"set -gx PATH "$HOME/.local/bin" $PATH"#
        );

        // Outside the home dir there is nothing to relativize against.
        let block = global_bin_block(Path::new("/opt/bin"), home);
        assert_eq!(&*block.inner.posix_line, r#"export PATH="/opt/bin:$PATH""#);
    }
}
