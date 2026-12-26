//! Store/config family — global-store and cache forensics plus settings
//! through the embedded aube engine: `store` (add/path/prune/status),
//! `cache` (list/view/delete/prune/list-registries), `cat-file`,
//! `cat-index`, `find-hash`, `config` (+`c`) with the hidden top-level
//! `get`/`set` shorthands, and the native package.json editors `pkg`,
//! `set-script` (engine-implemented, not an npm shell-out).
//!
//! The wiring helpers (`verb_cli`, `run_wired`, `run_engine`) are shared with
//! [`super::publish_family`] — see its module doc for the common shape
//! (one stamped `usage_rs::Cli` root per verb, brand-rewritten help/usage,
//! engine session preflight, failures through [`present::emit_report`]).
//!
//! Family notes:
//! - `store path` prints the *resolved* store-version dir on stdout — under
//!   nub's embedder defaults that is `$XDG_DATA_HOME/nub/store/v1` (data,
//!   not a diagnostic; already nub-named via the `storeDir` default).
//! - `cache` operates on the engine's packument cache under the RESOLVED
//!   `cacheDir` — `<XDG_CACHE_HOME>/nub/pm/packuments-*` by default (the
//!   identity's `cache_namespace`), or wherever `NUB_CACHE_DIR` /
//!   `npm_config_cache_dir` / `.npmrc cache-dir` points it. That makes
//!   `cache list` the cheapest read-side proof of which cache directory the
//!   engine resolved, which is how `pm_env_matrix` pins it. Paths printed by
//!   `cache view --json` / `cache delete` are real on-disk paths, which the
//!   rewrite policy deliberately preserves.
//! - `config set` writes a setting to the file that an install in the same folder reads
//!   it from, and `config delete` takes it out of the same ones. What decides is what the
//!   install asks about each file, `npmrc_setting_counts` and `yaml_setting_counts`, and
//!   no rule of its own here (see [`config_set::route`]):
//!     - `.npmrc` in most projects, in a spelling that counts there. Under a declared pnpm
//!       11 or later few settings do (registries, credentials, the network, the layout,
//!       and what no pnpm has).
//!     - `pnpm-workspace.yaml` for the rest of them, created if there is none, and for a
//!       setting it already gives, since it outranks `.npmrc`.
//!     - A setting with neither is refused, and so is a workspace map (`allowBuilds`),
//!       which takes more than one value.
//! - `--global` writes `~/.npmrc`, never a file of pnpm's (`config.yaml`, `auth.ini`), and
//!   never a `config.toml`. Where the project around it doesn't read the setting from
//!   there, a second line says so and names what works. Without a scope flag, credentials
//!   go to `~/.npmrc` too, so a token doesn't land in a file that is commonly committed.
//! - Reads take pnpm's global `config.yaml` and `auth.ini` in too, only under a declared
//!   pnpm 11 or later (`read_pnpm_global_config`).
//! - `config list` is the engine's, which is handed the fields of `nub.jsonc` to
//!   list beside its own settings, in place of the ones they decide.
//! - `config get` is the engine's, with one carve-out: `config get registry` without a
//!   scope prints the default registry where nothing sets one, as pnpm does. Other unset
//!   keys print `undefined`: the defaults in the settings metadata are display strings,
//!   and several name engine paths that nub's embedder tier replaces.
//! - A key naming a `nub.jsonc` field (`nodeCompat`, `install.linker`,
//!   `dlx.consent`, …) is claimed by [`try_nub_field`] before any of the
//!   `.npmrc` routing above and handled by [`crate::config_fields`]. The two
//!   surfaces share one command and one set of scope flags but never one file:
//!   the field table is exact-match, so a key nub does not own reaches the
//!   engine unchanged.
//! - `config explain` / `config find` / `config tui` stay unwired: they
//!   print engine reference docs straight to stdout, bypassing the brand
//!   rewrite. They are hidden but still parse, so the refusal keeps its
//!   settings-reference pointer instead of degrading to "unexpected
//!   argument". nub declares its OWN [`NubConfigCommand`] enum rather than
//!   mounting the engine's: usage builds its tables statically, so there is
//!   no `mut_subcommand` to hide a variant, restate an `about`, or splice in
//!   nub's `init` and `path` at run time. The enum still carries the engine's
//!   own args types for every wired variant, so the flag surface comes from
//!   upstream rather than a hand mirror, and help is rendered from the same
//!   tables that parse — the two cannot disagree.

use anyhow::Result;
use aube::commands::config::{ConfigArgs, ConfigCommand};

use super::publish_family::{Parsed, plain_verb_cli, run_wired, verb_cli};
use super::{VerbSpec, present, stub_error};

/// Dispatcher for the family's verbs (see [`super::publish_family::run_verb`]
/// for the shape).
pub(crate) fn run_verb(
    spec: &'static VerbSpec,
    typed: &str,
    args: &[String],
    pm_hint: &str,
) -> Result<i32> {
    use aube::commands as cmd;
    match spec.canonical {
        "store" => run_wired!(StoreCli, typed, args, cmd::store::run),
        "cache" => run_wired!(CacheCli, typed, args, cmd::cache::run),
        "cat-file" => run_wired!(CatFileCli, typed, args, cmd::cat_file::run),
        "cat-index" => run_wired!(CatIndexCli, typed, args, cmd::cat_index::run),
        "find-hash" => run_wired!(FindHashCli, typed, args, cmd::find_hash::run),
        "config" | "get" | "set" => run_config(spec.canonical, typed, args),
        "pkg" => run_wired!(PkgCli, typed, args, cmd::pkg::run),
        "set-script" => run_wired!(SetScriptCli, typed, args, cmd::set_script::run),
        // Unreachable while the registry and this match agree; kept so a
        // future registry addition degrades to the stub instead of panicking.
        _ => Err(stub_error(typed, args, pm_hint)),
    }
}

plain_verb_cli! {
    /// Print a file from the store by its hash.
    CatFileCli, "nub cat-file", aube::commands::cat_file::CatFileArgs
}
plain_verb_cli! {
    /// Print the store's file index for a package version.
    CatIndexCli, "nub cat-index", aube::commands::cat_index::CatIndexArgs
}
plain_verb_cli! {
    /// List the packages that contain a file with this hash.
    FindHashCli, "nub find-hash", aube::commands::find_hash::FindHashArgs
}
plain_verb_cli! {
    /// Read and edit `package.json` fields.
    PkgCli, "nub pkg", aube::commands::pkg::PkgArgs
}
plain_verb_cli! {
    /// Write a script to `package.json`.
    SetScriptCli, "nub set-script", aube::commands::set_script::SetScriptArgs
}

// `store` and `cache` carry an engine subcommand enum, and usage refuses to
// flatten a group that declares subcommands. Each root re-declares the
// engine's own enum and rebuilds the args struct, so the surface still comes
// from upstream.
verb_cli! {
    /// Manage the package store.
    StoreCli, "nub store", {
        #[usage(subcommand)]
        command: aube::commands::store::StoreCommand,
    }
}

impl StoreCli {
    fn into_engine(self) -> aube::commands::store::StoreArgs {
        aube::commands::store::StoreArgs {
            command: self.command,
        }
    }
}

verb_cli! {
    /// Manage the cache of registry metadata.
    CacheCli, "nub cache", {
        #[usage(subcommand)]
        command: aube::commands::cache::CacheCommand,
    }
}

impl CacheCli {
    fn into_engine(self) -> aube::commands::cache::CacheArgs {
        aube::commands::cache::CacheArgs {
            command: self.command,
        }
    }
}

/// The table of top-level `get` and `set`, which [`run_config`] parses as the
/// `config` subcommand of that name.
pub(super) fn config_shorthand(name: &str) -> &'static usage_rs::Command<'static> {
    crate::leading::subcommand(ConfigCli::command(), name).expect("a subcommand of config")
}

/// Parse + dispatch the three config spellings. Top-level `get`/`set` are
/// aube's hidden shorthands for `config get` / `config set`; the
/// subcommand name is spliced into the argv so all three flow through one
/// `ConfigArgs` parse (and usage errors render as `nub get …` / `nub set …`).
fn run_config(canonical: &str, typed: &str, args: &[String]) -> Result<i32> {
    // Under the two shorthands `init`/`path` are setting KEYS, not
    // subcommands, which the splice already settles: they land on the
    // shorthand's `key` positional rather than selecting a command.
    let (bin, argv): (String, Vec<String>) = match canonical {
        "config" => (format!("nub {typed}"), args.to_vec()),
        shorthand => (
            "nub".to_string(),
            std::iter::once(shorthand.to_string())
                .chain(args.iter().cloned())
                .collect(),
        ),
    };
    let cli = match ConfigCli::parse_argv(&bin, &argv) {
        Parsed::Ok(cli) => cli,
        Parsed::Exit(code) => return Ok(code),
    };
    let mut parsed = match cli.route() {
        ConfigRoute::Engine(parsed) => parsed,
        // nub's own subcommands. They are in the parse tree rather than
        // intercepted ahead of it, so `--help` and a bad flag render from the
        // very tables that run them.
        ConfigRoute::Init(init) => return run_config_init(typed, &init),
        ConfigRoute::Path(path) => return run_config_path(typed, &path),
        ConfigRoute::Unwired(sub) => return Err(unwired_config_sub(sub)),
    };
    inherit_parent_options(&mut parsed);
    protect_default_auth_scope(&mut parsed);
    dispatch_config(parsed)
}

/// An option is accepted on either side of a config subcommand that has it. The
/// engine flattens the bare-list flags into the parent command, so copy them into
/// key subcommands before Nub intercepts their keys, then clear the parent copy so
/// the engine does not reject it as a stray list flag. An explicit subcommand scope
/// wins, matching [`aube::commands::config`]'s list behavior.
fn inherit_parent_options(parsed: &mut ConfigArgs) {
    if let Some(ConfigCommand::Get(args)) = &mut parsed.command {
        args.json |= std::mem::take(&mut parsed.list.json);
    }
    let parent_global = parsed.list.global;
    let parent_local = parsed.list.local;
    let child_scope = match &mut parsed.command {
        Some(ConfigCommand::Get(args)) => Some((&mut args.global, &mut args.local)),
        Some(ConfigCommand::Set(args)) => Some((&mut args.global, &mut args.local)),
        Some(ConfigCommand::Delete(args)) => Some((&mut args.global, &mut args.local)),
        _ => None,
    };
    if let Some((global, local)) = child_scope {
        if !*global && !*local {
            *global = parent_global;
            *local = parent_local;
        }
        parsed.list.global = false;
        parsed.list.local = false;
    }
}

/// Keep credentials out of a commonly tracked project `.npmrc` unless the
/// user explicitly asks for project scope. Deletion follows the same default
/// as writing so an unqualified command operates on the file an unqualified
/// set populated. Parent-position selectors have already been inherited.
fn protect_default_auth_scope(parsed: &mut ConfigArgs) {
    let args = match &mut parsed.command {
        Some(ConfigCommand::Set(args)) => Some((&args.key, &mut args.global, &args.local)),
        Some(ConfigCommand::Delete(args)) => Some((&args.key, &mut args.global, &args.local)),
        _ => None,
    };
    if let Some((key, global, local)) = args
        && !*global
        && !*local
        && aube::commands::config::is_protected_key(key)
    {
        *global = true;
    }
}

// The `config` command as NUB wires it: the engine's own args types for every
// wired subcommand (so the flag surface stays upstream's), nub's own `about`
// text, nub's own `init` and `path`, and the three nub refuses kept parseable
// but hidden.
//
// Help is rendered from the same tables that parse, so `--help` cannot
// advertise a surface that does not run — the failure this exists to fix, where
// `path` worked but was invisible while `explain`/`find`/`tui` were listed and
// errored.
verb_cli! {
    /// Read and write settings in `nub.jsonc` and `.npmrc`.
    ///
    /// Without a command, this is `nub config list`.
    ConfigCli, "nub config", {
        #[usage(flatten)]
        list: aube::commands::config::ListArgs,
        #[usage(subcommand)]
        command: Option<NubConfigCommand>,
    }
}

// Each wired `about` names BOTH homes, because one key space spans `.npmrc`
// and `nub.jsonc`. (Doc comments on the variants ARE the about text.)
#[derive(Debug, usage_rs::Subcommands)]
enum NubConfigCommand {
    /// Print the value of a setting.
    Get(aube::commands::config::GetArgs),
    /// Write a setting to the project's `nub.jsonc` or `.npmrc`.
    ///
    /// Credentials go to your user `.npmrc` unless `--local` is given.
    Set(aube::commands::config::SetArgs),
    /// Remove a setting from the project's `nub.jsonc` or `.npmrc`.
    ///
    /// Credentials come out of your user `.npmrc` unless `--local` is given.
    #[usage(alias("rm", "remove", "unset"))]
    Delete(aube::commands::config::KeyArgs),
    /// List every setting that has a value.
    #[usage(alias = "ls")]
    List(aube::commands::config::ListArgs),
    /// Explain a known setting, including defaults and supported config sources
    #[usage(hide)]
    Explain(ExplainStubArgs),
    /// Search known settings by name, source key, or description
    #[usage(hide, alias = "search")]
    Find(FindStubArgs),
    /// Browse known settings in an interactive terminal UI
    #[usage(hide)]
    Tui,
    /// Create a `nub.jsonc` with every field commented out.
    Init(ConfigInitArgs),
    /// Print the path of the global `nub.jsonc`.
    Path(ConfigPathArgs),
}

// The three engine subcommands nub refuses still parse, so `nub config explain
// <key>` reaches the settings-reference pointer instead of "unexpected
// argument". A greedy positional swallows whatever they were given — the
// refusal is the same either way, and the engine's own arg types for these
// three are not exported. One stub type per variant, not one shared: two
// variants mounting the same `Args` type would carry the same command key.
#[derive(Debug, usage_rs::Args)]
#[allow(dead_code)] // parsed only so the refusal can name the subcommand
struct ExplainStubArgs {
    /// The setting key to explain.
    #[usage(arg, double_dash = "automatic")]
    args: Vec<String>,
}

#[derive(Debug, usage_rs::Args)]
#[allow(dead_code)] // parsed only so the refusal can name the subcommand
struct FindStubArgs {
    /// The query to search known settings for.
    #[usage(arg, double_dash = "automatic")]
    args: Vec<String>,
}

// Nub's OWN `config init` surface. One declaration backs both the help page and
// the run, which makes an advertised flag a runnable flag by construction.
#[derive(Debug, usage_rs::Args)]
#[allow(dead_code)] // `local` is the documented default; only `global` is read
struct ConfigInitArgs {
    /// Create the global `nub.jsonc` instead of the project's.
    #[usage(short = 'g', long, conflicts = "--local")]
    global: bool,
    /// Create the project's `nub.jsonc` (the default).
    #[usage(long, conflicts = "--global")]
    local: bool,
}

// Nub's OWN `config path` surface. `--global` is accepted and inert: the file
// this prints is the global one, and refusing the flag a user reaches for
// would be a worse answer than honoring it.
#[derive(Debug, usage_rs::Args)]
struct ConfigPathArgs {
    // The only path this prints, so the flag changes nothing.
    #[usage(short = 'g', long, hide)]
    global: bool,
}

/// Where a parsed `nub config` invocation goes.
enum ConfigRoute {
    /// The engine's own `ConfigArgs`, reassembled from nub's surface.
    Engine(ConfigArgs),
    Init(ConfigInitArgs),
    Path(ConfigPathArgs),
    /// `explain` / `find` / `tui` — parsed, hidden, refused by name.
    Unwired(&'static str),
}

impl ConfigCli {
    /// Split nub's parsed surface into the engine's args or a nub-own
    /// subcommand. Every wired variant already carries the engine's own args
    /// type, so this is a rename rather than a translation.
    fn route(self) -> ConfigRoute {
        let command = match self.command {
            None => None,
            Some(NubConfigCommand::Get(args)) => Some(ConfigCommand::Get(args)),
            Some(NubConfigCommand::Set(args)) => Some(ConfigCommand::Set(args)),
            Some(NubConfigCommand::Delete(args)) => Some(ConfigCommand::Delete(args)),
            Some(NubConfigCommand::List(args)) => Some(ConfigCommand::List(args)),
            Some(NubConfigCommand::Explain(_)) => return ConfigRoute::Unwired("explain"),
            Some(NubConfigCommand::Find(_)) => return ConfigRoute::Unwired("find"),
            Some(NubConfigCommand::Tui) => return ConfigRoute::Unwired("tui"),
            Some(NubConfigCommand::Init(mut args)) => {
                args.global |= self.list.global && !args.local;
                return ConfigRoute::Init(args);
            }
            Some(NubConfigCommand::Path(args)) => return ConfigRoute::Path(args),
        };
        ConfigRoute::Engine(ConfigArgs {
            list: self.list,
            command,
        })
    }
}

/// Create a behavior-neutral project or user-global `nub.jsonc`. Every setting
/// is commented out; the active schema URL gives editors the exhaustive field
/// descriptions and completions. Existing files are never merged or replaced.
fn run_config_init(typed: &str, init: &ConfigInitArgs) -> Result<i32> {
    let global = init.global;
    let (path, scope) = if global {
        let path = crate::config::config_path().ok_or_else(|| {
            anyhow::anyhow!(
                "nub {typed} init: no config directory resolves\n\
                 \x20\x20set XDG_CONFIG_HOME or HOME to a writable directory"
            )
        })?;
        (path, crate::config::InitScope::Global)
    } else {
        (
            crate::config_fields::project_file(),
            crate::config::InitScope::Project,
        )
    };

    match crate::config::init_file(&path, scope) {
        Ok(()) => {
            println!("Created {}", path.display());
            Ok(0)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            eprintln!(
                "nub: {} already exists\n\x20\x20nothing was written — edit it directly or use `nub config set`",
                path.display()
            );
            Ok(1)
        }
        Err(error) => Err(anyhow::anyhow!(
            "nub {typed} init: could not create {}: {error}",
            path.display()
        )),
    }
}

/// Print the global settings file's path — `~/.config/nub/nub.jsonc` and its
/// `XDG_CONFIG_HOME`/`%APPDATA%` variants, resolved by [`crate::config::config_path`]
/// so the precedence lives in exactly one place. Prints whether or not the file
/// exists and never creates it: the point is `$EDITOR "$(nub config path)"` on a
/// machine that has no settings yet.
fn run_config_path(typed: &str, path_args: &ConfigPathArgs) -> Result<i32> {
    // `--global` is the only flag declared, and it is inert: this prints the
    // global file either way. Anything else was already rejected by the parse.
    let _ = path_args.global;
    let path = crate::config::config_path().ok_or_else(|| {
        anyhow::anyhow!(
            "nub {typed} path: no config directory resolves\n\
             \x20\x20set XDG_CONFIG_HOME or HOME to a writable directory"
        )
    })?;
    println!("{}", path.display());
    Ok(0)
}

fn config_is_global(parsed: &ConfigArgs) -> bool {
    match &parsed.command {
        Some(ConfigCommand::Get(get)) => get.global,
        Some(ConfigCommand::Set(set)) => set.global,
        Some(ConfigCommand::Delete(delete)) => delete.global,
        Some(ConfigCommand::List(list)) => list.global,
        _ => parsed.list.global,
    }
}

/// nub's OWN settings live in `nub.jsonc`, NOT `.npmrc` (which npm will soon
/// ERROR on for unrecognized keys) — so a key naming a `nub.jsonc` field is
/// intercepted BEFORE the engine's `.npmrc`/pnpm-yaml routing. Two tables claim
/// keys here, both exact-match so a key nub does not own falls through
/// unchanged: [`crate::config_fields::FIELDS`], the nub CLI address table; and
/// the legacy `exec.implicitDlx` spelling below, which predates that schema and
/// keeps its own storage location and its `prompt` default on an unset read.
///
/// The kebab spelling `exec.implicit-dlx` is accepted as a read/route ALIAS
/// (stale muscle memory from the pre-migration TOML key) but always writes the
/// canonical `exec.implicitDlx`.
///
/// `set`/`get`/`delete` (and the `unset`/`rm` aliases, which parse to `Delete`)
/// all route so a field can be cleared back to its default too — without the
/// delete arm, clearing a nub field would silently no-op against an `.npmrc`
/// that never held it. Returns `Some(exit)` when the key was ours, `None` to
/// fall through to the engine's `.npmrc`-class handling.
fn try_nub_config(parsed: &ConfigArgs, global: bool) -> Option<i32> {
    use crate::config::ImplicitDlx;
    if let Some(code) = try_nub_field(parsed, global) {
        return Some(code);
    }
    const KEY: &str = "exec.implicitDlx";
    const KEY_ALIAS: &str = "exec.implicit-dlx";
    let is_key = |k: &str| k == KEY || k == KEY_ALIAS;
    match &parsed.command {
        Some(ConfigCommand::Set(set)) if is_key(&set.key) => {
            let Some(value) = ImplicitDlx::parse(&set.value) else {
                eprintln!(
                    "nub: `{}` is not a valid value for {KEY} (use `prompt` or `never`).",
                    set.value
                );
                return Some(1);
            };
            match crate::config::set_implicit_dlx(value) {
                Ok(()) => {
                    println!("{KEY} = {}", value.as_str());
                    Some(0)
                }
                Err(e) => {
                    eprintln!("nub: could not write nub.jsonc: {e}");
                    Some(1)
                }
            }
        }
        Some(ConfigCommand::Get(get)) if is_key(&get.key) => {
            println!("{}", crate::config::implicit_dlx().as_str());
            Some(0)
        }
        // `delete`/`unset`/`rm` all parse to `Delete` — clear it in nub.jsonc
        // rather than no-op'ing on `.npmrc` (which never held it).
        Some(ConfigCommand::Delete(del)) if is_key(&del.key) => {
            match crate::config::unset_implicit_dlx() {
                Ok(()) => Some(0),
                Err(e) => {
                    eprintln!("nub: could not write nub.jsonc: {e}");
                    Some(1)
                }
            }
        }
        _ => None,
    }
}

/// Route a `nub.jsonc` field to [`crate::config_fields`], or `None` when the key
/// names no field.
///
/// Scope comes from Nub's public `--global` / `--local` selectors, so
/// `nub.jsonc` and `.npmrc` settings share one grammar. An unflagged field write
/// stays `Auto` rather than collapsing to `Project`: global-only fields such as
/// `dlx.consent` have no project home and must still reach the global file.
fn try_nub_field(parsed: &ConfigArgs, global: bool) -> Option<i32> {
    use crate::config_fields::{self, Scope};

    let scope = |local: bool| {
        if global {
            Scope::Global
        } else if local {
            Scope::Project
        } else {
            Scope::Auto
        }
    };
    let outcome = match &parsed.command {
        Some(ConfigCommand::Get(get)) => {
            let field = config_fields::field(&get.key)?;
            config_fields::get(field, scope(get.local), get.json)
        }
        Some(ConfigCommand::Set(set)) => {
            let field = config_fields::field(&set.key)?;
            config_fields::set(field, &set.value, scope(set.local))
        }
        Some(ConfigCommand::Delete(del)) => {
            let field = config_fields::field(&del.key)?;
            config_fields::delete(field, scope(del.local))
        }
        _ => return None,
    };
    Some(outcome.unwrap_or_else(|e| {
        eprintln!("nub: {e}");
        1
    }))
}

fn dispatch_config(parsed: ConfigArgs) -> Result<i32> {
    let global = config_is_global(&parsed);
    if let Some(code) = try_nub_config(&parsed, global) {
        return Ok(code);
    }
    match &parsed.command {
        Some(ConfigCommand::Set(set)) => {
            super::engine_brand_preflight();
            let dir = std::env::current_dir()?;
            let mut route = config_set::route(&dir, &set.key, global)?;
            // `nub.jsonc` outranks every file for the settings it supplies. Asked after
            // the route is chosen, so that a refusal can name the file it is about.
            let (supplied, _native) = super::project_supplied_settings(&dir);
            if let Some(field) = super::duplicate_home::shadowing_field(&set.key, &supplied) {
                if !global {
                    let home = route.file_name();
                    return Err(super::duplicate_home::shadowed_error(&set.key, field, home));
                }
                // A project's own field over the user's setting is what a project is for.
                let listed = crate::config_fields::listed(crate::config_fields::Scope::Global)?;
                if listed.iter().any(|(address, _)| address == field) {
                    route.note = Some(super::duplicate_home::shadowed_note(field));
                }
            }
            route.write(&dir, &set.value)?;
            return Ok(0);
        }
        // Unset `registry` at the merged view: substitute the engine's
        // effective default for its `undefined` (module doc).
        Some(ConfigCommand::Get(get)) if get.key == "registry" && !get.local && !get.global => {
            super::engine_brand_preflight();
            let dir = std::env::current_dir()?;
            // `Err` too goes on to the engine, which reports it.
            if let Ok(None) = aube::commands::config::effective_value(&dir, "registry") {
                match get.json {
                    true => println!("{}", serde_json::json!(DEFAULT_REGISTRY)),
                    false => println!("{DEFAULT_REGISTRY}"),
                }
                return Ok(0);
            }
        }
        // `explain`/`find`/`tui` never reach here: nub's own subcommand enum
        // has no variant that maps onto them, so `ConfigCli::route` refuses
        // them by name before the engine args are assembled.
        // `get` / `delete` delegate unchanged.
        _ => {}
    }
    let host = match &parsed.command {
        None | Some(ConfigCommand::List(_)) => {
            use crate::config_fields::{Scope, listed};
            aube::commands::config::HostSettings {
                user: listed(Scope::Global)?,
                project: listed(Scope::Project)?,
                decided: super::project_supplied_settings(&std::env::current_dir()?).0,
            }
        }
        _ => Default::default(),
    };
    // `config` reads/writes `.npmrc`-class settings; it never reads the project
    // lockfile, so identity resolution is lenient (see `engine_session_global`):
    // a multi-lockfile project must not block a `config get`/`set`/`list`.
    let session = super::engine_session_global(None)?;
    match session
        .runtime
        .block_on(aube::commands::config::run_with(parsed, host))
    {
        Ok(()) => Ok(0),
        Err(report) => Ok(present::emit_report(&report)),
    }
}

/// What the engine installs from with no registry set: its `NpmConfig` default
/// (vendor/aube/crates/aube-registry/src/config/load.rs).
const DEFAULT_REGISTRY: &str = "https://registry.npmjs.org/";

/// The engine prints reference docs for these straight to stdout (no
/// rewrite seam), so they stay unwired rather than risk a brand leak.
fn unwired_config_sub(sub: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "nub config {sub}: not supported yet\n\
         \x20\x20settings reference: https://pnpm.io/settings (nub reads the same `.npmrc` keys)"
    )
}

#[cfg(test)]
mod option_tests {
    use super::*;

    fn route(line: &str) -> ConfigRoute {
        let argv: Vec<String> = line.split(' ').map(str::to_string).collect();
        match ConfigCli::parse_argv("nub config", &argv) {
            Parsed::Ok(cli) => cli.route(),
            Parsed::Exit(code) => panic!("nub config {line} exits {code}"),
        }
    }

    #[test]
    fn a_subcommand_takes_its_options_on_either_side() {
        for line in ["get key --json --global", "--json --global get key"] {
            let ConfigRoute::Engine(mut parsed) = route(line) else {
                panic!("nub config {line} is not the engine's");
            };
            inherit_parent_options(&mut parsed);
            let left = parsed.list.json || parsed.list.global;
            let Some(ConfigCommand::Get(get)) = parsed.command else {
                panic!("nub config {line} is no `get`");
            };
            assert_eq!((get.json, get.global, left), (true, true, false), "{line}");
        }
        for line in ["get key --json=false", "get key --no-json"] {
            let line = format!("--json {line}");
            let ConfigRoute::Engine(mut parsed) = route(&line) else {
                panic!("nub config {line} is not the engine's");
            };
            inherit_parent_options(&mut parsed);
            let text = matches!(parsed.command, Some(ConfigCommand::Get(get)) if !get.json);
            assert!(text, "nub config {line} prints JSON");
        }
        for line in ["init --global", "--global init"] {
            let init = matches!(route(line), ConfigRoute::Init(init) if init.global);
            assert!(init, "nub config {line} creates the project's file");
        }
    }
}

#[cfg(test)]
mod help_tests {
    use super::ConfigCli;
    use crate::pm_engine::publish_family::set_display_name;

    /// A `nub config <sub>` long-help page, rendered from the same tables the
    /// parse walks and put through the brand rewrite.
    fn sub_help(name: &str) -> String {
        set_display_name("nub config");
        let cmd = ConfigCli::command()
            .subcommands
            .iter()
            .find(|sub| sub.name == name)
            .unwrap_or_else(|| panic!("config has a {name} subcommand"));
        crate::pm_engine::present::rewrite_help(
            ConfigCli::render_help(cmd, true).unwrap_or_default(),
        )
    }

    /// Nub's public config help exposes the project-default / `--global`
    /// grammar and does not retain the engine's location selector as a hidden
    /// compatibility surface.
    #[test]
    fn config_help_exposes_global_without_location() {
        let help = ConfigCli::long_help("nub config");
        let set_help = sub_help("set");
        let delete_help = sub_help("delete");
        for (name, text) in [
            ("config", &help),
            ("config set", &set_help),
            ("config delete", &delete_help),
        ] {
            assert!(
                !text.to_lowercase().contains("aube") && !text.contains("config.toml"),
                "nub {name} help must be brand-clean and config.toml-free: {text}"
            );
            assert!(text.contains("--global"), "nub {name}: {text}");
            assert!(!text.contains("--location"), "nub {name}: {text}");
        }
        for (text, sentence) in [
            (
                &set_help,
                "Credentials go to your user `.npmrc` unless `--local` is given.",
            ),
            (
                &delete_help,
                "Credentials come out of your user `.npmrc` unless `--local` is given.",
            ),
        ] {
            // usage wraps the about paragraph at the render width, so compare
            // the sentence with its line breaks folded.
            let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(folded.contains(sentence), "{text}");
        }
    }

    /// Help advertises exactly the surface that runs: nub's own `init`/`path`
    /// are listed, and the three the engine owns but nub refuses are hidden
    /// while still parsing (so their refusal keeps its pointer).
    #[test]
    fn config_help_lists_only_the_wired_subcommands() {
        let help = ConfigCli::long_help("nub config");
        for wired in ["get", "set", "delete", "list", "init", "path"] {
            assert!(help.contains(wired), "{wired} must be listed: {help}");
        }
        let names: Vec<&str> = ConfigCli::command()
            .subcommands
            .iter()
            .map(|sub| sub.name)
            .collect();
        for unwired in ["explain", "find", "tui"] {
            assert!(
                names.contains(&unwired),
                "{unwired} must still parse so its refusal keeps the pointer: {names:?}"
            );
            assert!(
                !help.contains(unwired),
                "{unwired} is refused and must not be advertised: {help}"
            );
        }
    }
}

pub(crate) use config_set::{npmrc_replace, npmrc_set};

/// Where `config set` puts a setting (see the module doc for the policy), and the writer
/// of ordinary `.npmrc` lines.
mod config_set {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, anyhow};
    use aube::commands::config;
    use aube_registry::config::npmrc_setting_counts;
    use aube_settings::meta::{self, SettingMeta};
    use aube_util::{engine_context, env::branded_env_alias_enabled};

    use crate::cli::Cli;
    use crate::pm_engine::{pnpm_settings, present};
    use crate::switches;

    /// The settings that a global install alone reads, from the user's files whatever
    /// project it runs in (the engine's `with_user_settings_ctx`).
    const GLOBAL_INSTALLS: &[&str] = &["globalDir", "globalBinDir"];

    enum Home {
        Npmrc(PathBuf),
        WorkspaceYaml,
    }

    /// Where a setting goes, and under which name.
    pub(super) struct Route {
        home: Home,
        key: String,
        /// That the project doesn't read it from there, and what works instead.
        pub(super) note: Option<String>,
    }

    impl Route {
        pub(super) fn file_name(&self) -> &'static str {
            match self.home {
                Home::Npmrc(_) => ".npmrc",
                Home::WorkspaceYaml => "pnpm-workspace.yaml",
            }
        }

        /// Write `value`, for a command run in `dir`, and say where it went.
        pub(super) fn write(&self, dir: &Path, value: &str) -> Result<()> {
            let key = &self.key;
            let failed = |report: miette::Report| {
                anyhow!(
                    "nub config set {key}: {}",
                    present::rewrite(&report.to_string())
                )
            };
            let path = match &self.home {
                Home::WorkspaceYaml => {
                    config::set_in_workspace_yaml(dir, key, value).map_err(failed)?
                }
                // npm reads these too, credentials among them, and the engine's writer
                // closes the file to other users.
                Home::Npmrc(path) if is_npm_shared_key(key) => {
                    config::set_in_npmrc(path, key, value).map_err(failed)?;
                    path.clone()
                }
                Home::Npmrc(path) => {
                    if aube::commands::npmrc::user_npmrc_path().is_ok_and(|user| user == *path) {
                        aube_util::host_guard::check_persistent_write(path, "user .npmrc")
                            .map_err(|refusal| anyhow!("{refusal}"))?;
                    }
                    let names = npmrc_names(key).into_iter().map(str::to_string);
                    let mut sweep: Vec<String> = names.collect();
                    sweep.extend(setting_for_key(key).map(|meta| meta.name.to_string()));
                    npmrc_set(path, &sweep, key, value)?;
                    path.clone()
                }
            };
            let shown = match config::is_protected_key(key) {
                true => "(protected)".into(),
                false => config::printed(key, value),
            };
            present::info(&format!("set {key}={shown} ({})", path.display()));
            if let Some(note) = &self.note {
                present::info(note);
            }
            Ok(())
        }
    }

    /// The file that an install run from `dir` reads `key` from: the project's, or for
    /// `global` the user's `.npmrc`, with a note where the project doesn't read it from
    /// there. An error if no file will do.
    ///
    /// The install's own predicates decide, so the two can't drift apart:
    /// `what_config_set_writes_is_read_back` goes through all settings.
    pub(super) fn route(dir: &Path, key: &str, global: bool) -> Result<Route> {
        // The embedder's filter hides such a setting from `setting_for_key`, and what
        // names no setting goes to `.npmrc` as it is.
        if let Some(meta) = meta::unsupported_for_key(key) {
            let advice = meta::unsupported_advice(meta.name).unwrap_or_default();
            return Err(anyhow!(
                "nub config set {key}: `{key}` is not a nub setting\n\x20\x20{advice}"
            ));
        }
        let setting = setting_for_key(key);
        if let Some(error) = map_error(key, setting) {
            return Err(error);
        }
        if !global && setting.is_some_and(|meta| GLOBAL_INSTALLS.contains(&meta.name)) {
            return Err(anyhow!(
                "nub config set {key}: only global installs use it, and no project's file \
                 has a say in those\n\x20\x20nub config set --global {key} <value>"
            ));
        }
        let names = npmrc_names(key);
        let counts = names.iter().find(|name| npmrc_setting_counts(name));
        let to = |home: Home, key: &str, note: Option<String>| Route {
            home,
            key: key.to_string(),
            note,
        };
        let refuse = |ways: &[String]| {
            let why = not_read(dir, names.first().unwrap_or(&key));
            anyhow!("nub config set {key}: {why}{}", indented(ways))
        };

        if global {
            let user = aube::commands::npmrc::user_npmrc_path()
                .map_err(|report| anyhow!("nub config set --global {key}: {report}"))?;
            let read_anyway = setting.is_some_and(|meta| GLOBAL_INSTALLS.contains(&meta.name));
            if let Some(name) = counts.or(names.first().filter(|_| read_anyway)) {
                return Ok(to(Home::Npmrc(user), name, None));
            }
            let mut ways = Vec::new();
            if route(dir, key, false).is_ok_and(|route| route.note.is_none()) {
                ways.push(format!("for this project: nub config set {key} <value>"));
            } else {
                ways.extend(setting.and_then(for_one_command));
            }
            ways.extend(setting.and_then(for_every_project));
            let Some(name) = names.first() else {
                return Err(refuse(&ways));
            };
            let note = format!("nub: {}{}", not_read(dir, name), indented(&ways));
            return Ok(to(Home::Npmrc(user), name, Some(note)));
        }

        let in_yaml = setting.is_some_and(counts_in_yaml);
        if config::workspace_yaml_sets(dir, key) {
            if in_yaml {
                return Ok(to(Home::WorkspaceYaml, key, None));
            }
            return Err(anyhow!(
                "nub config set {key}: this project's pnpm-workspace.yaml sets it, which \
                 outranks .npmrc\n\x20\x20change it there"
            ));
        }
        let project = Home::Npmrc(config::project_dir(dir).join(".npmrc"));
        if let Some(name) = counts {
            return Ok(to(project, name, None));
        }
        // A project that declares no pnpm gets no file of pnpm's, and pnpm 12 stops on a
        // setting it doesn't know once the project pins it.
        let declares_pnpm = engine_context().declared_pnpm.is_some();
        if in_yaml && declares_pnpm && setting.is_some_and(|meta| !meta.not_in_pnpm) {
            return Ok(to(Home::WorkspaceYaml, key, None));
        }
        match setting {
            // Free-form, and maybe some other tool's.
            None => Ok(to(
                project,
                key,
                Some(format!("nub: {}", not_read(dir, key))),
            )),
            Some(meta) => Err(refuse(
                &for_one_command(meta).into_iter().collect::<Vec<_>>(),
            )),
        }
    }

    /// The refusal of a setting that takes more than one value, or of an entry in one that
    /// takes none.
    fn map_error(key: &str, setting: Option<&SettingMeta>) -> Option<anyhow::Error> {
        if let Some(meta) = setting {
            let map = meta.type_ == "object" && !meta.npm_shared;
            return map.then(|| map_setting_error(meta.name));
        }
        let (prefix, _) = key.split_once('.')?;
        let meta = setting_for_key(prefix)?;
        Some(match meta.type_ {
            "object" => map_entry_error(meta.name, key),
            _ => scalar_nested_error(meta, key),
        })
    }

    /// Whether this project's `pnpm-workspace.yaml` can set `meta`, a scalar.
    fn counts_in_yaml(meta: &SettingMeta) -> bool {
        let counts = |key: &&str| {
            let top_level = key.split('.').next().unwrap_or(key);
            aube_manifest::workspace::yaml_setting_counts(top_level)
        };
        engine_context().read_branded_pnpm_config
            && meta.type_ != "object"
            && !aube_settings::workspace_yaml_suppressed(meta)
            && meta.workspace_yaml_keys.iter().any(counts)
    }

    /// Why a `.npmrc` line for `key` does nothing in the project around `dir`.
    fn not_read(dir: &Path, key: &str) -> String {
        if aube_settings::is_pnpm_only_npmrc_key(key) {
            return format!("this project's package manager has no `{key}`");
        }
        match nub_core::pm::resolve::declared_pm_version(dir, "pnpm") {
            Some(version) if !npmrc_setting_counts(key) => {
                format!("this project uses pnpm {version}, which doesn't read `{key}` from .npmrc")
            }
            _ => format!("`{key}` can't be set in .npmrc"),
        }
    }

    /// What sets `meta` where no file does: an option of `nub install`, or else a variable.
    ///
    /// The settings table lists what the engine's own command line takes, so Nub's parser
    /// and the reader of the environment have to know a name before it is offered. A
    /// setting's first option takes its value, and the others are switches for one value.
    fn for_one_command(meta: &SettingMeta) -> Option<String> {
        if aube_settings::is_pnpm_only(meta.name) {
            let npm = meta.name == "autoInstallPeers"
                && engine_context().peer_hoisting == aube_util::PeerHoisting::Npm;
            return npm.then(|| "set npm's `legacy-peer-deps` instead".to_string());
        }
        let install = switches::replay(Cli::command(), &["install".to_string()], &[]);
        let takes = |option: &&str| install.flags.iter().any(|it| it.longs.contains(option));
        let option = meta.cli_flags.first().map(|it| it.trim_start_matches('-'));
        if let Some(option) = option.filter(takes) {
            return Some(format!("for one install: nub install --{option}=<value>"));
        }
        let mut vars = meta.env_vars.iter();
        let var = vars.find(|var| branded_env_alias_enabled(var))?;
        Some(format!("export `{var}`"))
    }

    /// What sets `meta` for the user where `~/.npmrc` doesn't: a field of `nub.jsonc`, or
    /// pnpm for its global file, which nub reads and never writes.
    fn for_every_project(meta: &SettingMeta) -> Option<String> {
        let name = meta.name;
        if name == "verifyDepsBeforeRun" {
            let command = "nub config set --global verifyDeps <value>";
            return Some(format!("for every project: {command}"));
        }
        let read = engine_context().read_pnpm_global_config;
        (read && pnpm_settings::settable_globally(meta)).then(|| {
            format!(
                "for every project on pnpm 11 or later: pnpm config set --global {name} <value>"
            )
        })
    }

    fn indented(lines: &[String]) -> String {
        lines
            .iter()
            .map(|line| format!("\n\x20\x20{line}"))
            .collect()
    }

    /// The names that `.npmrc` has for what `key` names, `key` first if it is one: none
    /// for a setting that can't be there, and `key` alone if it names no setting.
    fn npmrc_names(key: &str) -> Vec<&str> {
        let Some(meta) = setting_for_key(key) else {
            return vec![key];
        };
        // `//host/:_authToken` and `@scope:registry` stand for keys that name no setting.
        let literal = |name: &&str| !name.starts_with("//") && !name.contains(':');
        let mut names: Vec<&str> = meta.npmrc_keys.iter().copied().filter(literal).collect();
        names.sort_by_key(|name| *name != key);
        names
    }

    /// Mirror of the engine's `is_npm_shared_key` (crate-private at the
    /// pinned API): per-host auth/cert templates, scoped registries, and
    /// settings flagged `npmShared` in the settings registry.
    pub(super) fn is_npm_shared_key(key: &str) -> bool {
        if key.starts_with("//") {
            return true;
        }
        if let Some(rest) = key.strip_prefix('@')
            && rest.ends_with(":registry")
        {
            return true;
        }
        setting_for_key(key).is_some_and(|meta| meta.npm_shared)
    }

    /// Mirror of the engine's `setting_for_key`: canonical name first,
    /// then any alias surface (npmrc/yaml/env/cli spellings).
    fn setting_for_key(key: &str) -> Option<&'static SettingMeta> {
        meta::find(key).or_else(|| {
            meta::all().find(|meta| {
                meta.npmrc_keys.contains(&key)
                    || meta.workspace_yaml_keys.contains(&key)
                    || meta.env_vars.contains(&key)
                    || meta.cli_flags.contains(&key)
            })
        })
    }

    /// Minimal format-preserving `.npmrc` edit: the first line defining
    /// any swept spelling is replaced in place, later duplicates drop,
    /// everything else (comments, unrelated keys, ordering) is untouched;
    /// a missing key goes after the other settings. A `[section]` and every
    /// line after it is left alone, since no reader takes a key there.
    /// Unlike [`config::set_in_npmrc`], it leaves the file's mode alone.
    pub(crate) fn npmrc_set(
        path: &Path,
        sweep: &[String],
        write_key: &str,
        value: &str,
    ) -> Result<()> {
        npmrc_replace(path, sweep, &[(write_key.to_string(), value.to_string())])
    }

    /// [`npmrc_set`] for any number of lines in place of the swept ones, none included.
    pub(crate) fn npmrc_replace(
        path: &Path,
        sweep: &[String],
        lines: &[(String, String)],
    ) -> Result<()> {
        // Only a missing file is empty, as in the engine's `NpmrcEdit::load`:
        // reading an unreadable file (UTF-16, say) as empty would replace it.
        let original = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let mut out: Vec<String> = Vec::new();
        let mut written = lines.is_empty();
        let assignments = lines.iter().map(|(key, value)| {
            format!("{}={}", aube_npmrc::encode(key), aube_npmrc::encode(value))
        });
        let assignments: Vec<String> = assignments.collect();
        let (mut in_section, mut found) = (false, false);
        for line in aube_npmrc::lines(&original) {
            in_section |= aube_npmrc::is_section_header(line);
            let defines_key = !in_section
                && aube_npmrc::entries(line).iter().any(|(k, _)| {
                    let base = aube_settings::npmrc_base_key(k);
                    sweep.iter().any(|s| s == k || s == base)
                });
            found |= defines_key;
            if defines_key {
                if !written {
                    out.extend(assignments.iter().cloned());
                    written = true;
                }
            } else {
                out.push(line.to_string());
            }
        }
        if lines.is_empty() && !found {
            return Ok(());
        }
        if !written {
            let at = aube_npmrc::setting_insert_index(&out);
            out.splice(at..at, assignments);
        }
        let mut text = out.join("\n");
        text.push('\n');
        std::fs::write(path, text)
            .with_context(|| format!("failed to write {}", path.display()))?;
        aube_registry::config::reread_npmrc();
        Ok(())
    }

    fn map_setting_error(name: &str) -> anyhow::Error {
        anyhow!(
            "nub config set {name}: `{name}` is a workspace map setting and can't be set as a single value\n\
             \x20\x20edit `{name}:` in pnpm-workspace.yaml instead (one entry per line)"
        )
    }

    fn map_entry_error(map: &str, key: &str) -> anyhow::Error {
        let extra = if map == "allowBuilds" {
            "\n\x20\x20(for dependency build scripts, `nub approve-builds` manages this list)"
        } else {
            ""
        };
        anyhow!(
            "nub config set {key}: workspace map settings live in pnpm-workspace.yaml\n\
             \x20\x20add the entry under `{map}:` there — `.npmrc` lines for map entries are not read{extra}"
        )
    }

    fn scalar_nested_error(meta: &SettingMeta, key: &str) -> anyhow::Error {
        anyhow!(
            "nub config set {key}: `{}` is a scalar setting (type `{}`) and has no nested namespace\n\
             \x20\x20set it directly: nub config set {} <value>",
            meta.name,
            meta.type_,
            meta.name
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shared_predicate_mirrors_the_settings_registry() {
            // Self-consistency against the generated metadata: every
            // canonical name classifies exactly per its npmShared flag, so
            // upstream registry changes surface here instead of silently
            // re-routing writes.
            for meta in meta::all() {
                assert_eq!(
                    is_npm_shared_key(meta.name),
                    meta.npm_shared,
                    "{} must classify per its npmShared flag",
                    meta.name
                );
            }
            // The two pattern surfaces the registry can't carry per-key.
            assert!(is_npm_shared_key("//registry.npmjs.org/:_authToken"));
            assert!(is_npm_shared_key("@myorg:registry"));
            // Unknown keys are not shared → project `.npmrc`.
            assert!(!is_npm_shared_key("totally-unknown-key"));
        }

        /// The kinds of project, by what `packageManager` declares, each with the settings
        /// that no file of the project can set, the ones that take more than one value
        /// aside.
        const KINDS: &[(&str, &[&str])] = &[
            ("", NPMRC),
            ("nub@0.11.8", NPMRC),
            ("npm@12.2.0", NPMRC_OF_NPM_AND_BUN),
            ("yarn@1.22.22", NPMRC),
            ("yarn@4.9.2", NPMRC),
            ("bun@1.5.0", NPMRC_OF_NPM_AND_BUN),
            ("deno@2.5.0", NPMRC),
            ("pnpm@9.15.9", NPMRC),
            ("pnpm@10.4.1", NPMRC),
            ("pnpm@10.12.0", NPMRC_AND_YAML),
            ("pnpm@10.34.9", NPMRC_AND_YAML),
            ("pnpm@11.29.1", YAML),
            ("pnpm@12.30.1", YAML),
        ];
        const NPMRC: &[&str] = &[
            "addMissingPeerTypes",
            "autoDedupe",
            "dedupeInjectedDeps",
            "globalBinDir",
            "globalDir",
            "lockfile.includeResolutionSettings",
        ];
        const NPMRC_OF_NPM_AND_BUN: &[&str] = &[
            "addMissingPeerTypes",
            "autoDedupe",
            "autoInstallPeers",
            "dedupeInjectedDeps",
            "globalBinDir",
            "globalDir",
            "lockfile.includeResolutionSettings",
            "lockfileDir",
        ];
        const NPMRC_AND_YAML: &[&str] = &[
            "globalBinDir",
            "globalDir",
            "lockfile.includeResolutionSettings",
        ];
        const YAML: &[&str] = &[
            "color",
            "globalBinDir",
            "globalDir",
            "loglevel",
            "stateDir",
            "symlink",
        ];

        /// `config set` writes to where an install in the same folder reads, or says that
        /// this project doesn't read it from there: each setting, the project's and the
        /// user's, in each kind of project. And `config delete` takes it back.
        ///
        /// A kind has a process of its own, because the home folder, the current one, and
        /// the engine's policy belong to the whole process.
        #[test]
        fn what_config_set_writes_is_read_back() {
            const KIND: &str = "__NUB_TEST_KIND";
            if let Ok(kind) = std::env::var(KIND) {
                return set_and_delete_each_setting(&kind);
            }
            let temp = tempfile::tempdir().unwrap();
            let name = module_path!().split_once("::").unwrap().1;
            let name = format!("{name}::what_config_set_writes_is_read_back");
            let kept = ["PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR"];
            let mut children = Vec::new();
            for (at, (kind, _)) in KINDS.iter().enumerate() {
                let project = temp.path().join(at.to_string()).join("project");
                let home = temp.path().join(at.to_string()).join("home");
                std::fs::create_dir_all(&project).unwrap();
                std::fs::create_dir_all(&home).unwrap();
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name])
                    .env_clear()
                    .envs(
                        kept.iter()
                            .filter_map(|key| Some((key, std::env::var_os(key)?))),
                    )
                    .envs([("HOME", &home), ("USERPROFILE", &home)])
                    .env(KIND, kind)
                    .current_dir(&project)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn();
                children.push((kind, child.unwrap()));
            }
            let mut failed = String::new();
            for (kind, child) in children {
                let output = child.wait_with_output().unwrap();
                let output = String::from_utf8_lossy(&output.stdout);
                if !output.contains("1 passed") {
                    // After what `config set` and `config delete` print for each setting.
                    let why = output.split_once("panicked at").map_or(&*output, |it| it.1);
                    failed.push_str(&format!("`{kind}`: {why}\n"));
                }
            }
            assert!(failed.is_empty(), "{failed}");
        }

        fn set_and_delete_each_setting(kind: &str) {
            let project = |dir: PathBuf| {
                std::fs::create_dir_all(&dir).unwrap();
                let manifest = match kind {
                    "" => "{}".to_string(),
                    pin => format!(r#"{{"packageManager":"{pin}"}}"#),
                };
                std::fs::write(dir.join("package.json"), manifest).unwrap();
                dir
            };
            let root = project(std::env::current_dir().unwrap());
            crate::pm_engine::engine_brand_preflight();
            let user = aube::commands::npmrc::user_npmrc_path().unwrap();

            let maps = |meta: &&SettingMeta| meta.type_ == "object" && !meta.npm_shared;
            let (mut lost, mut refused) = (Vec::new(), Vec::new());
            for meta in meta::all().filter(|meta| !maps(meta)) {
                let key = meta.name;
                let before = config::effective_value(&root, key).unwrap();
                let value = another_value(meta, before.as_deref());
                if let Some(advice) = for_one_command(meta)
                    && !can_be_followed(&advice, meta, &value)
                {
                    lost.push(format!("{key}: {advice}"));
                }
                for global in [false, true] {
                    // The engine keeps what it read in a folder, so each has its own.
                    let dir = project(root.join(format!("{key}-{global}")));
                    let route = match route(&dir, key, global) {
                        Ok(route) => route,
                        Err(_) if global => {
                            assert!(npmrc_names(key).is_empty(), "{key} fits in ~/.npmrc");
                            continue;
                        }
                        Err(_) => {
                            refused.push(key);
                            continue;
                        }
                    };
                    let what = format!("{key}={value} --global={global}");
                    route.write(&dir, &value).unwrap();
                    let read = config::effective_value(&dir, key).unwrap();
                    let silent = (read.as_ref() == Some(&value)) == route.note.is_some();
                    // Another reader takes these two, whatever the project is.
                    if silent && !GLOBAL_INSTALLS.contains(&key) {
                        let file = route.file_name();
                        lost.push(format!("{what} is in {file}, read as {read:?}"));
                    }
                    config::delete(&dir, key, global).unwrap();
                    for file in [&user, &dir.join(".npmrc"), &dir.join("pnpm-workspace.yaml")] {
                        let left = std::fs::read_to_string(file).unwrap_or_default();
                        if !left.is_empty() {
                            lost.push(format!("{what}, deleted, is left in {file:?}: {left:?}"));
                        }
                    }
                }
            }
            assert!(lost.is_empty(), "{}", lost.join("\n"));
            // The engine has an option for each of these, and `nub install` for the first.
            let said = |key| for_one_command(meta::find(key).unwrap()).unwrap();
            let option = "for one install: nub install --node-linker=<value>";
            assert_eq!(said("nodeLinker"), option);
            let variable = "export `npm_config_resolution_mode`";
            assert_eq!(said("resolutionMode"), variable);
            let (_, expected) = KINDS.iter().find(|(it, _)| *it == kind).unwrap();
            refused.sort_unstable();
            assert_eq!(refused, *expected, "refused for the project");

            // These take more than one value, or none.
            for key in ["allowBuilds", "allowBuilds.esbuild", "autoInstallPeers.x"] {
                assert!(route(&root, key, false).is_err() && route(&root, key, true).is_err());
            }
            // And this may be some other tool's, which reads all of `.npmrc`.
            let other = route(&root, "some-custom-key", false).unwrap();
            assert_eq!(other.file_name(), ".npmrc");
            let pnpm_11 = kind.starts_with("pnpm@11") || kind.starts_with("pnpm@12");
            assert_eq!(other.note.is_some(), pnpm_11);
        }

        /// Whether `advice` gives `meta` a value: Nub's parser takes the command, or the
        /// setting is read from the variable. npm's own setting is another test's.
        fn can_be_followed(advice: &str, meta: &SettingMeta, value: &str) -> bool {
            if aube_settings::is_pnpm_only(meta.name) {
                return true;
            }
            if let Some((_, option)) = advice.split_once("nub install ") {
                let option = option.replace("<value>", value);
                let words = ["install".to_string(), option];
                let words = switches::normalize(Cli::command(), &words, &[]).unwrap();
                let argv = std::iter::once("nub").chain(words.iter().map(String::as_str));
                let argv: Vec<_> = argv.map(std::ffi::OsStr::new).collect();
                return Cli::try_parse_from(&argv).is_ok();
            }
            let variable = advice.split('`').nth(1).unwrap().to_string();
            aube_settings::values::env_source(meta.name, &[(variable, value.to_string())]).is_some()
        }

        /// A value for `meta` that isn't the one it has.
        fn another_value(meta: &SettingMeta, now: Option<&str>) -> String {
            let values: Vec<&str> = match meta.type_ {
                "bool" => vec!["true", "false"],
                "int" => vec!["7"],
                "list<string>" => vec!["a,b"],
                "object" | "url" => vec!["https://example.com/"],
                choices if choices.starts_with('"') => {
                    choices.split('"').skip(1).step_by(2).collect()
                }
                _ => vec!["/x"],
            };
            let other = values.iter().find(|value| now != Some(value));
            other.unwrap().to_string()
        }

        #[test]
        fn a_setting_keeps_the_spelling_it_is_given_in() {
            assert_eq!(npmrc_names("autoInstallPeers")[0], "autoInstallPeers");
            assert_eq!(npmrc_names("auto-install-peers")[0], "auto-install-peers");
            assert_eq!(npmrc_names("my-team-flag"), ["my-team-flag"]);
        }

        #[test]
        fn npmrc_set_replaces_aliases_in_place_and_preserves_the_rest() {
            let names = |key| {
                npmrc_names(key)
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(".npmrc");
            std::fs::write(
                &path,
                "# keep me\nregistry=https://example.com\nauto-install-peers=true\nautoInstallPeers=true\n",
            )
            .unwrap();

            npmrc_set(
                &path,
                &names("auto-install-peers"),
                "auto-install-peers",
                "false",
            )
            .unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                text, "# keep me\nregistry=https://example.com\nauto-install-peers=false\n",
                "first alias line replaced in place, duplicate alias swept, rest preserved"
            );

            // A `key[]=` list is the same key, so it goes too.
            std::fs::write(
                &path,
                "public-hoist-pattern[]=a\nregistry=https://example.com\npublic-hoist-pattern[]=b\n",
            )
            .unwrap();
            npmrc_set(
                &path,
                &names("public-hoist-pattern"),
                "public-hoist-pattern",
                "c",
            )
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "public-hoist-pattern=c\nregistry=https://example.com\n"
            );

            // Missing key appends.
            npmrc_set(&path, &["store-dir".to_string()], "store-dir", "/tmp/s").unwrap();
            assert!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .ends_with("store-dir=/tmp/s\n")
            );

            // A `[section]` holds no settings: the write goes above it, and the
            // same key inside it stays.
            std::fs::write(&path, "store-dir=/a\n[meta]\nstore-dir=/x\n").unwrap();
            npmrc_set(&path, &["store-dir".to_string()], "store-dir", "/b").unwrap();
            npmrc_set(&path, &["registry".to_string()], "registry", "https://r/").unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "store-dir=/b\nregistry=https://r/\n[meta]\nstore-dir=/x\n"
            );

            // A lone `\r` ends a setting for every reader, so the line after it
            // is another setting and stays.
            std::fs::write(&path, "cafile=/old\rregistry=https://r/\r").unwrap();
            npmrc_set(&path, &["cafile".to_string()], "cafile", "/new").unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "cafile=/new\nregistry=https://r/\n"
            );
        }

        /// A `.npmrc` that exists but is not UTF-8 (a Windows shell redirect
        /// writes UTF-16) must stop the write; reading it as empty would
        /// replace the file with the one line being set.
        #[test]
        fn npmrc_set_refuses_an_unreadable_npmrc_rather_than_replacing_it() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(".npmrc");
            let utf16 = b"\xff\xfer\x00e\x00g\x00=\x00x\x00\n\x00";
            std::fs::write(&path, utf16).unwrap();
            let result = npmrc_set(&path, &["store-dir".to_string()], "store-dir", "/tmp/s");
            assert!(result.is_err(), "an unreadable .npmrc must be an error");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                utf16,
                "the existing .npmrc must be left byte-for-byte untouched"
            );
        }
    }
}
