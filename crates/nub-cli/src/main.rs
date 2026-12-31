// `collapsible_if` fires on nested `if let { if let }` now that the workspace
// MSRV supports let chains; collapsing every site is cosmetic churn
// (and would diverge nub-native's verbatim get-tsconfig mirror), so allow it.
#![allow(clippy::collapsible_if)]

// `println!` and its siblings wait for a slow reader. Unit tests keep std's, whose text the
// harness captures.
#[cfg_attr(not(test), macro_use)]
extern crate nub_output;

mod agent;
mod cli;
#[cfg(test)]
mod cli_reference;
mod command_groups;
// `nub compile` (spike): heavy compile-time deps (rolldown, libsui, zstd) live
// behind the `compile` feature so the default CLI build and CI cheap-gate matrix
// don't pay for them. The subcommand parses either way; without the feature its
// handler errors with a build hint.
#[cfg(feature = "compile")]
mod compile;
mod config;
mod config_fields;
mod content_mappers;
mod dynamic_phantom;
mod env_owner;
mod gitignore;
mod init;
mod install_engine;
mod jsonc;
mod leading;
mod nubx_consent;
mod phantom_scan;
mod pm_engine;
mod prefix;
mod project_config;
mod self_shim;
mod setting_options;
mod shim_renewal;
mod switches;
mod verify_deps;

use anyhow::Result;
use std::io::Write as _;

// nub binary only — keep out of crates/nub-native (the cdylib in Node).
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let exit_code = run().unwrap_or_else(|error| {
        // As Rust prints the error that `main` returns, but it wouldn't wait for the reader.
        let _ = writeln!(nub_output::stderr(), "Error: {error:?}");
        1
    });
    nub_core::node::spawn::exit(exit_code)
}

fn run() -> Result<i32> {
    // Ahead of everything that opens a file.
    nub_core::node::spawn::remember_given_files();

    // Before this process counts itself or takes anything out of its environment, as a
    // shim of an older nub starts the newer one here.
    //
    // SAFETY: no other thread exists yet.
    if let Some(code) = unsafe { shim_renewal::at_start() } {
        nub_core::node::spawn::exit(code)
    }

    // Next: a fresh invocation's ambient environment must be restored before
    // config discovery or logging can observe it, and the restore mutates the
    // process environment, which is only sound while nub is single-threaded.
    cli::normalize_invocation_environment()?;

    // Embedder identity before any subsystem initialization. Every
    // brand-scoped path the engine derives — cache root, data root, config
    // home — flows from `aube_util::embedder()`, which falls back to the
    // *aube* profile whenever the OnceLock is unset. Registering only inside
    // `engine_brand_preflight` left that fallback live on every non-PM path,
    // so `nub run` wrote the engine's node-gyp shim to `<cache>/aube/...` and
    // exported that path to scripts as `npm_config_node_gyp`. Registering here
    // makes the fallback structurally unreachable in the nub binary rather
    // than fixing one call site at a time; preflight still re-registers
    // (set-once, idempotent) so pm_engine stays self-contained under test.
    pm_engine::identity::register();
    // nub-core's `.npmrc` readers and pnpm-named-file gates run on non-PM paths
    // too (provisioning, `nub run`), so they get the incumbent detection here.
    pm_engine::register_incumbent_probe();

    // Engine-aware subscriber: surfaces the embedded engine's warning
    // channel (brand-rewritten) by default; RUST_LOG still owns the
    // filter when set. See pm_engine::log.
    pm_engine::log::init();

    cli::run().or_else(pm_engine::present::emit_error)
}
