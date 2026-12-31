//! nub-launcher — the runtime half of `nub compile` (the denort-style model).
//!
//! At compile time `nub compile` injects a payload section into a copy of this
//! binary (JS bundle, and for the default shape a zstd-compressed Node) and ad-hoc
//! re-signs it. At runtime the launcher:
//!   1. reads its own payload section,
//!   2. acquires Node — `embed` shape decompresses the bundled Node into nub's
//!      shared cache once (skipping when a compatible Node is already cached), or on
//!      Linux into memory where no folder can hold it;
//!      `smol` shape discovers an existing Node, else downloads one via
//!      curl/wget and extracts it through nub-core's capped archive reader,
//!   3. extracts the bundled app into the cache,
//!   4. injects version-appropriate Node flags via nub-core's `compute_inject_flags`,
//!      and hands over the compiled bootstrap — as a `--require` preload, or as a
//!      path for the preamble to bootstrap from (`configure_compiled_bootstrap`),
//!   5. runs Node on the app entry: on Unix by `exec`ing it in place of this
//!      process; on Windows as a child, forwarding signals + the exit code
//!      (nub-core's `run_in_place`, with the machinery of `nub run`).
//!
//! Node's code is the official build's — never patched. The compile preamble
//! restores `process.execPath` to this outer compiled launcher, matching the
//! process identity exposed by other compiled executable runtimes.

// Match the workspace convention (nub-core/nub-cli): collapsing nested `if let {
// if }` into let-chains is cosmetic churn, so allow it.
#![allow(clippy::collapsible_if)]

mod cache;
mod hidden;
#[cfg(target_os = "linux")]
mod in_memory;
mod libatomic;
mod on_disk;
mod ui;

use std::borrow::Cow;
use std::ffi::OsString;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use nub_core::compile::{self, AppFile, Manifest, PayloadView, Shape, is_safe_relative_name};
use nub_core::install_lock;
use nub_core::kept;
use nub_core::node::{
    discovery, flags, spawn,
    startup::StartFailure,
    version::{NodeVersion, VersionPin},
};
use nub_core::unpacked;
use nub_core::version_management::download::{WGET_STALL_ARGS, run_curl};
use nub_core::version_management::{extract_verified_node_archive, parse_target_spec};
use ui::FirstRun;

/// Internal launcher control channel. The values are set only by Nub's compile
/// verifier and release CI; application arguments are never reserved.
const INTERNAL_MODE_ENV: &str = "__NUB_COMPILED_LAUNCHER_MODE";
/// Private process-identity channel. The launcher always overwrites this on the
/// child Command, so an inherited value can never spoof the compiled executable.
const COMPILED_EXEC_PATH_ENV: &str = "__NUB_COMPILED_EXEC_PATH";
/// The extracted bootstrap's path, for a payload the preamble bootstraps itself
/// (`Manifest::standalone_preamble`). Consumed by `runtime/compile-record.mjs`
/// before application code runs, so no child inherits it.
const COMPILED_BOOTSTRAP_ENV: &str = "__NUB_COMPILED_BOOTSTRAP";

/// The flags an INLINE artifact would have had in `process.execArgv`, as a JSON
/// array. `-e` puts the script itself there instead, and the compiled bootstrap
/// consumes this and restores the real set before application code runs.
const COMPILED_EXEC_ARGV_ENV: &str = "__NUB_COMPILED_EXEC_ARGV";

#[derive(Debug, PartialEq, Eq)]
enum InternalMode {
    Probe,
    Licenses,
}

fn internal_mode(args: &[OsString], mode: Option<&str>) -> Option<InternalMode> {
    match mode {
        // The verifier supplies no application arguments. A user running an app
        // with an empty argv never has this internal environment value.
        Some("probe") if args.len() == 1 => Some(InternalMode::Probe),
        // Release CI's embedded-notice gate. It rides this private channel
        // rather than a reserved argument spelling so that a compiled app keeps
        // its whole argv surface: no flag a publisher might already use is
        // intercepted, at any argument count.
        Some("licenses") if args.len() == 1 => Some(InternalMode::Licenses),
        _ => None,
    }
}

fn main() {
    // Elsewhere Node takes the place of this process, and has its files.
    #[cfg(windows)]
    spawn::remember_given_files();
    std::process::exit(run());
}

/// Startup phase timing, emitted to stderr only when `__NUB_LAUNCHER_TIMING` is set.
///
/// A compiled artifact's warm start is the product's headline number and it is
/// assembled from a dozen small steps across two processes, so "which step" is not
/// answerable by reading the code — every attempt to attribute it by reasoning has
/// been wrong. This makes the split observable in the shipped binary at the cost of
/// one env lookup per phase on a path that is already doing filesystem work.
static LAUNCH_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
static TIMING_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn timing_enabled() -> bool {
    *TIMING_ON.get_or_init(|| std::env::var_os("__NUB_LAUNCHER_TIMING").is_some())
}

fn phase(name: &str) {
    if !timing_enabled() {
        return;
    }
    let t0 = LAUNCH_T0.get_or_init(std::time::Instant::now);
    eprintln!(
        "[nub-timing] {:>8.2} ms  {name}",
        t0.elapsed().as_secs_f64() * 1000.0
    );
}

/// `phase` for a message that costs something to build. The closure is not called
/// when timing is off, so the `format!` never allocates on a normal launch — which
/// matters because these sit inside the per-file cache comparison.
fn phase_with(f: impl FnOnce() -> String) {
    if timing_enabled() {
        phase(&f());
    }
}

fn run() -> i32 {
    LAUNCH_T0.get_or_init(std::time::Instant::now);
    phase("process entry");
    let args: Vec<OsString> = std::env::args_os().collect();
    match internal_mode(&args, std::env::var(INTERNAL_MODE_ENV).ok().as_deref()) {
        Some(InternalMode::Probe) => {
            // Compile-time self-check: `nub compile` runs this on the produced
            // binary to catch an under-padded / corrupt section injection (which
            // traps with SIGILL) BEFORE shipping it to the user. Exercises the
            // section-read + decode + String allocation path without extracting
            // or spawning Node.
            return probe();
        }
        Some(InternalMode::Licenses) => return print_licenses(),
        _ => {}
    }

    let section = match libsui::find_section(compile::SECTION_NAME) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            eprintln!(
                "nub: this executable carries no compiled payload (it is a bare launcher template)"
            );
            return 70;
        }
        Err(e) => {
            eprintln!("nub: could not read the compiled payload: {e}");
            return 70;
        }
    };

    phase("section found");
    let view = match compile::decode(section) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("nub: {e:#}");
            return 70;
        }
    };
    phase("payload decoded");
    // Before the first spawn of any kind: `--hide-console` has to cover the
    // first-run helpers (`curl`, `icacls`, the `node --version` probe) as well as
    // Node itself, and they run from several modules.
    hidden::arm(view.manifest.hide_console);
    phase_with(|| format!("hidden console: {}", hidden::state()));

    let launcher_path =
        match std::env::current_exe().context("resolving the compiled executable path") {
            Ok(path) => path,
            Err(e) => {
                eprintln!("nub: {e:#}");
                return 1;
            }
        };

    phase("current_exe resolved");
    match launch(&view, &launcher_path) {
        Ok(status) => exit_code(status),
        Err(e) => {
            eprintln!("nub: {e:#}");
            1
        }
    }
}

fn launch(view: &PayloadView<'_>, launcher_path: &Path) -> Result<ExitStatus> {
    // Prove a usable external `--smol` Node before resolving the cache. That
    // Node executes outside the cache, so its app payload may live on a writable
    // noexec volume. Cache-owned Nodes and every provisioning path still require
    // an executable cache. The discovery result is threaded into acquisition so
    // PATH's `node --version` is never spawned twice.
    let external_node = match view.manifest.shape {
        Shape::Smol => discover_external_smol_node(&view.manifest)?,
        Shape::Embed => None,
    };
    #[cfg(target_os = "linux")]
    let mut node_in_memory = None;

    // An INLINE payload materializes no app files at all — the bootstrap arrives as
    // `-e` and every chunk is served to `import()` straight out of this executable
    // — so a `--smol` build whose Node was already on the machine needs no writable
    // directory, not even to probe for one. That is the case the mode exists for: a
    // distroless image, a `noexec` mount, a read-only `HOME`, where resolving a
    // cache is itself the failure. Every other combination still resolves one,
    // because the Node has to be unpacked or provisioned into it.
    let inline_discovered = match (view.manifest.inline_app, &external_node) {
        (true, Some(found)) => Some(found.clone()),
        _ => None,
    };
    // What this program runs from, kept from other programs' cleanups until it ends.
    let mut in_use = Vec::new();
    let ((node_path, version, origin), base, app_dir) = match inline_discovered {
        Some(found) => {
            phase("ARM: inline payload + discovered Node — no cache resolved");
            // No first-run notice: nothing is being unpacked or downloaded. The
            // notice exists to explain a multi-second silent startup, and this path
            // has none.
            (found, None, None)
        }
        None => {
            let cache_use = cache_use_for(
                &view.manifest.shape,
                external_node.is_some(),
                view.has_executable_file(),
            );

            // Resolved ONCE and threaded through: every write this process makes
            // lands under the one directory that was proven writable, and the probe
            // (a mkdir plus a zero-byte file) is not repeated per payload. A
            // candidate already holding this payload's artifacts skips the write
            // half of that probe.
            let app_only = |dir: &Path| {
                app_is_usable(view, &app_cache_dir(dir, &view.manifest))
                    .then_some(CacheWarm::AppOnly)
            };
            let needed = |dir: &Path| left_to_unpack(view, dir);
            let resolved = cache::resolve(cache_use, &needed, &|dir: &Path| {
                if external_node.is_some() {
                    app_only(dir)
                } else {
                    verify_warm_cache(view, dir).map(CacheWarm::Managed)
                }
            });
            #[cfg(target_os = "linux")]
            let (resolved, external_node) = match resolved {
                Err(no_folder) if view.manifest.shape == Shape::Embed => {
                    let (resolved, node) = in_memory::unpack(view, no_folder, &app_only)?;
                    let version = view.manifest.node_version.parse()?;
                    let found = (node.path(), version, NodeOrigin::Managed);
                    node_in_memory = Some(node);
                    (Ok(resolved), Some(found))
                }
                resolved => (resolved, external_node),
            };
            let resolved = resolved?;
            phase("cache::resolve (incl. warm verify)");
            let base = resolved.path;
            clean_cache(&base, &view.manifest);
            phase("cache cleanup");
            let notice = FirstRun::new(view.manifest.install_message.as_deref());

            let (mut node, mut app_dir) = match (external_node, resolved.warm) {
                (Some(found), Some(CacheWarm::AppOnly)) => {
                    (found, Some(app_cache_dir(&base, &view.manifest)))
                }
                (Some(found), None) => (found, ensure_app_unless_inline(view, &base)?),
                (None, Some(CacheWarm::Managed(warm))) => {
                    phase("ARM: warm managed (fast path)");
                    let version = view
                        .manifest
                        .node_version
                        .parse()
                        .unwrap_or_else(|_| NodeVersion::new(22, 15, 0));
                    (
                        (warm.node_path, version, NodeOrigin::Managed),
                        (!view.manifest.inline_app).then_some(warm.app_dir),
                    )
                }
                (None, None) => {
                    phase("ARM: COLD — acquire_node + ensure_app");
                    let n = acquire_node(view, &base, &notice)?;
                    phase("  acquire_node done");
                    let a = ensure_app_unless_inline(view, &base)?;
                    phase("  ensure_app done");
                    (n, a)
                }
                // The warm callback ties its variant to `external_node`; retaining
                // this arm makes a future callback refactor fail closed rather than
                // executing a cache Node from a data-only cache.
                _ => bail!("cache warm state did not match the selected Node source"),
            };
            // Held before the last look at them. Another program's cleanup that was
            // already removing one leaves it missing here, and it is unpacked again. A
            // cleanup takes a whole directory in one step, so its marker tells.
            in_use = hold_unpacked(&base, &node.0, app_dir.as_deref());
            let node_is_gone = !node.0.is_file();
            if node_is_gone
                || app_dir
                    .as_deref()
                    .is_some_and(|dir| !completion_marker_is_ready(dir))
            {
                if node_is_gone {
                    node = acquire_node(view, &base, &notice)?;
                }
                app_dir = ensure_app_unless_inline(view, &base)?;
                in_use = hold_unpacked(&base, &node.0, app_dir.as_deref());
            }
            // Resolution proves the whole cache namespace cannot be renamed by
            // another principal. Repeat the read-only gate after extraction and
            // immediately before handing its paths to Command so deployment-time
            // ACL/mode changes cannot turn a validated cache into a cross-principal
            // execution handoff.
            phase("node + app resolved");
            cache::revalidate(&base).context("revalidating the executable cache namespace")?;
            phase("cache revalidated");
            // Hand the terminal back BEFORE anything the app might print — the box
            // lives on the alternate screen, so this restores the user's scrollback
            // intact.
            notice.finish();
            (node, Some(base), app_dir)
        }
    };
    // `cache::resolve` canonicalizes `app_dir`'s root, so these are absolute paths
    // to files already covered by the warm-cache readiness checks. They are
    // the only two cache paths that leave Rust and become Node arguments, so the
    // verbatim spelling stops here (see `node_argument`).
    let extracted = app_dir.as_ref().map(|dir| {
        (
            node_argument(&dir.join(&view.manifest.entry), cfg!(windows)),
            node_argument(&dir.join(compile::COMPILE_BOOTSTRAP_NAME), cfg!(windows)),
        )
    });

    let user_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let node_options = std::env::var("NODE_OPTIONS").ok();
    // A DISCOVERED Node is intersected with what the binary actually accepts; a
    // MANAGED one takes the version band alone. The probe is what stops an
    // open-ended `Unflag [lo, ∞)` band from injecting a flag Node has since
    // hard-removed (`--experimental-permission` died at 24.0) and aborting startup
    // — and it is also the backstop for a version inferred from a directory name
    // that lies. Skipping it for a Node nub embedded or just provisioned keeps the
    // common path at zero extra spawns; `accepted_env_flags` caches per
    // (path, version, mtime), so even the discovered path pays the probe once.
    let accepted = match origin {
        NodeOrigin::Managed => None,
        NodeOrigin::Discovered | NodeOrigin::Shim => {
            discovery::accepted_env_flags(&node_path, &version)
        }
    };
    phase("  flags: accepted_env_flags");
    let mut inject = flags::compute_inject_flags(
        version.clone(),
        // The compiled entry is already the first positional argument to Node;
        // everything in `user_args` follows it and is application argv, not Node
        // argv. Only inherited NODE_OPTIONS is a user-controlled Node flag channel.
        &[],
        node_options.as_deref(),
        false,
        accepted.as_ref(),
    );
    phase("  flags: compute_inject_flags");
    // Compiled launchers need the closed 22.4–<25 experimental flag band for
    // sessionStorage. Their compile preamble can neutralize the flag's throwing
    // localStorage getter, but this launcher never synthesizes a storage file or
    // claims persistent localStorage is available. The program can, with a file in
    // `--node-options`.
    let (inject_webstorage, neutralize_localstorage) = compile_webstorage_policy(
        &version,
        &view.manifest.node_flags,
        node_options.as_deref(),
        accepted.as_ref(),
    );
    if inject_webstorage {
        inject.push("--experimental-webstorage");
    }
    // Matrix-derived ARGV-only V8 unflags (`Mitigation::UnflagArgv`). These bypass
    // `compute_inject_flags` for the same reason they do in nub-core's spawn path:
    // Node refuses them in NODE_OPTIONS, so they are absent from the accepted-flag
    // set that gates Stage 4. `user_args` is empty here — everything after the
    // compiled entry is application argv — so no user polarity can be present.
    // Skip the probe for a Node nub provisioned or embedded itself, matching why
    // `accepted_env_flags` is skipped above: its accepted flags follow from its version,
    // and the launcher is the hot path.
    //
    // A sealed graph skips these rows entirely, and the runtime V8 rows with them.
    // They enable in-progress JS syntax in files Node PARSES at runtime; a payload
    // with no `--external` and no retained computed `import()` has no such files,
    // and a non-default V8 flag costs ~6 ms of warm start by invalidating Node's
    // embedded builtin code cache (see `Manifest::sealed_module_graph`).
    let (argv_only, runtime_v8) = if view.manifest.sealed_module_graph {
        (Vec::new(), Vec::new())
    } else {
        let argv_probe_path = match origin {
            NodeOrigin::Managed => None,
            NodeOrigin::Discovered | NodeOrigin::Shim => Some(node_path.as_path()),
        };
        (
            flags::argv_inject_flags(argv_probe_path, &version, &[]),
            flags::runtime_inject_flags(argv_probe_path, &version, &[]),
        )
    };
    inject.extend(argv_only.iter().copied());
    phase("  flags: argv_inject_flags");

    let mut cmd = Command::new(node_path.as_os_str());
    if let Some((_, bootstrap)) = &extracted {
        configure_compiled_bootstrap(&mut cmd, &view.manifest, bootstrap);
    }
    // `process.argv0` and `process.title`, which no script can set back: the compile
    // preamble restores `execPath` and `argv[0]`. Windows has no such channel.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.arg0(name_for_node(origin, std::env::args_os().next()));
    }
    // The flags a compiled artifact was always going to run with, kept in one list
    // so the inline shape can publish them: under `-e` Node fills `process.execArgv`
    // with the script itself, and a program that forwards execArgv to a Worker would
    // otherwise hand it a megabyte of JavaScript where a flag belongs.
    let mut execargv: Vec<&str> = Vec::new();
    for flag in &inject {
        execargv.push(flag);
    }
    // `--node-options`, baked in at compile time. AFTER nub's own injected flags,
    // because Node takes the last occurrence of a repeated flag — so a publisher
    // who asked for one gets it even where nub injects the opposite. Still ahead
    // of the entry, which is where application argv begins.
    for flag in &view.manifest.node_flags {
        // Exact duplicates only. A repeated boolean flag is noise in
        // `process.execArgv`; a flag that merely shares a NAME with an injected
        // one (`--max-old-space-size=…`) must still be emitted, because coming
        // last is how it wins.
        if inject.iter().any(|injected| injected == flag) {
            continue;
        }
        execargv.push(flag);
    }
    for flag in &execargv {
        cmd.arg(flag);
    }
    match &extracted {
        Some((entry, _)) => {
            cmd.arg(entry);
            cmd.args(&user_args);
        }
        None => {
            // The inline shape: the bootstrap IS the script, and it imports the app
            // out of this executable's own bytes. `--` is not optional — Node parses
            // everything after `-e`'s value as its OWN options until it sees one, so
            // a program argument that looks like a flag (`--port 3000`) aborts
            // startup with `node: bad option`.
            cmd.arg("-e").arg(inline_bootstrap_source(view)?);
            // First what a script would find there, its own path. Node also looks: it makes
            // a cluster worker only of a process that has one.
            cmd.arg("--").arg(launcher_path);
            cmd.args(&user_args);
            cmd.env(COMPILED_EXEC_ARGV_ENV, serde_execargv(&execargv));
        }
    }
    configure_compiled_process_identity(&mut cmd, launcher_path);
    if let Some(base) = &base {
        configure_compiled_compile_cache(&mut cmd, base, &view.manifest);
    }
    if neutralize_localstorage {
        // The compile preamble consumes this internal signal before application
        // code runs, removing Node 22.4–24's throwing localStorage getter. A
        // real --localstorage-file in NODE_OPTIONS leaves the getter untouched;
        // this launcher never creates a storage file itself.
        cmd.env(flags::NEUTRALIZE_LOCALSTORAGE_ENV, "1");
    }
    // Same execArgv-hiding signal the ordinary spawn path sets: a compiled app that
    // forwards `process.execArgv` into a Worker would otherwise hand Node a flag it
    // refuses in NODE_OPTIONS. See `flags::ARGV_ONLY_FLAGS_ENV`.
    if !argv_only.is_empty() {
        cmd.env(flags::ARGV_ONLY_FLAGS_ENV, argv_only.join(" "));
    }
    // The runtime V8 rows never touch argv: the compile bootstrap's preload turns
    // them on inside the process, on first use. Set or REMOVED, never inherited — a
    // sealed artifact launched from an armed Nub process must not carry its parent's
    // signal. See `flags::RUNTIME_V8_FLAGS_ENV`.
    if runtime_v8.is_empty() {
        cmd.env_remove(flags::RUNTIME_V8_FLAGS_ENV);
    } else {
        cmd.env(
            flags::RUNTIME_V8_FLAGS_ENV,
            flags::runtime_v8_flags_env_value(&version, &runtime_v8),
        );
    }
    cmd.stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    // Inheriting is still right under `--hide-console`: from Explorer the handles
    // are already invalid and Node treats them as it treats any closed stream,
    // while from a terminal they are the console the user is watching and the
    // suppression below does not apply.
    hidden::apply(&mut cmd);

    phase_with(|| {
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let envs: Vec<String> = cmd
            .get_envs()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    k.to_string_lossy(),
                    v.map(|v| v.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "<removed>".into())
                )
            })
            .collect();
        format!(
            "about to spawn node\n  argv: {}\n  env:  {}",
            args.join(" "),
            envs.join(" ")
        )
    });
    // Unix: REPLACE this process with Node rather than spawning it as a child.
    // Everything the spawn-and-wait shape needed machinery for — terminating- and
    // diagnostic-signal forwarding, the TTY foreground handoff, Linux's pdeathsig,
    // the macOS SIGKILL-backstop watcher process (#480), exit-status relay — exists
    // to keep TWO processes behaving as one. With one process image it is all
    // native: the terminal delivers signals straight to Node, killing the artifact
    // IS killing Node, and the exit status is Node's own. It is also the warm-start
    // win: no second (macOS: third) process is created or torn down per run.
    // Launcher work that must follow Node's exit does not exist on this path —
    // every cache write, marker, and notice completes before this line.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Node marks the files it inherits as not for its own children, so these stay
        // with this program.
        in_use.iter().for_each(unpacked::keep_across_exec);
        #[cfg(target_os = "linux")]
        if loses_capabilities() {
            let line = nub_core::node::startup::libatomic_requirement().other_line;
            let or_build = match view.manifest.unpacks_for_node {
                true => format!(", or build with --target {line}"),
                false => String::new(),
            };
            eprintln!(
                "nub: the rights that setcap gave this file don't reach the program, whose Node \
                 is another file. Give them to its service instead (AmbientCapabilities= in \
                 systemd){or_build}."
            );
        }
        // Returns only on failure; success never comes back.
        let error = cmd.exec();
        #[cfg(target_os = "linux")]
        if let Some(node) = node_in_memory {
            return Err(node.did_not_start(view, &error));
        }
        Err(node_spawn_error(&node_path, base.as_deref(), error))
    }
    // Windows has no exec(2): CreateProcess always makes a child, so the faithful
    // spawn — job-object grouping, signal relay, status forwarding — stays.
    #[cfg(not(unix))]
    {
        let status = spawn::run_in_place(&mut cmd, spawn::Reach::Child)
            .map_err(|error| node_spawn_error(&node_path, base.as_deref(), error));
        phase("node exited");
        drop(in_use);
        status
    }
}

/// The `-e` script for an inline payload: the compiled bootstrap plus the loader
/// `nub compile` appended to it, stored UNCOMPRESSED in the payload for exactly
/// this reason — the launcher would otherwise need a brotli decoder, and it is a
/// deliberately minimal binary. `nub compile` leaves the comments out, which keeps it
/// inside Windows' 32,767-character command line.
fn inline_bootstrap_source(view: &PayloadView<'_>) -> Result<String> {
    let file = view
        .app_files
        .iter()
        .find(|file| file.name == compile::COMPILE_BOOTSTRAP_NAME)
        .context("this inline compiled payload carries no bootstrap")?;
    String::from_utf8(file.bytes.to_vec()).context("the compiled bootstrap is not valid UTF-8")
}

/// The published `execArgv`, as JSON.
///
/// Hand-written rather than pulled through serde: the launcher carries no JSON
/// dependency, the input is a flag list, and the only characters JSON requires
/// escaping that a Node flag can contain are the quote and the backslash — both of
/// which a flag `nub compile` accepted cannot hold, so this escapes them and stops.
fn serde_execargv(flags: &[&str]) -> String {
    let mut out = String::from("[");
    for (i, flag) in flags.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        for ch in flag.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if (c as u32) < 0x20 => out.push(' '),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

/// Extraction, skipped entirely for an inline payload.
///
/// `None` means there is no app directory and never will be — the caller passes no
/// entry path to Node and writes no compile cache beside it.
fn ensure_app_unless_inline(view: &PayloadView<'_>, base: &Path) -> Result<Option<PathBuf>> {
    if view.manifest.inline_app {
        return Ok(None);
    }
    ensure_app(view, base).map(Some)
}

/// `base` is `None` for an inline payload that resolved no cache at all, where the
/// Node came from the host and no cache path can be implicated in the failure.
fn node_spawn_error(node_path: &Path, base: Option<&Path>, error: std::io::Error) -> anyhow::Error {
    #[cfg(not(unix))]
    let _ = base;
    // Checked first: this failure also presents as a plain OS error about a path
    // that is right there on disk, and only the length explains it.
    #[cfg(windows)]
    if let Some(remedy) = long_path_remedy(node_path, &error) {
        return anyhow!(remedy);
    }
    // Windows has no mount-level noexec state: ERROR_ACCESS_DENIED there is an
    // ACL, application-control, or antivirus failure and must retain its real
    // error. Other Unix hosts use this exec-time fallback when no mount query is
    // available; Linux/macOS normally reject the mount during cache resolution.
    #[cfg(unix)]
    if let Some(base) = base
        && cache::exec_denied(&error)
        && node_path.starts_with(base)
    {
        return anyhow!(cache::noexec_remedy(base));
    }
    anyhow::Error::new(error).context("spawning Node")
}

/// Re-spell a cache path as something Node can load.
///
/// Rust's `fs::canonicalize` — which `cache::resolve` uses to prove the cache
/// namespace cannot be renamed underneath us — returns Windows' verbatim `\\?\`
/// form, and Node cannot resolve a module through one: CJS resolution ends in
/// `fs.realpathSync`, which lstats the path's root and dies
/// `EISDIR: … lstat 'C:'` (mechanism in `spawn::strip_verbatim`). It failed on
/// the launcher's own `--require` preload, so no compiled artifact ran at all on
/// Windows.
///
/// The strip happens HERE, at the argument boundary, rather than inside
/// `cache::resolve`: the canonical spelling is what the cache's ownership/DACL
/// checks and `starts_with` containment tests are written against, and nothing
/// on the Rust side is helped by changing it. Nothing is lost past MAX_PATH
/// either — libuv re-applies the namespace prefix itself for every path it opens.
///
/// Pure over `windows` so both branches test on any host.
fn node_argument(path: &Path, windows: bool) -> PathBuf {
    spawn::strip_verbatim_path(path, windows)
}

/// Build the absolute CommonJS preload argument for the cache-verified compile
/// bootstrap. This must remain a CLI argument rather than NODE_OPTIONS so Node
/// runs it before inherited user ESM imports and loaders.
fn compiled_bootstrap_require_arg(bootstrap: &Path) -> std::ffi::OsString {
    let mut arg = std::ffi::OsString::from("--require=");
    arg.push(bootstrap);
    arg
}

/// Hand the extracted bootstrap to Node.
///
/// As a `--require` preload by default: Node runs CommonJS preloads before ESM
/// `--import` hooks, including ones inherited through NODE_OPTIONS, and the fork
/// identity fix-up has to bind before the entry chunk hoists `node:cluster`. It goes
/// FIRST, ahead of Nub's injected flags and the compiled entry, on every supported
/// Node.
///
/// A `standalone_preamble` payload gets the bootstrap's PATH in the environment
/// instead and publishes the record from inside the bundle
/// (`runtime/compile-record.mjs`). The preload is the expensive half of the
/// bootstrap: measured on darwin-arm64 in child CPU time, `--require` of an EMPTY
/// file costs ~0.7 ms per start at any path depth (`--import` the same), and the
/// bootstrap's own evaluation ~0.45 ms more, against a hello-world artifact's
/// ~3.7 ms of total Node-side overhead. The compiler sets the flag only when the
/// fix-up region is already stripped, so nothing is lost by not preloading.
fn configure_compiled_bootstrap(cmd: &mut Command, manifest: &Manifest, bootstrap: &Path) {
    if manifest.standalone_preamble {
        cmd.env(COMPILED_BOOTSTRAP_ENV, bootstrap);
    } else {
        cmd.arg(compiled_bootstrap_require_arg(bootstrap));
    }
}

/// Point Node's compile cache at a directory BESIDE the app extraction, never
/// inside it, unless the user chose their own.
///
/// Keep runtime-written cache entries separate from the published payload, so
/// replacing an extraction does not discard Node's cache and publication can
/// validate the payload without including runtime-generated files.
///
/// Keyed by `app_sha256` for the same reason the extraction is: a rebuilt artifact
/// lands on a different key and cannot read a stale cache, so there is nothing to
/// invalidate. Respect an inherited value — a user pointing
/// this somewhere deliberately, or disabling it with `0`, outranks our default.
fn configure_compiled_compile_cache(cmd: &mut Command, base: &Path, manifest: &Manifest) {
    if std::env::var_os("NODE_COMPILE_CACHE").is_some() {
        return;
    }
    cmd.env("NODE_COMPILE_CACHE", compile_cache_dir(base, manifest));
}

/// Where Node's compile cache lives: beside the app extraction, never inside it.
/// Keyed by `app_sha256` exactly as the extraction is, so a rebuilt artifact lands
/// on a fresh key and can never read a stale cache.
fn compile_cache_dir(base: &Path, manifest: &Manifest) -> PathBuf {
    base.join(unpacked::COMPILED_CODE)
        .join(short_key(&manifest.app_sha256))
}

fn configure_compiled_process_identity(cmd: &mut Command, launcher_path: &Path) {
    // A top-level launch may serve a default-exported `fetch` handler, as
    // `nub <file>` would (`serveCompiledEntry`, compile-preamble.mjs). A re-exec of
    // this executable by its own program — `fork`, `cluster`, `spawn(process.execPath)`
    // — arrives with the identity variable below already naming THIS launcher, and
    // is not marked: under `nub <file>` such a child is plain `node` with the marker
    // already consumed, and never serves. The inherited marker is dropped rather
    // than passed on for the same reason the mode channel is, below.
    let relaunched = std::env::var_os(COMPILED_EXEC_PATH_ENV)
        .is_some_and(|inherited| Path::new(&inherited) == launcher_path);
    if relaunched {
        cmd.env_remove(flags::COMPILED_SERVE_ENTRY_ENV);
    } else {
        cmd.env(flags::COMPILED_SERVE_ENTRY_ENV, "1");
    }
    // `Command::env` replaces an inherited value of the same name. Keep the
    // value in child environments: Node workers, fork(), and re-exec inherit it
    // until the preamble establishes their public process identity.
    cmd.env(COMPILED_EXEC_PATH_ENV, launcher_path);
    // The mode channel is consumed HERE and must not survive into the app, where it
    // would put another compiled app it starts into an internal mode. Same
    // reasoning as the identity var above: a private channel is set by its owner,
    // never inherited from whatever launched us.
    cmd.env_remove(INTERNAL_MODE_ENV);
    // What a program without a launcher tells a process that stands in for Node.
    cmd.env_remove("__NUB_COMPILED_NODE");
}

/// The compiled launcher gives Node its entry before every user argument, so
/// those later values are application argv rather than Node argv. Node flags come
/// from the build, as `node_flags`, and from the inherited `NODE_OPTIONS`.
fn compile_webstorage_policy(
    node_version: &NodeVersion,
    node_flags: &[String],
    node_options: Option<&str>,
    accepted_env_flags: Option<&std::collections::BTreeSet<String>>,
) -> (bool, bool) {
    // Match `compute_inject_flags`' Stage 4: a discovered Node's own
    // `allowedNodeEnvironmentFlags` is authoritative over our version band.
    // The webstorage flag is intentionally computed outside that helper so it
    // can honor an explicit user polarity, so apply the same intersection here.
    let accepted =
        accepted_env_flags.is_none_or(|flags| flags.contains("--experimental-webstorage"));
    let inject = accepted
        && flags::should_inject_experimental_webstorage(node_version, node_flags, node_options);
    let neutralize = inject
        && flags::should_neutralize_experimental_webstorage_localstorage(
            node_version,
            node_flags,
            node_options,
        );
    (inject, neutralize)
}

/// Classify the Windows path-length failure, which otherwise reports an error
/// that flatly contradicts the filesystem.
///
/// Rust's `std::fs` and Node both prefix `\\?\`, so extraction writes — and asset
/// reads open — a 267-character `node.exe` without complaint. `CreateProcessW`
/// does NOT accept that prefix, which leaves this spawn as the single place
/// MAX_PATH still binds, and it fails with `ERROR_PATH_NOT_FOUND` ("the system
/// cannot find the path specified") for a file this process just created.
/// Measured on Windows Server 2022 with `LongPathsEnabled=0`: a 210-character
/// cache root spawns, 220 does not.
#[cfg(windows)]
fn long_path_remedy(node_path: &Path, e: &std::io::Error) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;

    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const MAX_PATH: usize = 260;
    // `\compile-node\<version>-<hash>\node.exe`, appended to the cache root.
    const APPENDED: usize = 47;
    // The limit is applied AFTER normalization — an 8.3-shortened or junction
    // component expands — so the length measurable here is a floor and the
    // classification claims a margin below the limit. Further down than this,
    // ERROR_PATH_NOT_FOUND means what it says and keeps the generic message.
    const MARGIN: usize = 16;

    if e.raw_os_error() != Some(ERROR_PATH_NOT_FOUND) {
        return None;
    }
    // MAX_PATH counts UTF-16 code units, not bytes.
    let len = node_path.as_os_str().encode_wide().count();
    if len + MARGIN < MAX_PATH {
        return None;
    }
    Some(format!(
        "the extracted Node's path is {len} characters, at or past Windows' \
         MAX_PATH limit of {MAX_PATH}, so it cannot be started even though it \
         exists:\n\
         \x20   {path}\n\
         \x20 Any one of these fixes it:\n\
         \x20   - use a shorter standard cache or user-profile path: the launcher \
         appends {APPENDED} characters below it, so the cache root has a \
         {budget}-character budget\n\
         \x20   - build with --smol against a Node already installed on the box, \
         which runs that Node where it sits instead of extracting one",
        path = node_path.display(),
        budget = MAX_PATH - APPENDED,
    ))
}

/// The accepted paths in a complete embed-shape cache. Carrying these out of
/// cache selection avoids revalidating the Node and app tree twice on every warm
/// launch.
struct VerifiedWarmCache {
    node_path: PathBuf,
    app_dir: PathBuf,
}

/// Verify that `dir` already holds every artifact this run needs, so the run
/// writes nothing and the cache resolver may admit the directory without proving
/// it is writable.
///
/// The two conditions mirror the early returns in `acquire_embedded_node` and
/// `ensure_app` — via the same path helpers, so a warm verdict and extraction
/// cannot disagree.
///
/// An already provisioned official Node needs no compile-cache marker because
/// its own store is the complete artifact and `acquire_embedded_node` returns it
/// directly. `smol` never qualifies: its Node is discovered or PROVISIONED, and
/// provisioning writes.
fn verify_warm_cache(view: &PayloadView<'_>, dir: &Path) -> Option<VerifiedWarmCache> {
    let m = &view.manifest;
    let app_dir = app_cache_dir(dir, m);
    if m.shape != Shape::Embed {
        return None;
    }
    // An inline payload has no app directory to verify — its chunks never leave the
    // executable — so the embedded Node is the whole warm check.
    if !m.inline_app && !app_is_usable(view, &app_dir) {
        return None;
    }

    let node_path = cached_node(m, dir)?;
    phase("  warm: VERIFIED");
    Some(VerifiedWarmCache { node_path, app_dir })
}

/// Whether this process has capabilities that end when it becomes Node. Handing them on would
/// give them to every program that this one starts, too.
#[cfg(target_os = "linux")]
fn loses_capabilities() -> bool {
    // Set where a start gains rights. Any other one doesn't read the list.
    // SAFETY: both only return a number.
    if unsafe { libc::getauxval(libc::AT_SECURE) == 0 || libc::geteuid() == 0 } {
        return false;
    }
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let set = |name| {
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        u64::from_str_radix(line.trim(), 16).ok()
    };
    set("CapPrm:").unwrap_or(0) & !set("CapAmb:").unwrap_or(0) != 0
}

fn cached_node(m: &Manifest, dir: &Path) -> Option<PathBuf> {
    let node_dir = node_cache_dir(dir, m);
    if embedded_node_is_usable(m, &node_dir) {
        phase("  warm: node cache READY");
        return Some(node_dir.join(node_exe_name()));
    }
    if path_entry_exists(&node_dir) {
        phase("  warm: FAIL — node dir exists but is not ready");
        return None;
    }
    phase("  warm: node dir absent, trying official store");
    let official = official_node_for_manifest(dir, m);
    if official.is_none() {
        phase("  warm: FAIL — no official node either");
    }
    official
}

/// How many bytes are left to write in `dir`, where the program isn't unpacked yet.
fn left_to_unpack(view: &PayloadView<'_>, dir: &Path) -> u64 {
    let m = &view.manifest;
    let has_node = m.shape == Shape::Smol || cached_node(m, dir).is_some();
    unpacked_app_size(view) + if has_node { 0 } else { m.node_size }
}

fn unpacked_app_size(view: &PayloadView<'_>) -> u64 {
    if view.manifest.inline_app {
        return 0;
    }
    view.app_files
        .iter()
        .filter_map(|file| file.plain_size)
        .sum()
}

/// Publication seals and validates the staged tree before atomically moving it
/// to its final key. The marker there says that the tree was whole once.
const CACHE_COMPLETE_MARKER: &str = ".nub-complete";

fn completion_marker_is_ready(cache_dir: &Path) -> bool {
    let marker = cache_dir.join(CACHE_COMPLETE_MARKER);
    fs::symlink_metadata(&marker).is_ok_and(|metadata| {
        metadata_is_trusted_regular_file(&marker, &metadata) && metadata.len() == 0
    })
}

/// A completed embedded-Node cache is exactly one trusted regular executable, the library
/// it needs on this machine, if any, and the empty completion marker. Current payloads check
/// its expected length; a payload predating `node_size` falls back to its content digest.
fn embedded_node_cache_is_ready(manifest: &Manifest, cache_dir: &Path) -> bool {
    if !cache_artifact_directory_is_trusted(cache_dir) || !completion_marker_is_ready(cache_dir) {
        return false;
    }

    let expected_node = std::ffi::OsStr::new(node_exe_name());
    let marker = std::ffi::OsStr::new(CACHE_COMPLETE_MARKER);
    let library = libatomic::for_node(manifest);
    let mut saw_node = false;
    let mut saw_marker = false;
    let mut saw_library = library.is_none();
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        if name.as_os_str() == marker {
            if saw_marker || !completion_marker_is_ready(cache_dir) {
                return false;
            }
            saw_marker = true;
        } else if name.as_os_str() == expected_node {
            if saw_node
                || !is_executable_file(&entry.path())
                || !embedded_node_file_is_ready(&entry.path(), manifest)
            {
                return false;
            }
            saw_node = true;
        } else if name.as_os_str() == libatomic::NAME {
            if saw_library
                || !library.is_some_and(|it| regular_file_matches_bytes(&entry.path(), it))
            {
                return false;
            }
            saw_library = true;
        } else {
            return false;
        }
    }
    saw_node && saw_marker && saw_library
}

/// [`embedded_node_cache_is_ready`], and no power cut damaged it.
fn embedded_node_is_usable(manifest: &Manifest, cache_dir: &Path) -> bool {
    embedded_node_cache_is_ready(manifest, cache_dir)
        && has_survived(cache_dir, || {
            let mut hasher = blake3::Hasher::new();
            let whole = fs::File::open(cache_dir.join(node_exe_name()))
                .and_then(|node| hasher.update_reader(node).map(drop))
                .is_ok_and(|()| hasher.finalize().to_hex().as_str() == manifest.node_blake3);
            if !whole {
                let _ = fs::remove_file(cache_dir.join(CACHE_COMPLETE_MARKER));
            }
            whole
        })
}

/// [`app_cache_is_ready`], and no power cut damaged it.
fn app_is_usable(view: &PayloadView<'_>, cache_dir: &Path) -> bool {
    app_cache_is_ready(view, cache_dir)
        && has_survived(cache_dir, || {
            damaged_app_files(view, cache_dir, true).is_some_and(|files| files.is_empty())
        })
}

/// Whether the files in `cache_dir`, which look right without being read, also have their
/// content. `is_whole` reads them, and is asked only if they may never have reached the disk.
fn has_survived(cache_dir: &Path, is_whole: impl Fn() -> bool) -> bool {
    if !on_disk::is_doubtful(cache_dir) {
        return true;
    }
    // One start reads them, and those that wait for it need not.
    let _lock = lock_cache_publication(cache_dir).ok();
    if !on_disk::is_doubtful(cache_dir) {
        return true;
    }
    let whole = is_whole();
    phase_with(|| format!("  read again after a restart: whole = {whole}"));
    if whole {
        on_disk::settle(cache_dir);
    }
    whole
}

/// What a staged app file is validated against before publication. Recorded
/// lengths avoid decompressing the payload a second time for this check.
enum Extracted<'a> {
    Size(u64),
    /// A payload whose app region predates recorded lengths. Its bytes are the
    /// only expectation it can offer, so it keeps the original comparison.
    Bytes(Cow<'a, [u8]>),
}

/// Whether a program can start from the app at `cache_dir`, by what a look at each file
/// tells without reading it.
///
/// Files in a cache can go one by one, since a tool that cleans up takes the old ones and
/// leaves the rest. The payload has the length of every file, so nothing else has to be
/// kept to compare with. A date would tell more, but a cache that was copied into an image
/// has other dates.
fn app_cache_is_ready(view: &PayloadView<'_>, cache_dir: &Path) -> bool {
    let dirs = &view.manifest.app_dirs;
    let ready = damaged_app_files(view, cache_dir, false).is_some_and(|files| files.is_empty())
        && dirs.iter().all(|dir| cache_dir.join(dir).is_dir());
    if !ready {
        phase("  app_cache: NOT READY");
    }
    ready
}

/// The files of the app at `cache_dir` that have to be written again, going by their
/// content too if `read` says so. `None` where the directory can't be trusted or was never
/// complete.
fn damaged_app_files<'v, 'p>(
    view: &'v PayloadView<'p>,
    cache_dir: &Path,
    read: bool,
) -> Option<Vec<&'v AppFile<&'p [u8]>>> {
    if !cache_artifact_directory_is_trusted(cache_dir) || !completion_marker_is_ready(cache_dir) {
        return None;
    }
    // Node gets the paths of these two. The bootstrap is also needed by standalone
    // preambles.
    let launched = [
        view.manifest.entry.as_str(),
        compile::COMPILE_BOOTSTRAP_NAME,
    ];
    if !view.app_files.iter().any(|file| file.name == launched[0]) {
        return None;
    }
    let is_untrusted = |file: &AppFile<&[u8]>| {
        launched.contains(&file.name.as_str()) && {
            let path = cache_dir.join(&file.name);
            !fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata_is_trusted_regular_file(&path, &metadata))
        }
    };

    let mut decoder = match read {
        true => new_app_decoder(&view.manifest).ok()?,
        false => None,
    };
    let unpacked_at = on_disk::unpacked_at(cache_dir);
    let mut has_other_content = |file: &AppFile<&[u8]>| {
        let path = cache_dir.join(&file.name);
        // A data file that its program wrote to since has content of its own.
        let is_own = || !app_file_is_code(file) && on_disk::changed_at(&path) > unpacked_at;
        !app_bytes(&view.manifest, file, decoder.as_mut())
            .is_ok_and(|bytes| regular_file_matches_bytes(&path, &bytes))
            && !is_own()
    };

    let fits = app_files_fit(&view.app_files, cache_dir)?;
    let damaged =
        view.app_files.iter().zip(fits).filter(|(file, fits)| {
            !fits || is_untrusted(file) || (read && has_other_content(file))
        });
    Some(damaged.map(|(file, _)| file).collect())
}

/// Whether `file` is code. Anything else is data that a program may write to.
fn app_file_is_code(file: &AppFile<&[u8]>) -> bool {
    let extension = Path::new(&file.name)
        .extension()
        .and_then(|ext| ext.to_str());
    file.executable || matches!(extension, Some("js" | "cjs" | "mjs" | "node" | "wasm"))
}

/// For each file whether it can be the payload's still. Code has the length it was unpacked
/// with. Data only has to be there.
fn app_files_fit(files: &[AppFile<&[u8]>], cache_dir: &Path) -> Option<Vec<bool>> {
    let fits = |file: &AppFile<&[u8]>, is_file, is_executable, len: u64| {
        !app_file_is_code(file)
            || (is_file
                && (!file.executable || is_executable)
                && file.plain_size.is_none_or(|size| len == size))
    };

    // From the directory itself: a walk from the root costs as much again for each file.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        let dir = fs::File::open(cache_dir).ok()?;
        in_parallel(files, |file| {
            let name = std::ffi::CString::new(file.name.as_str()).ok()?;
            let mut found = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: a NUL-terminated name, an open directory and room for one `stat`,
            // which is read only after the call filled it.
            let found = unsafe {
                (libc::fstatat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    found.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                ) == 0)
                    .then(|| found.assume_init())
            };
            Some(found.is_some_and(|found| {
                let is_file = found.st_mode & libc::S_IFMT == libc::S_IFREG;
                fits(
                    file,
                    is_file,
                    found.st_mode & 0o111 != 0,
                    found.st_size as u64,
                )
            }))
        })
    }
    #[cfg(not(unix))]
    {
        in_parallel(files, |file| {
            let found = fs::symlink_metadata(cache_dir.join(&file.name));
            Some(found.is_ok_and(|found| fits(file, found.is_file(), true, found.len())))
        })
    }
}

/// Validate the staged app against the payload before publication: exact names,
/// lengths and executable bits, with no symlinks, special files or extra inputs.
fn app_cache_matches_payload(view: &PayloadView<'_>, cache_dir: &Path) -> bool {
    let mut expected = std::collections::BTreeMap::new();
    for file in &view.app_files {
        if !is_safe_relative_name(&file.name) || file.name == CACHE_COMPLETE_MARKER {
            return false;
        }
        let extracted = match file.plain_size {
            Some(size) => Extracted::Size(size),
            // Only a payload with no recorded size gets here, which is exactly
            // the case a reused context could not size its output buffer for.
            None => match app_bytes(&view.manifest, file, None) {
                Ok(bytes) => Extracted::Bytes(bytes),
                Err(_) => return false,
            },
        };
        if expected
            .insert(PathBuf::from(&file.name), (extracted, file.executable))
            .is_some()
        {
            return false;
        }
    }
    if !expected.contains_key(Path::new(&view.manifest.entry)) {
        phase("  app_cache: NOT READY (entry missing from payload)");
        return false;
    }
    phase("  app_cache: expected map built");
    let dirs = &view.manifest.app_dirs;
    let matched = app_cache_tree_matches(cache_dir, cache_dir, &mut expected, dirs)
        && dirs
            .iter()
            .all(|dir| is_real_directory(&cache_dir.join(dir)));
    if !matched {
        phase("  app_cache: NOT READY (tree mismatch)");
    } else if !expected.is_empty() {
        phase("  app_cache: NOT READY (files missing on disk)");
    } else {
        phase("  app_cache: READY");
    }
    matched && expected.is_empty()
}

/// Whether any file the payload still expects lives under `relative`, which is
/// what decides that a directory on disk belongs to the extracted tree at all.
///
/// `expected` is sorted, and `Path`'s component-wise ordering keeps every key
/// under a prefix contiguous and immediately after it: a key greater than
/// `relative` that does NOT extend it differs at some component of `relative`
/// itself, which puts it after every key that does. So the first key at or
/// after `relative` settles the question, and the `starts_with` is what
/// distinguishes "the next key is inside this directory" from "the next key is
/// past it entirely".
///
/// Scanning `keys()` answers the same question, but as a full pass per
/// directory — on a real extracted tree that is directories x files, 261 x 2431
/// for a mid-size app, with every comparison walking path components.
fn any_expected_under(
    expected: &std::collections::BTreeMap<PathBuf, (Extracted<'_>, bool)>,
    relative: &Path,
) -> bool {
    expected
        .range(relative.to_path_buf()..)
        .next()
        .is_some_and(|(name, _)| name.starts_with(relative))
}

/// Every path under `dir`, enumerated without a stat of its own: `read_dir`
/// already carries the entry type, so deciding whether to descend costs no
/// extra syscall. Metadata is fetched afterwards, in parallel, because on a real
/// extracted tree it is the dominant half — 2431 entries measured at ~12 ms of
/// `symlink_metadata` against ~8.6 ms of `read_dir`.
///
/// A symlink reports as a symlink rather than a directory, so this descends into
/// exactly the real directories the serial walk did. A directory that is real
/// but NOT trusted is descended into here and rejected in the matching pass
/// instead — the tree is stale either way, so only the work differs, never the
/// answer.
fn collect_tree_paths(
    root: &Path,
    dir: &Path,
    expected: &std::collections::BTreeMap<PathBuf, (Extracted<'_>, bool)>,
    dirs: &[String],
    out: &mut Vec<PathBuf>,
) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if file_type.is_dir() {
            if !any_expected_under(expected, relative)
                && !dirs.iter().any(|dir| Path::new(dir).starts_with(relative))
            {
                phase_with(|| format!("    MISMATCH: unexpected directory {relative:?}"));
                return false;
            }
            out.push(path.clone());
            if !collect_tree_paths(root, &path, expected, dirs, out) {
                return false;
            }
        } else {
            out.push(path);
        }
    }
    true
}

/// `look` for every item, fanned out across threads, or nothing where one answers nothing.
///
/// Each look is a system call or two and independent of the others. Each thread owns a
/// disjoint slice and returns its own results, so nothing is shared mutably: there is no
/// lock to contend and no ordering to get wrong. Below the threshold the threads cost
/// more than the looks they would save.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    look: impl Fn(&T) -> Option<R> + Sync,
) -> Option<Vec<R>> {
    const SERIAL_BELOW: usize = 256;

    let threads = if items.len() < SERIAL_BELOW {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
    };
    if threads <= 1 {
        return items.iter().map(look).collect();
    }

    let look = &look;
    let parts: Vec<Option<Vec<R>>> = std::thread::scope(|scope| {
        let started: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|slice| {
                let part = move || slice.iter().map(look).collect::<Option<Vec<R>>>();
                // A container can be out of threads.
                std::thread::Builder::new()
                    .spawn_scoped(scope, part)
                    .map_err(|_| part)
            })
            .collect();
        started
            .into_iter()
            .map(|part| match part {
                Ok(handle) => handle.join().ok().flatten(),
                Err(part) => part(),
            })
            .collect()
    });
    let mut all = Vec::with_capacity(items.len());
    for part in parts {
        all.append(&mut part?);
    }
    Some(all)
}

fn app_cache_tree_matches(
    root: &Path,
    dir: &Path,
    expected: &mut std::collections::BTreeMap<PathBuf, (Extracted<'_>, bool)>,
    dirs: &[String],
) -> bool {
    let mut paths = Vec::new();
    if !collect_tree_paths(root, dir, expected, dirs, &mut paths) {
        return false;
    }
    let Some(all_metadata) = in_parallel(&paths, |path| fs::symlink_metadata(path).ok()) else {
        return false;
    };

    for (path, metadata) in paths.iter().zip(all_metadata) {
        let path = path.as_path();
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };

        if metadata_is_trusted_real_directory(path, &metadata) {
            // Its children are already in `paths`; the enumeration descended.
            continue;
        } else if metadata_is_trusted_regular_file(path, &metadata) {
            if relative == Path::new(CACHE_COMPLETE_MARKER) {
                if !completion_marker_is_ready(root) {
                    return false;
                }
                continue;
            }
            let Some((extracted, executable)) = expected.remove(relative) else {
                phase_with(|| format!("    MISMATCH: unexpected file on disk {relative:?}"));
                return false;
            };
            let accepted = match &extracted {
                // `metadata` is this entry's own, already established trusted and
                // regular above, so the length is free here.
                Extracted::Size(size) => metadata.len() == *size,
                Extracted::Bytes(bytes) => regular_file_matches_bytes(path, bytes),
            };
            if !accepted {
                phase_with(|| {
                    let expected = match &extracted {
                        Extracted::Size(size) => *size,
                        Extracted::Bytes(bytes) => bytes.len() as u64,
                    };
                    format!(
                        "    MISMATCH: {relative:?} (disk {} vs expected {expected})",
                        metadata.len(),
                    )
                });
                return false;
            }
            if executable && !file_metadata_is_executable(&metadata) {
                phase_with(|| format!("    MISMATCH: exec bit for {relative:?}"));
                return false;
            }
        } else {
            // Includes symlinks, junction-like reparse entries, sockets, and FIFOs.
            phase_with(|| format!("    MISMATCH: not a trusted regular file/dir {relative:?}"));
            return false;
        }
    }
    true
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata_is_trusted_real_directory(path, &metadata))
}

fn cache_artifact_directory_is_trusted(path: &Path) -> bool {
    is_real_directory(path) && path.parent().is_some_and(is_real_directory)
}

fn metadata_is_trusted_real_directory(path: &Path, metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_dir()
        && !metadata_is_windows_reparse_point(metadata)
        && cache_metadata_is_trusted(path, metadata)
}

fn metadata_is_trusted_regular_file(path: &Path, metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_file()
        && !metadata_is_windows_reparse_point(metadata)
        && cache_metadata_is_trusted(path, metadata)
}

#[cfg(unix)]
fn cache_metadata_is_trusted(path: &Path, metadata: &fs::Metadata) -> bool {
    nub_core::private_path::private_entry(path, metadata)
}

/// Whether an already-extracted file carries an executable bit.
///
/// Deliberately consulted in ONE direction only — a payload file marked
/// executable must have the bit, and a file the payload does not mark is not
/// checked. A cache extracted by a launcher that predates per-file modes is
/// repaired by the first half; the second half would permanently disarm the warm
/// path on a filesystem that synthesizes modes (msdos/exFAT mounts report every
/// file 0o755), turning every run into a re-extraction. What it would buy is
/// nothing the threat model needs: only the owning uid can write into the tree,
/// which `cache_metadata_is_trusted` already requires.
#[cfg(unix)]
fn file_metadata_is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o111 != 0
}

/// Windows has no executable mode bit, so there is nothing to verify.
#[cfg(not(unix))]
fn file_metadata_is_executable(_metadata: &fs::Metadata) -> bool {
    true
}

#[cfg(windows)]
fn cache_metadata_is_trusted(path: &Path, _metadata: &fs::Metadata) -> bool {
    cache::object_is_stable(path).unwrap_or(false)
}

#[cfg(not(any(unix, windows)))]
fn cache_metadata_is_trusted(_path: &Path, _metadata: &fs::Metadata) -> bool {
    true
}

#[cfg(windows)]
fn metadata_is_windows_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn metadata_is_windows_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

fn path_entry_exists(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        // An unreadable entry is not safely equivalent to an absent one.
        Err(_) => true,
    }
}

fn regular_file_matches_bytes(path: &Path, expected: &[u8]) -> bool {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata_is_trusted_regular_file(path, &metadata) => metadata,
        _ => return false,
    };
    if metadata.len() != expected.len() as u64 {
        return false;
    }

    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0u8; 64 * 1024];
    for chunk in expected.chunks(buffer.len()) {
        if file.read_exact(&mut buffer[..chunk.len()]).is_err() || &buffer[..chunk.len()] != chunk {
            return false;
        }
    }
    let mut extra = [0u8; 1];
    matches!(file.read(&mut extra), Ok(0))
}

/// Does this extracted Node satisfy the payload format's acceptance policy?
///
/// Size, not a digest. The digest is already in the PATH — the tree lives at
/// `compile-node/<version>-<short_key(node_sha256)>` — so re-hashing established no
/// identity the directory name did not already assert. It only detected a change
/// since extraction, and against a same-uid attacker it detected nothing worth
/// having: `metadata_is_trusted_regular_file` has already established the file is
/// owner-only and non-group-writable, and the same uid can rewrite the artifact
/// binary itself far more cheaply than it can doctor this file.
///
/// The failure this DOES need to catch is real and observed: an OS or antivirus
/// sweep truncating or clearing cached files. That is what drove `vercel/pkg` to
/// ship an always-copy warm path and then revert it, and macOS `~/Library/Caches`
/// is purgeable, so nub sits in the same blast radius. Truncation changes the size.
///
/// `compile` has not shipped yet, so there is no released payload format predating
/// `node_size`. Zero is rejected rather than carrying an unreachable digest fallback.
fn embedded_node_file_is_ready(path: &Path, manifest: &Manifest) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata_is_trusted_regular_file(path, &metadata) {
        return false;
    }
    manifest.node_size != 0 && metadata.len() == manifest.node_size
}

/// Where this payload's embedded Node extracts to, keyed by content so two
/// binaries carrying the same Node share one extraction.
///
/// A library beside it is part of that content. Machines can share a cache, and an image can
/// get the library later: the Node beside ours is never started where the system has one.
fn node_cache_dir(base: &Path, m: &Manifest) -> PathBuf {
    let key = match libatomic::for_node(m) {
        Some(library) => blake3::hash(&[m.node_sha256.as_bytes(), library].concat())
            .to_hex()
            .to_string(),
        None => m.node_sha256.clone(),
    };
    base.join(unpacked::COMPILED_NODES)
        .join(format!("{}-{}", m.node_version, short_key(&key)))
}

/// Where this payload's app files extract to, keyed the same way.
fn app_cache_dir(base: &Path, m: &Manifest) -> PathBuf {
    base.join(unpacked::COMPILED_APPS)
        .join(short_key(&m.app_sha256))
}

/// The private probe-mode self-check `nub compile` runs on the produced binary
/// at compile time. Reads + decodes the injected section and touches a `String`
/// allocation (the exact code an under-padded libsui injection corrupts into a
/// SIGILL trap), then prints a stable marker — WITHOUT extracting or spawning
/// Node.
fn probe() -> i32 {
    let Ok(Some(section)) = libsui::find_section(compile::SECTION_NAME) else {
        eprintln!("nub-probe: no payload section");
        return 70;
    };
    match compile::decode(section) {
        Ok(view) => {
            let key = short_key(&view.manifest.app_sha256);
            println!("nub-probe ok {} {}", view.manifest.entry, key);
            0
        }
        Err(e) => {
            eprintln!("nub-probe: {e:#}");
            70
        }
    }
}

/// Stream the embedded Node notice for release CI's license gate. Like `probe`,
/// this reads and decodes the payload section and touches nothing else: no cache
/// resolution, no extraction, no Node. Reached only through the private control
/// channel, so it costs the compiled application no argument spelling.
fn print_licenses() -> i32 {
    let section = match libsui::find_section(compile::SECTION_NAME) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            eprintln!(
                "nub: this executable carries no compiled payload (it is a bare launcher template)"
            );
            return 70;
        }
        Err(e) => {
            eprintln!("nub: could not read the compiled payload: {e}");
            return 70;
        }
    };
    let view = match compile::decode(section) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("nub: {e:#}");
            return 70;
        }
    };
    match print_embedded_node_license(&view) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("nub: {e:#}");
            1
        }
    }
}

// ---- Node acquisition ---------------------------------------------------------

/// Cache capability follows the actual execution source, not the payload shape
/// alone: a proved external smol Node executes outside the app cache.
///
/// The data-only shortcut rests on the app payload being inert. A payload that
/// carries an executable file — a bundled platform binary the app spawns — makes
/// the cache an execution surface again, and must be rejected at SELECTION with
/// the actionable noexec message rather than surfacing later as a bare `EACCES`
/// from the application's own child process.
fn cache_use_for(
    shape: &Shape,
    external_smol_found: bool,
    payload_has_executable: bool,
) -> cache::CacheUse {
    if payload_has_executable {
        return cache::CacheUse::Executable;
    }
    match shape {
        Shape::Smol if external_smol_found => cache::CacheUse::DataOnly,
        Shape::Smol | Shape::Embed => cache::CacheUse::Executable,
    }
}

/// How much nub knows about the Node it is about to spawn, which decides whether
/// its accepted-flag set has to be probed before injecting a version band.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NodeOrigin {
    /// nub shipped this binary or just installed it at a version it chose, so the
    /// version is exact and the band alone is sound.
    Managed,
    /// An arbitrary Node found on the host. Its version was inferred from a
    /// directory name or a `--version` call, and which experimental flags it still
    /// accepts is not predictable from that version.
    Discovered,
    /// As above, where the path found is a version manager's shim that starts the Node.
    Shim,
}

/// The name Node is started by: the one this program was `called` by, as for any
/// executable. A program with several names asks for it, and `ps` shows it. A shim reads
/// its own name to know which tool it stands for.
#[cfg(unix)]
fn name_for_node(origin: NodeOrigin, called: Option<OsString>) -> OsString {
    called
        .filter(|_| origin != NodeOrigin::Shim)
        .unwrap_or_else(|| "node".into())
}

/// The exact payload state cache resolution verified. An external smol Node only
/// needs the app tree; every managed source requires both artifacts.
enum CacheWarm {
    Managed(VerifiedWarmCache),
    AppOnly,
}

/// The Node to run AND its own concrete version — the version the flag injection
/// must be keyed to. For `smol` the manifest carries only the acceptance FLOOR, so
/// keying off it would hand a discovered Node 26 the 22.x flag band: every flag
/// added since 22 is withheld (`--experimental-ffi`, `--experimental-vfs`, …) and
/// any flag Node has since REMOVED is injected, which is a startup abort. Embed is
/// the one case where the manifest is the truth, because it bakes the exact binary.
fn acquire_node(
    view: &PayloadView<'_>,
    base: &Path,
    notice: &FirstRun,
) -> Result<(PathBuf, NodeVersion, NodeOrigin)> {
    match view.manifest.shape {
        Shape::Embed => {
            let path = acquire_embedded_node(view, base, notice)?;
            let version = view
                .manifest
                .node_version
                .parse()
                .unwrap_or_else(|_| NodeVersion::new(22, 15, 0));
            Ok((path, version, NodeOrigin::Managed))
        }
        Shape::Smol => acquire_smol_node(&view.manifest, base, notice),
    }
}

/// `embed` shape: use a cached compatible Node if present, else decompress the
/// bundled one into nub's shared cache once. Dedup rule (design gap #6): the
/// embedded Node is stripped and the official provisioned Node is not, but both
/// run identically, so an already-present official Node of the same version is
/// accepted and decompression is skipped.
fn acquire_embedded_node(
    view: &PayloadView<'_>,
    base: &Path,
    notice: &FirstRun,
) -> Result<PathBuf> {
    let m = &view.manifest;
    let node_cache = node_cache_dir(base, m);
    let node_bin = node_cache.join(node_exe_name());

    // Warm: this exact embedded Node was fully extracted and published.
    if embedded_node_is_usable(m, &node_cache) {
        return Ok(node_bin);
    }

    // Dedup an official Node only when the embedded cache is absent. A present
    // but invalid tree must be staged-repaired rather than silently left behind:
    // a later environment without the official Node must never rediscover stale
    // native code. The store is keyed by version alone, so reuse is also gated on
    // the candidate actually matching this target's libc.
    if !path_entry_exists(&node_cache) {
        if let Some(official) = official_node_for_manifest(base, m) {
            return Ok(official);
        }
    }

    // Cold: decompress the embedded blob into the cache, then publish the staging
    // tree behind a completion marker.
    if view.node_blob.is_empty() {
        bail!("embed-shape payload is missing its Node blob");
    }
    notice.announce();
    let _turn = turn_to_unpack(&node_cache, || embedded_node_cache_is_ready(m, &node_cache))?;
    if embedded_node_is_usable(m, &node_cache) {
        return Ok(node_bin);
    }
    let (tmp, held) = new_staging_dir(base, unpacked::COMPILED_NODES)?;
    let tmp_bin = tmp.join(node_exe_name());
    // Sub-phases, because acquiring the Node is ~90% of a cold start and this was
    // one opaque span — which is what stopped an investigation into where that
    // second goes. Free unless __NUB_LAUNCHER_TIMING is set.
    phase("      node: staging ready");
    // A failure here is most often a full disk, so the partial ~100 MB Node goes
    // now rather than with the next cleanup.
    let discard = |_: &anyhow::Error| {
        let _ = fs::remove_dir_all(&tmp);
    };
    node_frames(view)
        .and_then(|frames| unpack_frames(&frames, &tmp_bin))
        .context("decompressing the embedded Node")
        .inspect_err(discard)?;
    phase("      node: decompressed + written");
    set_executable(&tmp_bin).inspect_err(discard)?;
    if let Some(library) = libatomic::for_node(m) {
        fs::write(tmp.join(libatomic::NAME), library)
            .context("writing the library that the embedded Node needs")
            .inspect_err(discard)?;
    }
    // Before others find it, because they would start it without a look.
    if cfg!(target_os = "linux") {
        explain_if_node_cannot_start(&tmp_bin).inspect_err(discard)?;
    }

    // Windows doesn't rename a directory that is open.
    drop(held);
    publish_cache_dir(&tmp, &node_cache, Flush::Noted, |dir| {
        embedded_node_cache_is_ready(m, dir)
    })?;
    phase("      node: published");
    Ok(node_bin)
}

/// Turn a failure of the system's loader into something the reader can act on.
///
/// The program brings its own Node, so nothing about it needs installing, except that Node
/// links a few libraries of the system and a small image can lack one. The loader's line
/// names a file and says nothing about what to do.
///
/// Only before a Node is unpacked for good. Every other start turns into that Node, and what
/// the loader says then is never seen here. So a Node that fails this isn't kept, and each
/// start of the program gives the same answer.
fn explain_if_node_cannot_start(node_bin: &Path) -> Result<()> {
    let mut probe = Command::new(node_bin);
    probe.arg("--version");
    hidden::apply(&mut probe);
    let Ok(out) = probe.output() else {
        // Could not run it at all — the caller's own spawn will produce a better
        // error than a guess from here.
        return Ok(());
    };
    if out.status.success() {
        return Ok(());
    }
    let Some(failure) = StartFailure::read(&String::from_utf8_lossy(&out.stderr)) else {
        return Ok(());
    };
    bail!(
        "the embedded Node {}.\n\
         \x20 This binary carries its own Node, but Node links a few system libraries.{}",
        failure.reason(),
        failure
            .remedy()
            .map(|remedy| format!("\n\x20 {remedy}"))
            .unwrap_or_default()
    )
}

/// `smol` shape discovery + provisioning for a run that found no external Node.
/// The version-manager layouts and PATH were already tried before cache
/// resolution ([`discover_external_smol_node`]), so what is left is nub's own Node
/// store → shell-out provision. Legacy payloads accept any Node at or above their
/// target; new payloads enforce exact targets and explicit ranges. Provisioning prefers `provision_version` — the newest release
/// the COMPILER resolved for the pin AND judged able to run the payload — and
/// falls back to the manifest version when the payload names none, which covers a
/// legacy manifest and one whose newest match could not run its shim alike.
/// Acceptance is unaffected either way.
fn acquire_smol_node(
    m: &Manifest,
    base: &Path,
    notice: &FirstRun,
) -> Result<(PathBuf, NodeVersion, NodeOrigin)> {
    let target = smol_target(m)?;
    let probes = cache::ProbeStore::resolve();

    // 1. nub's Node stores: the probed cache base, then the location nub-core
    //    would name (`node_stores`).
    for store in node_stores(base) {
        // These are nub's OWN stores, so the trusted half is what answers; the
        // unprobed list is empty for a cache-owned directory. Probing the tail
        // anyway keeps this correct if a store ever stops being cache-owned,
        // rather than silently skipping it.
        let (owned, candidates) = best_node_in(&store, &target, &m.triple);
        if let Some((path, ver)) = owned {
            return Ok((path, ver, NodeOrigin::Discovered));
        }
        for (path, _) in candidates {
            if let Some((actual, origin)) = probe_node_version(&probes, &path) {
                if smol_candidate_matches(&actual, &target) {
                    return Ok((path, actual, origin));
                }
            }
        }
    }
    // 2. Provision via shell-out. Prefer the version the COMPILER resolved as the
    // newest satisfying the pin THAT CAN RUN THIS PAYLOAD: the target's floor may
    // be the oldest release this binary tolerates — `--target 26` landing on
    // 26.0.0. Two payloads name no preference and get the floor instead: a legacy
    // manifest, and one whose newest match lacked the API its shim needs, where
    // the floor is the capability the build gate already proved.
    let fetch = smol_provision_version(m).unwrap_or_else(|| target.floor.clone());
    if !target.matches(&fetch) {
        bail!("compiled provision version {fetch} does not satisfy its runtime target");
    }
    let path = provision_smol_node(&fetch, base, notice)?;
    Ok((path, fetch, NodeOrigin::Managed))
}

/// The version to DOWNLOAD when discovery finds nothing, when the manifest names
/// one. Never consulted as the ACCEPTANCE policy — that is the exact/range/floor
/// target parsed separately. An absent or unparseable value falls back to the
/// floor, which is always a valid thing to fetch.
fn smol_provision_version(m: &Manifest) -> Option<NodeVersion> {
    let raw = m.provision_version.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse().ok()
}

/// The complete Node acceptance policy carried by a `smol` artifact.
#[derive(Debug)]
struct SmolTarget {
    floor: NodeVersion,
    exact: bool,
    range: Option<VersionPin>,
    /// The payload installs a `module.registerHooks` shim, so a candidate that
    /// lacks the API cannot run it whatever the version policy says.
    requires_augmentation: bool,
}

impl SmolTarget {
    #[cfg(test)]
    fn legacy(floor: NodeVersion, exact: bool) -> Self {
        Self {
            floor,
            exact,
            range: None,
            requires_augmentation: false,
        }
    }

    /// The VERSION half alone. Split out so a caller can tell the two rejection
    /// reasons apart: a candidate this accepts and `matches` rejects was refused
    /// on capability, which is the one a user cannot read off the version number.
    fn version_policy_admits(&self, candidate: &NodeVersion) -> bool {
        if let Some(range) = &self.range {
            candidate.satisfies(range)
        } else if self.exact {
            candidate == &self.floor
        } else {
            candidate >= &self.floor
        }
    }

    /// Version policy AND capability. The two are separate questions and the
    /// version one cannot answer the capability one: 23.0–23.4 sorts above a
    /// 22.15 floor and satisfies a `>=22.15` range, yet predates `registerHooks`
    /// on the 23.x line. Accepting such a candidate produced a binary that built
    /// clean and threw `registerHooks is not a function` on the user's machine.
    fn matches(&self, candidate: &NodeVersion) -> bool {
        if self.requires_augmentation && !candidate.supports_augmentation() {
            return false;
        }
        self.version_policy_admits(candidate)
    }
}

/// Parse the smol acceptance target once for both early external discovery and
/// cache-backed acquisition. A malformed payload must fail before its cache is
/// relaxed for noexec app data.
fn smol_target(m: &Manifest) -> Result<SmolTarget> {
    let floor: NodeVersion = m.node_version.parse().map_err(|_| {
        anyhow!(
            "compiled target version '{}' is unparseable",
            m.node_version
        )
    })?;
    let raw_range = m.smol_version_range.trim();
    let range = if raw_range.is_empty() {
        None
    } else {
        if m.smol_exact_target {
            bail!("compiled target cannot be both exact and a semver range");
        }
        let parsed = parse_target_spec(raw_range)
            .map_err(|_| anyhow!("compiled target range {raw_range:?} is unparseable"))?;
        if !matches!(parsed, VersionPin::Range(_)) {
            bail!("compiled target range {raw_range:?} is not a semver range");
        }
        if !floor.satisfies(&parsed) {
            bail!("compiled target floor {floor} does not satisfy its range {raw_range:?}");
        }
        Some(parsed)
    };
    Ok(SmolTarget {
        floor,
        exact: m.smol_exact_target,
        range,
        requires_augmentation: m.requires_augmentation,
    })
}

/// Find a compatible Node outside the selected cache. Version-manager installs
/// and PATH are external trust domains; a Node store below the cache is assessed
/// only after cache resolution because it would execute from that cache.
///
/// Rank every external candidate by its CLAIMED version across all managers before
/// executing any of them, then probe in that order and stop at the first that
/// verifies. Verification is unchanged — an external Node is still executed before
/// it is trusted — but the ordering is now decided from directory names, which cost
/// nothing to read.
///
/// The old shape asked each manager for its best and probed inside every one, so a
/// machine with nvm plus mise spent a `node` spawn per manager purely to learn what
/// the names already said. Measured on a four-manager host: 4 execs and 75 ms
/// before the app's own Node was spawned, where the FIRST probe had already found a
/// satisfying 26.5.0.
///
/// A dishonestly-named directory therefore costs one extra probe and is skipped, as
/// before — it can never be accepted unverified, which is the property that matters.
fn discover_external_smol_node(m: &Manifest) -> Result<Option<(PathBuf, NodeVersion, NodeOrigin)>> {
    let target = smol_target(m)?;
    let mut ranked: Vec<(PathBuf, NodeVersion)> = Vec::new();
    let roots = version_manager_dirs();
    phase_with(|| format!("  smol: {} version-manager root(s)", roots.len()));
    for dir in roots {
        // Version-manager roots are never cache-owned, so the trusted half of the
        // scan is always empty here: every candidate is probed before it counts.
        let (_, candidates) = best_node_in(&dir, &target, &m.triple);
        ranked.extend(candidates);
    }
    ranked.sort_by(|(_, left), (_, right)| right.cmp(left));
    phase_with(|| format!("  smol: {} candidate(s) scanned + ranked", ranked.len()));
    // Gate-checked once for the whole pass rather than once per candidate: this
    // loop runs to the END of the ranked list whenever no external Node satisfies
    // the payload (an exact `--target` the user has not installed is the ordinary
    // way to hit that), so the per-lookup cost is multiplied by every Node on the
    // machine.
    let probes = cache::ProbeStore::resolve();
    phase("  smol: probe store resolved");
    let verified = ranked.into_iter().find_map(|(path, _)| {
        let (actual, origin) = probe_node_version(&probes, &path)?;
        smol_candidate_matches(&actual, &target).then_some((path, actual, origin))
    });
    Ok(verified.or_else(|| probe_path_node(&probes, &target, std::env::var_os("PATH").as_deref())))
}

/// Node stores to READ, nearest first: the probed cache base, then the location
/// nub-core would name. They differ whenever the probe fell past `~/.cache/nub`
/// — an internal compile-cache override, or a read-only home on Lambda — and a
/// Node the CLI installed earlier still counts on a box where only one of the two
/// is writable now.
fn node_stores(base: &Path) -> Vec<NodeDir> {
    let mut out = vec![NodeDir::plain(base.join("node"))];
    if let Some(store) = discovery::node_store_dir() {
        if store != out[0].root {
            out.push(NodeDir::plain(store));
        }
    }
    out
}

fn official_node_for_manifest(base: &Path, manifest: &Manifest) -> Option<PathBuf> {
    // The dedup's whole premise is that the embedded Node and an official one of
    // the same version run identically — true of a strip, false of an `--icu` trim.
    // Reusing a store Node here would make the artifact format through whichever
    // ICU the MACHINE happened to have, so a trimmed payload never dedups: it is
    // the one case where the embedded bytes are the point.
    if !manifest.node_icu.is_empty() {
        return None;
    }
    // An official Node looks for its libraries only where the system has them.
    if libatomic::for_node(manifest).is_some() {
        return None;
    }
    node_stores(base).into_iter().find_map(|store| {
        cache::revalidate(&store.root).ok()?;
        let version_dir = store.root.join(&manifest.node_version);
        let node = node_in_version_dir(&version_dir);
        (trusted_node_in_version_dir(&version_dir)
            && store_node_matches_target(&node, &manifest.triple))
        .then_some(node)
    })
}

/// A directory holding one sub-directory per installed Node. Every layout below
/// is `<root>/<version>/<inner>/bin/node` — only the root and the interior
/// segment differ, so one scanner covers nub's own store and every version
/// manager.
struct NodeDir {
    root: PathBuf,
    /// Between the version dir and the executable dir. Empty everywhere but fnm,
    /// which nests the unpacked dist under `installation/`.
    inner: &'static str,
    /// Nub's executable cache needs owner/DACL/namespace validation. External
    /// version-manager installs follow that manager's own trust boundary.
    cache_owned: bool,
}

/// One candidate install root: `(base, subpath-to-the-version-dirs, interior)`.
/// Kept as data so the platform tables below read as layouts rather than control
/// flow, and a `None` base (env unset, no home) drops out with the missing dirs.
type Candidate = (Option<PathBuf>, &'static str, &'static str);

impl NodeDir {
    fn plain(root: PathBuf) -> Self {
        Self {
            root,
            inner: "",
            cache_owned: true,
        }
    }
}

/// The install roots of the version managers a developer machine actually has —
/// nvm, fnm, Volta, asdf, mise. Without these a box with a perfectly good Node
/// under `~/.nvm/versions/node/` downloads another one on first run, because the
/// managers put nothing on a non-interactive `PATH` (they are shell-hook /
/// shim-based, and a compiled binary is routinely launched from a service manager
/// or a cron shell that sourced no profile).
///
/// EVERY candidate root is probed rather than resolved to one winner: the managers
/// themselves pick a base dir by first-existing (fnm walks XDG data → legacy
/// `~/.fnm` → the macOS Application Support dir), so a box that has migrated may
/// still hold installs under the old one.
///
/// Layouts were read from each tool's own source, never from memory — fnm
/// `src/directories.rs` + `src/config.rs`, Volta `crates/volta-layout/src/v4.rs` +
/// `layout/{unix,windows}.rs`, mise `src/env.rs`, nvm `install.sh`, asdf
/// `internal/config`. Two traps they encode: nvm's non-env default is
/// `$XDG_CONFIG_HOME/nvm` (CONFIG, not DATA) when that var is set, and the Windows
/// bases are the AppData dirs, not `~/.<tool>`.
///
/// A version dir whose name is not a full `x.y.z` is skipped, which is what drops
/// mise's alias dirs (`22`, `lts`, `latest`) without a special case — each is a
/// duplicate of a concrete install that IS listed.
fn version_manager_dirs() -> Vec<NodeDir> {
    // Absolute-only: an empty or relative override would otherwise make every root
    // below CWD-relative, and scan — then execute a `node` from — whatever tree the
    // process happens to be sitting in.
    let env_dir = |key: &str| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(not(windows))]
    let home = nub_core::home::user_home();
    #[cfg(not(windows))]
    let under_home = |rel: &'static str| home.as_ref().map(|h| h.join(rel));

    #[cfg(not(windows))]
    let candidates: Vec<Candidate> = {
        let xdg_data = env_dir("XDG_DATA_HOME").or_else(|| under_home(".local/share"));
        let under_xdg = |rel: &'static str| xdg_data.as_ref().map(|d| d.join(rel));
        vec![
            // nvm — `<base>/versions/node/v<ver>/bin/node`.
            (env_dir("NVM_DIR"), "versions/node", ""),
            (
                env_dir("XDG_CONFIG_HOME").map(|d| d.join("nvm")),
                "versions/node",
                "",
            ),
            (under_home(".nvm"), "versions/node", ""),
            // fnm — `<base>/node-versions/v<ver>/installation/bin/node`.
            (env_dir("FNM_DIR"), "node-versions", "installation"),
            (under_xdg("fnm"), "node-versions", "installation"),
            (under_home(".fnm"), "node-versions", "installation"),
            (
                under_home("Library/Application Support/fnm"),
                "node-versions",
                "installation",
            ),
            // Volta — `<base>/tools/image/node/<ver>/bin/node`.
            (env_dir("VOLTA_HOME"), "tools/image/node", ""),
            (under_home(".volta"), "tools/image/node", ""),
            // asdf — `<base>/installs/nodejs/<ver>/bin/node`. The plugin is named
            // `nodejs`, unlike mise's `node`.
            (env_dir("ASDF_DATA_DIR"), "installs/nodejs", ""),
            (under_home(".asdf"), "installs/nodejs", ""),
            // mise — `<base>/installs/node/<ver>/bin/node`.
            (env_dir("MISE_DATA_DIR"), "installs/node", ""),
            (under_xdg("mise"), "installs/node", ""),
        ]
    };

    // Windows managers key off the AppData dirs, and nvm-windows drops the
    // `versions/node` segment entirely — `%NVM_HOME%\v<ver>\node.exe`. asdf and
    // nvm-sh are Unix-only, so neither appears here.
    #[cfg(windows)]
    let candidates: Vec<Candidate> = vec![
        (env_dir("NVM_HOME"), "", ""),
        (env_dir("FNM_DIR"), "node-versions", "installation"),
        (
            env_dir("APPDATA").map(|d| d.join("fnm")),
            "node-versions",
            "installation",
        ),
        (env_dir("VOLTA_HOME"), "tools/image/node", ""),
        (
            env_dir("LOCALAPPDATA").map(|d| d.join("Volta")),
            "tools/image/node",
            "",
        ),
        (env_dir("MISE_DATA_DIR"), "installs/node", ""),
        (
            env_dir("LOCALAPPDATA").map(|d| d.join("mise")),
            "installs/node",
            "",
        ),
    ];

    dedupe_node_dirs(
        candidates
            .into_iter()
            .filter_map(|(base, rel, inner)| {
                let root = base?.join(rel);
                root.is_dir().then_some(NodeDir {
                    root,
                    inner,
                    cache_owned: false,
                })
            })
            .collect(),
    )
}

/// Drop a root already in the list, keeping the FIRST — which preserves the
/// precedence the table above documents.
///
/// Every manager is listed twice on purpose, once from its own environment
/// variable and once from its default location, and on an ordinary machine those
/// name the SAME directory: nvm's installer writes `NVM_DIR="$HOME/.nvm"`. Without
/// this the tree is read, filtered and ranked twice, so every candidate reaches
/// [`discover_external_smol_node`]'s ranked list twice — and on a cold probe cache
/// that is two `node --version` execs per candidate to learn one answer, which is
/// the exact cost that function exists to avoid. Measured on a host with 91 nvm
/// installs: 180 probe lookups for 91 binaries, 19 ms of a 26 ms pre-spawn.
///
/// Keyed on the interior path too, so a manager that shares a root with another
/// layout is not silently dropped.
///
/// Lexical rather than canonical: a trailing slash or a `.` segment already
/// compares equal component-wise, and resolving symlinks would spend a syscall per
/// root to catch a shape no manager's default layout produces.
fn dedupe_node_dirs(dirs: Vec<NodeDir>) -> Vec<NodeDir> {
    let mut seen: Vec<(PathBuf, &'static str)> = Vec::new();
    dirs.into_iter()
        .filter(|dir| {
            let key = (dir.root.clone(), dir.inner);
            let fresh = !seen.contains(&key);
            if fresh {
                seen.push(key);
            }
            fresh
        })
        .collect()
}

/// Does a discovered `candidate` satisfy this smol payload's version policy?
/// Kept as one predicate so managed-layout scans and PATH discovery cannot drift.
///
/// A CAPABILITY refusal is reported, once; an ordinary version miss stays quiet.
/// The asymmetry is the point: a user can read "needs >= 26, found 22" off the
/// numbers, but 23.4 looks strictly newer than a 22.15 floor and is refused
/// anyway, so silence there reads as a ~50 MB download for no reason at all.
fn smol_candidate_matches(candidate: &NodeVersion, target: &SmolTarget) -> bool {
    if target.requires_augmentation
        && !candidate.supports_augmentation()
        && target.version_policy_admits(candidate)
    {
        static REPORTED: std::sync::Once = std::sync::Once::new();
        REPORTED.call_once(|| {
            eprintln!(
                "nub: found Node {candidate}, but this program needs module.registerHooks, \
                 which arrived in {} — looking for another",
                candidate.fast_tier_floor_for_line()
            );
        });
    }
    target.matches(candidate)
}

/// Candidates from one directory: `(already trusted, needs probing)`.
///
/// Split because verifying an external candidate costs a full `node` process spawn
/// (~28 ms measured), and the old shape paid one PER MANAGER just to discover what
/// the directory names already said. See [`discover_external_smol_node`].
type NodeDirScan = (Option<(PathBuf, NodeVersion)>, Vec<(PathBuf, NodeVersion)>);

/// Scan one install root for the newest Node satisfying the payload's version
/// policy that can also actually RUN here — the same libc gate the embed-shape
/// dedup applies, which matters more for a version manager's tree than for nub's
/// own store, since nothing nub controls put it there.
fn best_node_in(dir: &NodeDir, target: &SmolTarget, triple: &str) -> NodeDirScan {
    if dir.cache_owned && cache::revalidate(&dir.root).is_err() {
        return (None, Vec::new());
    }
    let mut candidates = Vec::new();
    let Ok(entries) = fs::read_dir(&dir.root) else {
        return (None, Vec::new());
    };
    for entry in entries.flatten() {
        let Ok(claimed) = entry.file_name().to_string_lossy().parse::<NodeVersion>() else {
            continue;
        };
        let mut version_dir = entry.path();
        if !dir.inner.is_empty() {
            version_dir = version_dir.join(dir.inner);
        }
        let bin = node_in_version_dir(&version_dir);
        if (dir.cache_owned && !trusted_node_in_version_dir(&version_dir))
            || (!dir.cache_owned && !is_executable_file(&bin))
            || !store_node_matches_target(&bin, triple)
        {
            continue;
        }

        if dir.cache_owned {
            if smol_candidate_matches(&claimed, target) {
                candidates.push((bin, claimed));
            }
        } else {
            // The directory name is only an ordering hint in an external trust
            // domain. Execute the candidate before it can relax the app cache to
            // DataOnly; this proves both that it runs and which version it is.
            candidates.push((bin, claimed));
        }
    }
    candidates.sort_by(|(_, left), (_, right)| right.cmp(left));
    if dir.cache_owned {
        // Our own store: the directory name is ours and already trusted, so the
        // best candidate needs no exec to confirm it.
        return (candidates.into_iter().next(), Vec::new());
    }
    // An external manager's directory names are only an ORDERING HINT, so nothing
    // here is accepted yet. Hand the ranked list back unprobed and let the caller
    // rank across every manager before spending a process on one.
    (None, candidates)
}

/// A half-extracted, empty, or permission-stripped `bin/node` in a tree nub does not own
/// must lose to the next candidate rather than be selected and fail at spawn — the
/// `noexec` remedy only covers paths under the launcher's own cache base, so a
/// version manager's would surface as a bare "Permission denied".
#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    kept::has_content(path) && fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}
#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    kept::has_content(path)
}

/// The first `node` on `path` that runs and that the payload accepts. A folder may hold
/// one that is too old, in front of the one the user installed since.
fn probe_path_node(
    probes: &cache::ProbeStore,
    target: &SmolTarget,
    path: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, NodeVersion, NodeOrigin)> {
    nub_core::all_on_path_in(path?, node_exe_name()).find_map(|node| {
        let (version, origin) = probe_node_version(probes, &node)?;
        smol_candidate_matches(&version, target).then_some((node, version, origin))
    })
}

/// The version of the Node at `path` and whether that path is a shim, from a remembered
/// verdict when one applies and an exec otherwise. Logs which of the two happened under
/// `__NUB_LAUNCHER_TIMING`; an exec is a full `node` process spawn (~28 ms), so on a
/// COLD probe cache the exec count is the whole story for smol start-up.
///
/// It is not the story on a WARM one, and this comment used to say it was — that the
/// exec "accounts for the whole warm gap between the two shapes". A warm launch takes
/// the cache-hit branch above and execs nothing, so it cannot. Measured on linux-x64,
/// hello-world artifact, min of 25 interleaved runs, one Node on PATH and no version
/// manager installed: the launcher's own pre-spawn work is 0.56 ms for embed against
/// 0.66 ms for smol, and the 0.10 ms between them is ~0.05 ms of
/// `discover_external_smol_node` (the version-manager root scan plus
/// `cache::ProbeStore::resolve`, both of which embed skips entirely), ~0.03 ms reading
/// this verdict back off disk, and ~0.06 ms extra in `discovery::accepted_env_flags`,
/// because a DISCOVERED Node is probe-gated where a managed one is trusted from its
/// version. The first two grow with how many Nodes the machine has — ~0.011 ms per
/// installed version, since every candidate is stat'd (and, on Linux, ELF-checked)
/// before the ranked list is probed.
///
/// A stale or untrusted entry simply means another exec, so every failure path here
/// is the slow answer rather than a wrong one.
fn probe_node_version(
    probes: &cache::ProbeStore,
    path: &Path,
) -> Option<(NodeVersion, NodeOrigin)> {
    let stamp = node_binary_stamp(path);
    if let Some(stamp) = &stamp {
        if let Some(version) = probes.read_node_version(path, stamp) {
            if let Ok(parsed) = version.parse() {
                phase_with(|| format!("  probe cache HIT: {}", path.display()));
                return Some((parsed, NodeOrigin::Discovered));
            }
        }
    }
    phase_with(|| format!("  PROBE EXEC: {}", path.display()));
    let ProbedNode {
        version,
        direct,
        env_flags,
    } = probe_node_version_inner(path)?;
    discovery::remember_accepted_env_flags(path, &version, &env_flags);
    // A version manager's shim is one path serving whichever Node the directory
    // selects, so only a path that IS the binary that answered may be remembered.
    if let Some(stamp) = stamp.as_ref().filter(|_| direct) {
        cache::write_node_version(path, stamp, &version.to_string());
    }
    let origin = if direct {
        NodeOrigin::Discovered
    } else {
        NodeOrigin::Shim
    };
    Some((version, origin))
}

/// Identity of the binary this verdict describes, so a replaced Node is re-probed.
///
/// `mtime + size` has a documented failure — two different files sharing both — and
/// this repo has already been bitten by exactly that shape in `ROOT_MANIFEST_CACHE`
/// on Windows. It is acceptable here because distinct Node builds differ in size,
/// so a collision needs a same-size rebuild landing inside one timestamp tick, and
/// the cost of losing that bet is one launch on a mislabelled Node rather than a
/// safety property: the posture checks that gate cache execution are unaffected.
fn node_binary_stamp(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    let mtime = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{mtime}:{}", metadata.len()))
}

/// What a Node said about itself.
#[derive(Debug, PartialEq)]
struct ProbedNode {
    version: NodeVersion,
    /// Whether the path that was started is that Node rather than a shim that ran it.
    direct: bool,
    /// The flags it accepts, asked for with the rest because `discovery::accepted_env_flags`
    /// would start it once more for them. Empty when it didn't say.
    env_flags: String,
}

/// Start the Node at `path` and ask it. A binary that cannot answer the `-e` probe still
/// reports `--version`, counted as not direct since nothing about its identity was learned.
fn probe_node_version_inner(path: &Path) -> Option<ProbedNode> {
    let mut probe = Command::new(path);
    probe
        .arg("-e")
        .arg(
            "process.stdout.write([process.version, process.execPath, \
             ...process.allowedNodeEnvironmentFlags].join(\"\\n\"))",
        )
        .env_remove("NODE_OPTIONS");
    hidden::apply(&mut probe);
    if let Ok(out) = probe.output()
        && out.status.success()
    {
        let answer = String::from_utf8_lossy(&out.stdout);
        let mut lines = answer.splitn(3, '\n');
        if let (Some(version), Some(exec_path)) = (lines.next(), lines.next())
            && let Ok(version) = version.trim().parse()
        {
            return Some(ProbedNode {
                version,
                direct: same_file(path, Path::new(exec_path.trim())),
                env_flags: lines.next().unwrap_or_default().to_string(),
            });
        }
    }
    let mut probe = Command::new(path);
    probe.arg("--version");
    hidden::apply(&mut probe);
    let out = probe.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(ProbedNode {
        version: String::from_utf8_lossy(&out.stdout).trim().parse().ok()?,
        direct: false,
        env_flags: String::new(),
    })
}

/// Whether two paths name one file, hard links included where the platform says.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (fs::metadata(a), fs::metadata(b)) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Minimal `which`: first PATH entry containing an executable `name`.
fn which_on_path(name: &str) -> Option<PathBuf> {
    which_in_path(std::env::var_os("PATH").as_deref(), name)
}

fn which_in_path(path: Option<&std::ffi::OsStr>, name: &str) -> Option<PathBuf> {
    nub_core::find_on_path_in(path, &[name])
}

/// Provision `version` for the host from nodejs.org. The launcher keeps TLS out
/// of process by downloading through curl/wget, then uses nub-core's capped
/// `.tar.xz`/`.zip` extractor. Installs into Nub's store so `nub run` and future
/// launches reuse it.
fn provision_smol_node(version: &NodeVersion, base: &Path, notice: &FirstRun) -> Result<PathBuf> {
    let token = host_platform_token();
    let archive_ext = host_archive_ext();
    let mirror = smol_mirror_base();
    let filename = format!("node-v{version}-{token}.{archive_ext}");
    let url = format!("{mirror}/v{version}/{filename}");

    // The probed base, not `discovery::node_store_dir()`: provisioning WRITES, so
    // it must land where the write probe succeeded.
    let store = base.join("node");
    ensure_trusted_cache_parent(&store)?;
    let final_dir = store.join(version.to_string());
    let _turn = nub_core::install_lock::install_turn(
        &store,
        &version.to_string(),
        || smol_node_cache_is_ready(&final_dir),
        || notice.announce(),
    );
    if smol_node_cache_is_ready(&final_dir) {
        return Ok(node_in_version_dir(&final_dir));
    }
    let work = store.join(unpacked::staging_name(&format!("smol.{version}")));
    let _ = fs::remove_dir_all(&work);
    create_staging_dir(&work)?;

    let archive = work.join(&filename);
    notice.announce();
    download_via_shell(&url, &archive, notice).inspect_err(|_| {
        let _ = fs::remove_dir_all(&work);
    })?;

    // Verify the archive's SHA-256 against SHASUMS256.txt BEFORE anything reaches
    // the shared store — `nub run` and the embed-shape dedup path later TRUST that
    // store without re-verifying, so an unverified write would poison them. Matches
    // version_management::provision_node_from's fail-closed commit gate.
    let shasums_path = work.join("SHASUMS256.txt");
    let shasums_url = format!("{mirror}/v{version}/SHASUMS256.txt");
    download_via_shell(&shasums_url, &shasums_path, notice).inspect_err(|_| {
        let _ = fs::remove_dir_all(&work);
    })?;
    let shasums = fs::read_to_string(&shasums_path)
        .with_context(|| format!("reading {}", shasums_path.display()))
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&work);
        })?;
    verify_archive_checksum(&archive, &shasums, &filename).inspect_err(|_| {
        let _ = fs::remove_dir_all(&work);
    })?;

    let unpack = work.join("unpack");
    create_staging_dir(&unpack).inspect_err(|_| {
        let _ = fs::remove_dir_all(&work);
    })?;
    let extracted = extract_verified_node_archive(&archive, &unpack).inspect_err(|_| {
        let _ = fs::remove_dir_all(&work);
    })?;

    let expected_top = format!("node-v{version}-{token}");
    if extracted.file_name() != Some(std::ffi::OsStr::new(&expected_top)) {
        let _ = fs::remove_dir_all(&work);
        bail!(
            "Node archive extracted an unexpected top-level directory: {}",
            extracted.display()
        );
    }
    publish_cache_dir(
        &extracted,
        &final_dir,
        Flush::First,
        smol_node_cache_is_ready,
    )
    .inspect_err(|_| {
        let _ = fs::remove_dir_all(&work);
    })?;
    let _ = fs::remove_dir_all(&work);

    let node = node_in_version_dir(&final_dir);
    if !trusted_node_in_version_dir(&final_dir) {
        bail!(
            "provisioned Node {version} but its binary is missing at {}",
            node.display()
        );
    }
    Ok(node)
}

/// A newly provisioned smol tree carries the completion marker. A complete
/// unmarked tree is also accepted because the ordinary Nub Node installer
/// publishes the same version key atomically without this launcher's marker.
/// In both cases every path component used to execute Node must be a trusted
/// real directory/file rather than a symlink or Windows reparse point.
fn smol_node_cache_is_ready(version_dir: &Path) -> bool {
    if !trusted_node_in_version_dir(version_dir) {
        return false;
    }
    let marker = version_dir.join(CACHE_COMPLETE_MARKER);
    !path_entry_exists(&marker) || completion_marker_is_ready(version_dir)
}

fn trusted_node_in_version_dir(version_dir: &Path) -> bool {
    if !cache_artifact_directory_is_trusted(version_dir) {
        return false;
    }
    let node = node_in_version_dir(version_dir);
    #[cfg(unix)]
    if !is_real_directory(&version_dir.join("bin")) {
        return false;
    }
    fs::symlink_metadata(&node)
        .is_ok_and(|metadata| metadata_is_trusted_regular_file(&node, &metadata))
        && is_executable_file(&node)
}

/// Download `url` to `dest` via `curl`, then `wget`. When neither exists, the
/// no-downloader error names the fix (a binary built with the default shape).
///
/// While the first-run box owns the terminal the downloader's own progress meter
/// is silenced — two writers on one screen is torn output; the box's spinner is
/// the only feedback. It is silenced off a TTY too: nobody is watching a pipe or
/// a log file, and a progress meter there is the one thing that breaks the
/// otherwise byte-exact silence a non-interactive first run promises. An
/// interactive run without the box still gets the meter.
fn download_via_shell(url: &str, dest: &Path, notice: &FirstRun) -> Result<()> {
    download_via_commands(
        url,
        dest,
        notice,
        which_on_path("curl").as_deref(),
        which_on_path("wget").as_deref(),
    )
}

fn download_via_commands(
    url: &str,
    dest: &Path,
    notice: &FirstRun,
    curl: Option<&Path>,
    wget: Option<&Path>,
) -> Result<()> {
    // Guard the download, not the downloader: a refused curl would otherwise
    // fall through to wget. `file://` is the tests' local release seam.
    if url.starts_with("https://") || url.starts_with("http://") {
        nub_core::host_guard::check_code_fetch("a Node release", url)?;
    }
    let muted = notice.owns_terminal() || !std::io::stderr().is_terminal();
    let mut failures = Vec::new();

    if let Some(curl) = curl {
        let mut cmd = Command::new(curl);
        hidden::apply(&mut cmd);
        cmd.arg("-fSL");
        if muted {
            cmd.arg("-s");
        }
        match run_curl(cmd.arg("-o").arg(dest).arg(url)) {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => failures.push(format!("curl failed to download {url} ({status})")),
            Err(error) => failures.push(format!("running curl: {error}")),
        }
    }
    if let Some(wget) = wget {
        let mut cmd = Command::new(wget);
        hidden::apply(&mut cmd);
        cmd.args(WGET_STALL_ARGS);
        if muted {
            cmd.arg("-q");
        }
        match cmd.arg("-O").arg(dest).arg(url).status() {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => failures.push(format!("wget failed to download {url} ({status})")),
            Err(error) => failures.push(format!("running wget: {error}")),
        }
    }
    if !failures.is_empty() {
        bail!("failed to download {url}: {}", failures.join("; "));
    }
    bail!(
        "no HTTPS downloader found (need `curl` or `wget`) to provision Node.\n\
         \x20\x20Install curl or wget, or use a binary built with the default \
         (embed-Node) shape, which needs no download."
    )
}

/// Fail-closed SHA-256 gate: the archive's digest must match its line in
/// SHASUMS256.txt, or the install aborts before anything is committed. Mirrors
/// `version_management::download::verify_checksum` exactly.
fn verify_archive_checksum(archive: &Path, shasums: &str, filename: &str) -> Result<()> {
    let expected = checksum_for(shasums, filename)
        .with_context(|| format!("{filename} is not listed in SHASUMS256.txt — refusing"))?;
    let actual = sha256_hex_of_file(archive)?;
    if actual.eq_ignore_ascii_case(&expected) {
        Ok(())
    } else {
        bail!("checksum mismatch for {filename}: expected {expected}, got {actual}");
    }
}

/// The SHASUMS256.txt hash for `filename` (`<64-hex>  <name>`), lowercased, or
/// `None` if absent/malformed. Byte-identical to nub-core's `checksum_for`.
fn checksum_for(shasums: &str, filename: &str) -> Option<String> {
    shasums.lines().find_map(|line| {
        let (hash, rest) = line.split_once(char::is_whitespace)?;
        let name = rest.trim_start();
        let valid = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        (valid && name == filename).then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex_of_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// The `NODEJS_ORG_MIRROR` override (nvm/n convention), else the default dist
/// base (unofficial-builds for musl).
fn smol_mirror_base() -> String {
    if let Ok(m) = std::env::var("NODEJS_ORG_MIRROR") {
        let m = m.trim_end_matches('/');
        if !m.is_empty() {
            return m.to_string();
        }
    }
    if is_musl() {
        "https://unofficial-builds.nodejs.org/download/release".to_string()
    } else {
        "https://nodejs.org/dist".to_string()
    }
}

// ---- app extraction -----------------------------------------------------------

/// Extract the bundled app files into `<cache>/compile-app/<app-key>/`. A warm
/// run accepts only a completed extraction. A damaged file in one is written again, and
/// an interrupted one is replaced through the same staged publication as the embedded Node.
fn ensure_app(view: &PayloadView<'_>, base: &Path) -> Result<PathBuf> {
    let app_dir = app_cache_dir(base, &view.manifest);
    if app_is_usable(view, &app_dir) {
        return Ok(app_dir);
    }
    let _turn = turn_to_unpack(&app_dir, || app_cache_is_ready(view, &app_dir))?;
    if app_is_usable(view, &app_dir) || restore_app_files(view, base, &app_dir)? {
        return Ok(app_dir);
    }

    let (tmp, held) = new_staging_dir(base, unpacked::COMPILED_APPS)?;
    // A partial tree goes now rather than with the next cleanup; `publish_cache_dir`
    // owns the staging directory from here on.
    extract_app_files(view, &view.app_files, &tmp)
        .and_then(|()| match app_cache_matches_payload(view, &tmp) {
            true => Ok(()),
            false => Err(failed_validation(&tmp)),
        })
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&tmp);
        })?;
    drop(held);
    publish_cache_dir(&tmp, &app_dir, Flush::Noted, |dir| {
        app_cache_is_ready(view, dir)
    })?;
    Ok(app_dir)
}

/// Write the damaged files of the app at `app_dir` again and leave everything else there
/// alone, since what its program saved has no other copy. The directory is named by what is
/// in the payload, so files from two unpackings fit together. False where only a new
/// directory helps.
fn restore_app_files(view: &PayloadView<'_>, base: &Path, app_dir: &Path) -> Result<bool> {
    // A first start has nothing to restore, and needs no lock.
    if !completion_marker_is_ready(app_dir) {
        return Ok(false);
    }
    let _lock = lock_cache_publication(app_dir)?;
    let is_doubtful = on_disk::is_doubtful(app_dir);
    let Some(damaged) = damaged_app_files(view, app_dir, is_doubtful) else {
        return Ok(false);
    };
    phase_with(|| format!("  writing {} files again", damaged.len()));

    let (tmp, _held) = new_staging_dir(base, unpacked::COMPILED_APPS)?;
    // They are written out first. A note with a new date would also cover what the program
    // wrote before now.
    let restored = extract_app_files(view, damaged.iter().copied(), &tmp)
        .inspect(|()| take_quarantine_off(&tmp))
        .and_then(|()| kept::sync_tree(&tmp))
        .and_then(|()| move_app_files(view, &damaged, &tmp, app_dir));
    let _ = fs::remove_dir_all(&tmp);
    if is_doubtful && matches!(restored, Ok(true)) {
        on_disk::settle(app_dir);
    }
    restored
}

/// Move `files` from `tmp` to their places in the app at `app_dir`. False if something else
/// is in the way, such as a link where a directory belongs.
fn move_app_files(
    view: &PayloadView<'_>,
    files: &[&AppFile<&[u8]>],
    tmp: &Path,
    app_dir: &Path,
) -> Result<bool> {
    let dests: Vec<_> = files.iter().map(|file| app_dir.join(&file.name)).collect();
    let empty_dirs = view.manifest.app_dirs.iter().map(|dir| app_dir.join(dir));
    let parents = dests.iter().filter_map(|dest| dest.parent());
    let mut dirs = empty_dirs.chain(parents.map(Path::to_path_buf));
    if dests.iter().any(|dest| is_real_directory(dest))
        || !dirs.all(|dir| create_staging_subdirs(app_dir, &dir).is_ok())
    {
        return Ok(false);
    }
    for (file, dest) in files.iter().zip(&dests) {
        fs::rename(tmp.join(&file.name), dest).map_err(|error| {
            match cache_path_is_in_use(&error, dest) {
                true => cache_is_in_use(dest),
                false => anyhow!(error).context(format!("writing {} again", dest.display())),
            }
        })?;
    }
    Ok(true)
}

/// A new directory in the cache to unpack into. While the handle is open, no cleanup takes it
/// for what an interrupted start left behind.
fn new_staging_dir(base: &Path, owner: &str) -> Result<(PathBuf, Option<fs::File>)> {
    let tmp = base.join(unpacked::staging_name(owner));
    create_staging_dir(&tmp)?;
    let held = unpacked::hold(&tmp);
    Ok((tmp, held))
}

/// Wait while another start unpacks what belongs at `cache_dir`. A machine that starts a
/// program many times at once needs it unpacked only once.
fn turn_to_unpack(cache_dir: &Path, unpacked: impl Fn() -> bool) -> Result<Option<fs::File>> {
    let (Some(parent), Some(key)) = (cache_dir.parent(), cache_dir.file_name()) else {
        bail!("cache path has no parent: {}", cache_dir.display());
    };
    ensure_trusted_cache_parent(parent)?;
    let key = key.to_string_lossy();
    Ok(install_lock::unpack_turn(parent, &key, unpacked))
}

/// Write `files` of the payload into the staging directory `tmp`.
fn extract_app_files<'v, 'p: 'v>(
    view: &PayloadView<'_>,
    files: impl IntoIterator<Item = &'v AppFile<&'p [u8]>>,
    tmp: &Path,
) -> Result<()> {
    let mut split = ExtractSplit::default();
    // One decompressor for the whole payload, and one pass per DIRECTORY rather
    // than per file. Both exist because this loop runs per file and a payload is
    // routinely thousands of them: an ejected `node_modules` reaches ~2700 files
    // across ~500 directories nested seven deep, so the naive forms did ~19k
    // redundant `create_dir` calls and built a fresh zstd context 2700 times.
    let mut dirs = std::collections::HashSet::new();
    let mut decoder = new_app_decoder(&view.manifest)?;
    for name in &view.manifest.app_dirs {
        if !is_safe_relative_name(name) {
            bail!("compiled payload has an unsafe directory name: {name:?}");
        }
        create_staging_subdirs(tmp, &tmp.join(name))?;
    }
    let mut count = 0;
    for file in files {
        count += 1;
        let name = &file.name;
        // Refuse a payload file name that could escape the extraction dir — a
        // corrupted/hostile section must not write outside `tmp` via `..`, an
        // absolute path, or a leading separator. Names are nested and partly
        // user-derived since `--include` landed, so `nub compile` checks the
        // same predicate at build time; this stays as the last line of defense.
        if !is_safe_relative_name(name) {
            bail!("compiled payload has an unsafe file name: {name:?}");
        }
        if name == CACHE_COMPLETE_MARKER {
            bail!("compiled payload uses reserved cache file name: {name:?}");
        }
        let dest = tmp.join(name);
        let mark = split.start();
        // `create_staging_subdirs` creates and normalizes every ancestor, so a
        // parent seen once needs no second pass. Nothing removes a directory
        // inside this loop, which is what makes remembering it sound.
        if let Some(parent) = dest.parent()
            && !dirs.contains(parent)
        {
            create_staging_subdirs(tmp, parent)?;
            dirs.insert(parent.to_path_buf());
        }
        let mark = split.lap(mark, |s| &mut s.mkdir);
        let bytes = app_bytes(&view.manifest, file, decoder.as_mut())?;
        let mark = split.lap(mark, |s| &mut s.decode);
        write_file(&dest, &bytes)?;
        split.lap(mark, |s| &mut s.write);
        if file.executable {
            set_app_file_executable(&dest)?;
        }
    }
    split.report(count);
    Ok(())
}

/// Where the extraction loop's wall clock goes, split three ways.
///
/// Only accumulated when `__NUB_LAUNCHER_TIMING` is set — a payload runs to
/// thousands of files, so two unconditional `Instant::now()` calls per file would
/// be a measurable tax on the path this exists to measure. Guessing which of the
/// three dominates has been wrong more than once: the loop is per-file in all
/// three, and which one owns the time depends on the payload's shape.
#[derive(Default)]
struct ExtractSplit {
    mkdir: std::time::Duration,
    decode: std::time::Duration,
    write: std::time::Duration,
}

impl ExtractSplit {
    fn start(&self) -> Option<std::time::Instant> {
        timing_enabled().then(std::time::Instant::now)
    }

    fn lap(
        &mut self,
        mark: Option<std::time::Instant>,
        field: fn(&mut Self) -> &mut std::time::Duration,
    ) -> Option<std::time::Instant> {
        let mark = mark?;
        let now = std::time::Instant::now();
        *field(self) += now - mark;
        Some(now)
    }

    fn report(&self, files: usize) {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        phase_with(|| {
            format!(
                "  extract split: {files} files — mkdir {:.1} ms, decode {:.1} ms, write {:.1} ms",
                ms(self.mkdir),
                ms(self.decode),
                ms(self.write)
            )
        });
    }
}

// ---- helpers ------------------------------------------------------------------

/// A short, filesystem-safe key from a hex content hash.
fn short_key(hex: &str) -> String {
    let s: String = hex.chars().take(16).collect();
    if s.is_empty() { "0".into() } else { s }
}

/// Print the Node runtime notice embedded in a V2 payload. This is deliberately
/// called before cache resolution: the notice must be readable without
/// extracting, provisioning, or executing anything.
fn print_embedded_node_license(view: &PayloadView<'_>) -> Result<()> {
    if view.node_license_blob.is_empty() {
        bail!(
            "this compiled binary has no embedded runtime notice \
             (it was built with --smol or uses a legacy payload)"
        );
    }
    let mut decoder = zstd::stream::Decoder::new(view.node_license_blob)
        .map_err(|e| anyhow!("decompressing the embedded runtime notice: {e}"))?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    std::io::copy(&mut decoder, &mut out).context("writing the embedded runtime notice")?;
    out.flush()
        .context("flushing the embedded runtime notice")?;
    Ok(())
}

/// A payload file's real bytes, decompressing only if the payload stores them
/// compressed. Borrowed on the uncompressed path, so an older payload stays
/// zero-copy out of the mapped image.
fn app_bytes<'a>(
    manifest: &Manifest,
    file: &AppFile<&'a [u8]>,
    decoder: Option<&mut zstd::bulk::Decompressor<'_>>,
) -> Result<Cow<'a, [u8]>> {
    if !manifest.app_compressed {
        return Ok(Cow::Borrowed(file.bytes));
    }
    // The one-shot decoder against a caller-owned context, when the caller has
    // one and the payload records the plain size. `zstd::decode_all` is the
    // STREAMING decoder: it builds a fresh `ZSTD_DCtx` plus input and output
    // buffers on every call, and the build stores each file as its own level-19
    // frame, so a payload of N files paid that setup N times. Reusing the context
    // also lets the exact `plain_size` size the output buffer, so the decode does
    // not grow a `Vec` as it goes.
    if let Some(decoder) = decoder
        && let Some(size) = file.plain_size
    {
        return decoder
            .decompress(file.bytes, size as usize)
            .map(Cow::Owned)
            .with_context(|| format!("decompressing {} from the payload", file.name));
    }
    zstd::decode_all(file.bytes)
        .map(Cow::Owned)
        .with_context(|| format!("decompressing {} from the payload", file.name))
}

/// A decompression context to reuse across a payload, or `None` when the payload
/// stores its files uncompressed and nothing will decode. Allocating one costs a
/// few hundred kilobytes, so the uncompressed shapes — SEA assets, an inline
/// brotli payload — do not pay for it.
fn new_app_decoder(manifest: &Manifest) -> Result<Option<zstd::bulk::Decompressor<'static>>> {
    if !manifest.app_compressed {
        return Ok(None);
    }
    zstd::bulk::Decompressor::new()
        .map(Some)
        .context("creating the payload decompressor")
}

/// Write one extracted file. When it has to reach the disk is `publish_cache_dir`'s to say.
fn write_file(dest: &Path, data: &[u8]) -> Result<()> {
    let mut file =
        create_private_file(dest).with_context(|| format!("creating {}", dest.display()))?;
    file.write_all(data)
        .with_context(|| format!("writing {}", dest.display()))
}

fn create_staging_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    };
    #[cfg(not(unix))]
    let result = fs::create_dir(path);
    result.with_context(|| format!("creating {}", path.display()))?;
    // Nothing is in it yet, and a directory that could not be made private is
    // of no use to the caller.
    normalize_staging_dir(path).inspect_err(|_| {
        let _ = fs::remove_dir(path);
    })
}

fn create_staging_subdirs(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("staging path escapes {}", root.display()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            bail!("invalid staging directory path: {}", path.display());
        };
        current.push(name);

        #[cfg(unix)]
        let result = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&current)
        };
        #[cfg(not(unix))]
        let result = fs::create_dir(&current);
        if let Err(error) = result {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(
                    anyhow::Error::new(error).context(format!("creating {}", current.display()))
                );
            }
        }
        normalize_staging_dir(&current)?;
    }
    Ok(())
}

fn normalize_staging_dir(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading staging directory {}", path.display()))?;
    if !metadata.file_type().is_dir() || metadata_is_windows_reparse_point(&metadata) {
        bail!(
            "staging directory is not a real directory: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting private mode on {}", path.display()))?;
    }
    Ok(())
}

fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Take macOS's download mark off the files of the staged tree `dir`.
///
/// Some apps have every file marked that a program writes which was started in them, such as
/// a Git client with a terminal. Gatekeeper then stops the Node this program brought along,
/// and its native packages, however the program itself is signed, and it stops them in every
/// other terminal too, because the cache is shared. The files need no second check: they
/// were part of the program, or matched the checksum of the Node release.
fn take_quarantine_off(dir: &Path) {
    /// False once a file had no mark, or one that this process may not take off. The others
    /// were written by the same process, so they are no different.
    fn clear(dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return true;
        };
        entries.flatten().all(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => clear(&entry.path()),
            Ok(kind) if kind.is_file() => {
                nub_core::quarantine::clear(&entry.path()).unwrap_or(false)
            }
            _ => true,
        })
    }
    if cfg!(target_os = "macos") {
        clear(dir);
    }
}

/// Write the completion marker, once everything else is in the staged tree.
fn seal_cache_dir(tmp: &Path) -> Result<()> {
    let marker = tmp.join(CACHE_COMPLETE_MARKER);
    create_private_file(&marker)
        .map(drop)
        .with_context(|| format!("recording completion at {}", marker.display()))
}

/// How a published tree is kept from being trusted after a power cut that damaged it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flush {
    /// It is written out before it gets its name, because others start from it who know
    /// nothing of a note.
    First,
    /// Nobody waits for the disk. A note says when to look again (see [`on_disk`]).
    Noted,
}

/// Seal, content-validate, and atomically publish a staged cache tree. A valid
/// destination is a safe concurrent winner. Anything else at the final key is
/// stale or interrupted state, so move it aside atomically before publishing the
/// replacement rather than treating one marker's presence as a valid cache hit.
///
/// The lock is held around both the completeness check and stale-path swap. A
/// prior check followed by `remove_dir_all` let two launchers interleave: the
/// loser could observe an incomplete path, a winner could publish, then the
/// loser could recursively delete that complete winner. Advisory file locks are
/// released by the OS if a launcher crashes, so they serialize publication
/// without leaving a stale lock behind.
fn publish_cache_dir<F>(tmp: &Path, dest: &Path, flush: Flush, is_complete: F) -> Result<()>
where
    F: Fn(&Path) -> bool,
{
    let boot = match flush {
        Flush::Noted if !on_disk::memory_is_short() => on_disk::current_boot(),
        _ => None,
    };
    take_quarantine_off(tmp);
    seal_cache_dir(tmp)
        .and_then(|()| match boot {
            Some(_) => Ok(()),
            None => kept::sync_tree(tmp),
        })
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(tmp);
        })?;
    phase("   publish: sealed");
    if !is_complete(tmp) {
        let _ = fs::remove_dir_all(tmp);
        return Err(failed_validation(tmp));
    }
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("cache path has no parent: {}", dest.display()))?;
    ensure_trusted_cache_parent(parent).inspect_err(|_| {
        let _ = fs::remove_dir_all(tmp);
    })?;
    cache::revalidate(parent)
        .with_context(|| format!("revalidating publication parent {}", parent.display()))
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(tmp);
        })?;
    let _publication_lock = lock_cache_publication(dest).inspect_err(|_| {
        let _ = fs::remove_dir_all(tmp);
    })?;

    // Validate a concurrent winner before discarding the staged replacement.
    if is_complete(dest) {
        let _ = fs::remove_dir_all(tmp);
        return Ok(());
    }

    if let Some(boot) = &boot
        && on_disk::note(dest, boot).is_err()
    {
        kept::sync_tree(tmp).inspect_err(|_| {
            let _ = fs::remove_dir_all(tmp);
        })?;
    }

    let install = |e: std::io::Error| {
        anyhow::Error::new(e).context(format!("publishing extracted cache at {}", dest.display()))
    };
    match fs::rename(tmp, dest) {
        Ok(()) => {}
        Err(first) => match move_incomplete_cache_path_aside_locked(dest, &is_complete)
            .inspect_err(|_| {
                let _ = fs::remove_dir_all(tmp);
            })? {
            ExistingCachePath::Complete => {
                let _ = fs::remove_dir_all(tmp);
                return Ok(());
            }
            ExistingCachePath::Missing => match fs::rename(tmp, dest) {
                Ok(()) => {}
                Err(_) if is_complete(dest) => {
                    let _ = fs::remove_dir_all(tmp);
                    return Ok(());
                }
                Err(second) => {
                    let _ = fs::remove_dir_all(tmp);
                    return Err(install(second).context(first));
                }
            },
            ExistingCachePath::Moved(stale) => match fs::rename(tmp, dest) {
                Ok(()) => {
                    remove_moved_cache_path(&stale);
                }
                Err(_) if is_complete(dest) => {
                    let _ = fs::remove_dir_all(tmp);
                    remove_moved_cache_path(&stale);
                    return Ok(());
                }
                Err(second) => {
                    let _ = fs::remove_dir_all(tmp);
                    // Do not strand a usable old tree if publication failed after
                    // moving it aside. Another winner takes precedence if it
                    // appeared despite the advisory lock.
                    if !path_entry_exists(dest) {
                        let _ = fs::rename(&stale, dest);
                    }
                    return Err(install(second).context(first));
                }
            },
        },
    }

    // A lost directory-entry update merely causes a future re-extraction; it
    // cannot make an unmarked tree look ready. Best effort keeps the launcher
    // portable while making the normal Unix crash-consistency path durable.
    #[cfg(unix)]
    if boot.is_none() {
        let _ = kept::sync_folder(parent);
    }
    Ok(())
}

fn failed_validation(staged: &Path) -> anyhow::Error {
    anyhow!(
        "staged cache failed integrity validation at {}",
        staged.display()
    )
}

fn ensure_trusted_cache_parent(path: &Path) -> Result<()> {
    let create = match fs::symlink_metadata(path) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => return Err(anyhow::Error::new(error)),
    };
    if create {
        #[cfg(unix)]
        let result = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(path)
        };
        #[cfg(not(unix))]
        let result = fs::create_dir(path);
        if let Err(error) = result {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(
                    anyhow::Error::new(error).context(format!("creating {}", path.display()))
                );
            }
        }
    }
    if !is_real_directory(path) {
        bail!(
            "cache artifact parent is not a trusted directory: {}",
            path.display()
        );
    }
    cache::revalidate(path)
        .with_context(|| format!("revalidating cache artifact parent {}", path.display()))?;
    Ok(())
}

/// Open the per-artifact publication lock. It lives next to the artifact rather
/// than inside it, so a stale artifact can be deleted while its lock remains
/// stable. `File::lock` is cross-platform and releases on process exit.
fn lock_cache_publication(dest: &Path) -> Result<fs::File> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("cache path has no parent: {}", dest.display()))?;
    let name = dest
        .file_name()
        .ok_or_else(|| anyhow!("cache path has no file name: {}", dest.display()))?;
    let mut lock_name = name.to_os_string();
    lock_name.push(".nub-publish.lock");
    let lock_path = parent.join(lock_name);
    cache::revalidate(parent)
        .with_context(|| format!("revalidating cache lock parent {}", parent.display()))?;
    if let Ok(metadata) = fs::symlink_metadata(&lock_path)
        && !metadata_is_trusted_regular_file(&lock_path, &metadata)
    {
        bail!(
            "cache publication lock is not a trusted regular file: {}",
            lock_path.display()
        );
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(&lock_path)
        .with_context(|| format!("opening cache publication lock {}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!("protecting cache publication lock {}", lock_path.display())
            })?;
    }
    let metadata = fs::symlink_metadata(&lock_path)
        .with_context(|| format!("reading cache publication lock {}", lock_path.display()))?;
    if !metadata_is_trusted_regular_file(&lock_path, &metadata) {
        bail!(
            "cache publication lock is not a trusted regular file: {}",
            lock_path.display()
        );
    }
    cache::revalidate(parent)
        .with_context(|| format!("revalidating cache lock parent {}", parent.display()))?;
    lock.lock()
        .with_context(|| format!("locking cache publication at {}", dest.display()))?;
    Ok(lock)
}

/// State observed at a final cache key while publication holds its lock.
enum ExistingCachePath {
    Missing,
    Complete,
    /// The incomplete object was atomically moved out of the canonical name.
    Moved(PathBuf),
}

/// Move stale state aside before replacing it. Recursive deletion in place is
/// unsafe on Windows: it can delete unlocked files in a live tree, then stop at
/// a loaded DLL and leave the canonical path half-deleted.
fn move_incomplete_cache_path_aside_locked<F>(
    path: &Path,
    is_complete: F,
) -> Result<ExistingCachePath>
where
    F: Fn(&Path) -> bool,
{
    if is_complete(path) {
        return Ok(ExistingCachePath::Complete);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingCachePath::Missing);
        }
        Err(error) => return Err(anyhow::Error::new(error)),
    };
    if !metadata_is_trusted_real_directory(path, &metadata)
        && !metadata_is_trusted_regular_file(path, &metadata)
    {
        bail!(
            "refusing to replace an untrusted incomplete cache path: {}",
            path.display()
        );
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("cache path has no parent: {}", path.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("cache path has no file name: {}", path.display()))?;
    let stale = parent.join(unpacked::set_aside_name(&name.to_string_lossy()));
    match fs::rename(path, &stale) {
        Ok(()) => Ok(ExistingCachePath::Moved(stale)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(ExistingCachePath::Missing)
        }
        Err(error) if cache_path_is_in_use(&error, path) => Err(cache_is_in_use(path)),
        Err(error) => Err(anyhow::Error::new(error))
            .with_context(|| format!("moving incomplete cache path aside from {}", path.display())),
    }
}

/// On Windows a file that is open in a tree prevents renaming it. The destination must
/// still exist: otherwise a concurrent actor already moved it, so it is not an
/// in-use diagnostic and normal publication handling may continue.
#[cfg(windows)]
fn cache_path_is_in_use(error: &std::io::Error, path: &Path) -> bool {
    path.exists() && matches!(error.raw_os_error(), Some(5 | 32))
}

#[cfg(not(windows))]
fn cache_path_is_in_use(_error: &std::io::Error, _path: &Path) -> bool {
    false
}

fn cache_is_in_use(path: &Path) -> anyhow::Error {
    anyhow!(
        "cannot repair cache at {} because it is in use by another process; close the running compiled application and retry",
        path.display()
    )
}

/// A moved old target can theoretically be a regular file from a corrupted
/// cache. Clean it by type without following redirects; publication itself only
/// moved objects that passed the trusted-object gate.
fn remove_moved_cache_path(path: &Path) {
    let remove = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(metadata) if metadata.file_type().is_file() => fs::remove_file(path),
        _ => return,
    };
    let _ = remove;
}

/// Remove what compiled programs no longer need, on every start. Doing it only when
/// something is unpacked would miss a program that has everything it needs.
fn clean_cache(base: &Path, manifest: &Manifest) {
    let code = compile_cache_dir(base, manifest);
    unpacked::renew(&code);
    unpacked::clean_compiled(
        base,
        &[
            app_cache_dir(base, manifest),
            node_cache_dir(base, manifest),
            code,
        ],
    );
}

/// Hold the directories in the cache that this program runs from. Its Node counts as
/// much as its own files, because `child_process.fork` starts that Node again.
fn hold_unpacked(base: &Path, node: &Path, app_dir: Option<&Path>) -> Vec<fs::File> {
    let node_dir = node
        .parent()
        .filter(|dir| dir.starts_with(base.join(unpacked::COMPILED_NODES)));
    [node_dir, app_dir]
        .into_iter()
        .flatten()
        .filter_map(unpacked::hold)
        .collect()
}

/// The zstd frames of the embedded Node, each a part of the file.
fn node_frames<'a>(view: &PayloadView<'a>) -> Result<Vec<&'a [u8]>> {
    if view.manifest.node_frames.is_empty() {
        return Ok(vec![view.node_blob]);
    }
    let mut rest = view.node_blob;
    let frames = view
        .manifest
        .node_frames
        .iter()
        .map(|&length| {
            let (frame, after) = rest.split_at_checked(usize::try_from(length).ok()?)?;
            rest = after;
            Some(frame)
        })
        .collect::<Option<Vec<_>>>();
    frames
        .filter(|_| rest.is_empty())
        .context("the payload's Node does not have the length it says")
}

/// Write what `frames` hold to the file `dest`, one after the other, unpacking several at
/// a time.
///
/// Each thread keeps one part in memory, so their number has a limit: a program in a small
/// container must not need more memory to unpack than to run. The parts are written in
/// their order, because Windows fills the space before a later one with zeros first, and
/// Linux lets only one thread at a time write to a file.
fn unpack_frames(frames: &[&[u8]], dest: &Path) -> Result<()> {
    const MAX_THREADS: usize = 4;

    let mut file =
        fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let memory_is_short = on_disk::memory_is_short();
    let next = AtomicUsize::new(0);
    // The file and whose part it waits for, or nobody's once one of them failed.
    let out = Mutex::new((&mut file, Some(0)));
    let written = Condvar::new();
    let work = || -> Result<()> {
        let mut decoder = zstd::bulk::Decompressor::new().context("creating the decompressor")?;
        let mut part = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(frame) = frames.get(index) else {
                return Ok(());
            };
            let unpacked = unpack_frame(&mut decoder, frame, &mut part);
            let mut out = written
                .wait_while(out.lock().unwrap(), |(_, turn)| {
                    turn.is_some_and(|turn| turn != index)
                })
                .unwrap();
            let (file, turn) = &mut *out;
            if turn.is_none() {
                return Ok(());
            }
            let result = unpacked.and_then(|()| {
                file.write_all(&part)
                    .and_then(|()| match memory_is_short {
                        true => file.sync_data(),
                        false => Ok(()),
                    })
                    .with_context(|| format!("writing {}", dest.display()))
            });
            *turn = result.is_ok().then_some(index + 1);
            written.notify_all();
            result?;
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
        .min(frames.len());
    std::thread::scope(|scope| {
        // Where the system allows no more threads, those there are do it all.
        let others: Vec<_> = (1..threads)
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let own = work();
        others
            .into_iter()
            .map(|other| other.join().unwrap())
            .fold(own, Result::and)
    })
}

/// Unpack `frame` into `part`, in place of what it held.
fn unpack_frame(
    decoder: &mut zstd::bulk::Decompressor<'_>,
    frame: &[u8],
    part: &mut Vec<u8>,
) -> Result<()> {
    let length = zstd::zstd_safe::get_frame_content_size(frame)
        .ok()
        .flatten()
        .context("a part of the payload does not say how long it is")?;
    part.clear();
    part.reserve(usize::try_from(length)?);
    decoder.decompress_to_buffer(frame, part)?;
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod +x {}", path.display()))
}
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

/// Make an extracted app file executable at 0o700 — the executable analogue of
/// the 0o600 every other app file gets, inside the 0o700 tree they share.
///
/// Deliberately NOT the 0o755 the embedded Node takes: an embedded helper is the
/// publisher's private application content, nothing outside the owning uid ever
/// needs to read or run it, and the extra `g+rx`/`o+rx` would be the one place
/// the app cache stops being owner-only.
#[cfg(unix)]
fn set_app_file_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod +x {}", path.display()))
}
/// Windows executability is an ACL and an extension, not a mode bit — the file
/// is already runnable by the user who extracted it.
#[cfg(not(unix))]
fn set_app_file_executable(_path: &Path) -> Result<()> {
    Ok(())
}

/// The Node executable's filename on this platform.
fn node_exe_name() -> &'static str {
    if cfg!(windows) { "node.exe" } else { "node" }
}

/// The Node executable inside a provisioned version dir. The two dist layouts
/// differ: the Windows zip puts `node.exe` at the root, the tarballs put
/// `bin/node`.
fn node_in_version_dir(version_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        version_dir.join("node.exe")
    } else {
        version_dir.join("bin").join("node")
    }
}

fn host_platform_token() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "win",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "arm" => "armv7l",
        "powerpc64" => "ppc64le",
        "s390x" => "s390x",
        "x86" => "x86",
        other => other,
    };
    if os == "linux" && is_musl() {
        format!("{os}-{arch}-musl")
    } else {
        format!("{os}-{arch}")
    }
}

fn archive_ext_for_os(os: &str) -> &'static str {
    if os == "windows" { "zip" } else { "tar.xz" }
}

fn host_archive_ext() -> &'static str {
    archive_ext_for_os(std::env::consts::OS)
}

/// Whether this launcher runs on musl — its OWN build-target libc, since the
/// per-triple launcher is built for and shipped to exactly one platform. NOT a
/// `/lib` scan: a `ld-musl-*` loader file merely existing (a glibc host with musl
/// cross-libs) is not this host running musl, and treating it as such made
/// `--smol` fetch a musl Node onto a glibc box. Mirrors nub-core's `detect_musl`.
fn is_musl() -> bool {
    cfg!(target_env = "musl")
}

// ---- store-node libc compatibility --------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ElfLibc {
    Glibc,
    Musl,
}

/// Whether a Node already in nub's version store may be reused for a payload
/// targeting `triple`, instead of decompressing the embedded one. The store is
/// keyed by version alone, so this is the guard that a musl and a glibc Node of
/// the SAME version — not interchangeable — are told apart.
///
/// Only Linux splits libc; a macOS/Windows store node of the right version is
/// format-compatible by construction (the store lives on the host the payload
/// targets), so those short-circuit to reuse. On Linux the candidate's libc is
/// read from its OWN ELF interpreter (`PT_INTERP`) — `ld-musl-*` ⇒ musl,
/// `ld-linux*` ⇒ glibc — which is definitional and needs no exec. A static Node
/// (no interpreter) runs against any libc, so it is accepted; anything unreadable
/// as an ELF is refused, degrading to the always-correct embedded-Node path.
fn store_node_matches_target(node: &Path, triple: &str) -> bool {
    if !triple.starts_with("linux") {
        return true;
    }
    let want_musl = triple.ends_with("-musl");
    match read_elf_interp_libc(node) {
        Some(Some(ElfLibc::Musl)) => want_musl,
        Some(Some(ElfLibc::Glibc)) => !want_musl,
        Some(None) => true, // valid ELF, no interpreter (static) → libc-agnostic
        None => false,      // unreadable / not a 64-bit LE ELF → don't risk reuse
    }
}

/// Read a candidate's `PT_INTERP` and classify its libc, over a BOUNDED prefix —
/// the interpreter string lives in the first LOAD segment, so a Node binary's
/// tens of MB are never slurped to answer this.
fn read_elf_interp_libc(path: &Path) -> Option<Option<ElfLibc>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut buf)
        .ok()?;
    classify_elf_interp(&buf)
}

/// The pure parser behind [`read_elf_interp_libc`], over an in-memory prefix — the
/// seam the tests drive with hand-built ELF headers. `None` = not a 64-bit LE ELF
/// (or an unrecognized interpreter); `Some(None)` = valid ELF, no interpreter
/// (statically linked); `Some(Some(libc))` = the dynamic linker's libc.
fn classify_elf_interp(buf: &[u8]) -> Option<Option<ElfLibc>> {
    // ELF ident: magic, EI_CLASS==2 (64-bit), EI_DATA==1 (LE). `nub compile` only
    // targets linux-{x64,arm64}, both 64-bit LE, so any other ELF in the store is
    // foreign — refuse rather than classify it.
    if buf.len() < 64 || &buf[0..4] != b"\x7fELF" || buf[4] != 2 || buf[5] != 1 {
        return None;
    }
    let rd_u16 =
        |o: usize| -> Option<u16> { Some(u16::from_le_bytes(buf.get(o..o + 2)?.try_into().ok()?)) };
    let rd_u32 =
        |o: usize| -> Option<u32> { Some(u32::from_le_bytes(buf.get(o..o + 4)?.try_into().ok()?)) };
    let rd_u64 =
        |o: usize| -> Option<u64> { Some(u64::from_le_bytes(buf.get(o..o + 8)?.try_into().ok()?)) };

    let e_phoff = rd_u64(0x20)? as usize;
    let e_phentsize = rd_u16(0x36)? as usize;
    let e_phnum = rd_u16(0x38)? as usize;
    const PT_INTERP: u32 = 3;
    for i in 0..e_phnum {
        let ph = e_phoff.checked_add(i.checked_mul(e_phentsize)?)?;
        if rd_u32(ph)? != PT_INTERP {
            continue;
        }
        let p_offset = rd_u64(ph + 8)? as usize;
        let p_filesz = rd_u64(ph + 32)? as usize;
        let end = p_offset.checked_add(p_filesz)?;
        let interp = buf.get(p_offset..end)?;
        let interp = interp.split(|&b| b == 0).next().unwrap_or(interp);
        let s = std::str::from_utf8(interp).ok()?;
        if s.contains("ld-musl") {
            return Some(Some(ElfLibc::Musl));
        }
        if s.contains("ld-linux") {
            return Some(Some(ElfLibc::Glibc));
        }
        return None; // unrecognized interpreter — refuse rather than guess
    }
    Some(None) // no PT_INTERP → statically linked
}

#[cfg(unix)]
fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}
#[cfg(not(unix))]
fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nub_core::compile::AppFile;
    use nub_core::rand_suffix;

    use super::*;

    /// The version-manager table lists every manager twice — its environment
    /// variable and its default location — and on an ordinary machine those are the
    /// same directory, so the whole tree was scanned and ranked twice.
    ///
    /// Hermetic on purpose: the real `version_manager_dirs` reads process-global
    /// environment and the home directory, so it cannot be driven from a test
    /// without env mutation. The deduplication is the part that can be wrong, and
    /// it is pure.
    #[test]
    fn a_manager_reached_by_env_and_by_default_path_is_scanned_once() {
        let at = |root: &str, inner: &'static str| NodeDir {
            root: PathBuf::from(root),
            inner,
            cache_owned: false,
        };
        let kept: Vec<(PathBuf, &str)> = dedupe_node_dirs(vec![
            at("/home/u/.nvm/versions/node", ""),
            // NVM_DIR carrying a trailing slash is the same directory: `Path`
            // compares by component, so no separate normalization is needed.
            at("/home/u/.nvm/versions/node/", ""),
            at("/home/u/.fnm/node-versions", "installation"),
            // Same root, different interior layout — a real distinction, so this
            // one survives and the key is not just the root.
            at("/home/u/.fnm/node-versions", ""),
            at("/home/u/.nvm/versions/node", ""),
        ])
        .into_iter()
        .map(|d| (d.root, d.inner))
        .collect();

        assert_eq!(
            kept,
            vec![
                (PathBuf::from("/home/u/.nvm/versions/node"), ""),
                (PathBuf::from("/home/u/.fnm/node-versions"), "installation"),
                (PathBuf::from("/home/u/.fnm/node-versions"), ""),
            ],
            "a repeated root must be dropped, the first occurrence must win so the \
             table's precedence survives, and a shared root with a different interior \
             must be kept"
        );
    }

    #[test]
    fn compile_bootstrap_require_precedes_injected_flags_and_entry() {
        let app_dir = Path::new("/absolute/cache/compile-app/key");
        let entry = app_dir.join("main.js");
        let mut cmd = Command::new("node");
        let bootstrap = app_dir.join(compile::COMPILE_BOOTSTRAP_NAME);
        cmd.arg(compiled_bootstrap_require_arg(&bootstrap));
        cmd.arg("--import=runtime/preload.mjs");
        cmd.arg(&entry);

        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_os_string()).collect();
        let mut expected_preload = std::ffi::OsString::from("--require=");
        expected_preload.push(&bootstrap);
        assert_eq!(
            args,
            vec![
                expected_preload,
                std::ffi::OsString::from("--import=runtime/preload.mjs"),
                entry.into_os_string(),
            ]
        );
    }

    /// A standalone-preamble payload passes the bootstrap through the environment
    /// and puts NOTHING on Node's argv for it; a legacy manifest (the field absent,
    /// so `false`) keeps the preload exactly where it was.
    #[test]
    fn a_standalone_preamble_payload_gets_the_bootstrap_path_not_a_preload() {
        let bootstrap =
            Path::new("/absolute/cache/compile-app/key").join(compile::COMPILE_BOOTSTRAP_NAME);
        let mut manifest = test_manifest();
        manifest.standalone_preamble = true;
        let mut cmd = Command::new("node");
        configure_compiled_bootstrap(&mut cmd, &manifest, &bootstrap);
        assert_eq!(cmd.get_args().count(), 0);
        let handed: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
            .collect();
        assert_eq!(
            handed,
            vec![(
                std::ffi::OsString::from(COMPILED_BOOTSTRAP_ENV),
                Some(bootstrap.clone().into_os_string())
            )]
        );

        let mut legacy = Command::new("node");
        configure_compiled_bootstrap(&mut legacy, &test_manifest(), &bootstrap);
        assert_eq!(legacy.get_envs().count(), 0);
        assert_eq!(
            legacy.get_args().collect::<Vec<_>>(),
            vec![compiled_bootstrap_require_arg(&bootstrap).as_os_str()]
        );
    }

    /// `cache::resolve` canonicalizes, so on Windows every cache path arrives in
    /// the verbatim `\\?\` spelling — and Node cannot resolve a module through
    /// one: its CJS loader's `fs.realpathSync` dies `EISDIR: … lstat 'C:'`. That
    /// killed the launcher's own `--require` preload, so no compiled artifact ran
    /// on Windows at all. Neither Node argument may carry the prefix.
    #[test]
    fn a_verbatim_cache_path_never_reaches_node() {
        let app_dir = r"\\?\C:\Users\r\AppData\Local\nub\compile-app\key";
        let plain = &app_dir[r"\\?\".len()..];

        let entry = node_argument(Path::new(&format!(r"{app_dir}\app.mjs")), true);
        assert_eq!(entry, PathBuf::from(format!(r"{plain}\app.mjs")));

        let bootstrap = node_argument(Path::new(&format!(r"{app_dir}\boot.cjs")), true);
        let mut expected = std::ffi::OsString::from("--require=");
        expected.push(format!(r"{plain}\boot.cjs"));
        assert_eq!(compiled_bootstrap_require_arg(&bootstrap), expected);

        // A network cache root keeps its UNC spelling rather than losing two
        // leading separators, and off Windows nothing is a prefix at all.
        assert_eq!(
            node_argument(Path::new(r"\\?\UNC\srv\share\app.mjs"), true),
            PathBuf::from(r"\\srv\share\app.mjs")
        );
        assert_eq!(
            node_argument(Path::new(r"\\?\C:\a\app.mjs"), false),
            PathBuf::from(r"\\?\C:\a\app.mjs")
        );
    }

    #[test]
    fn compiled_exec_path_overwrites_an_inherited_spoof() {
        let launcher_path = Path::new("/outer/compiled-app");
        let mut cmd = Command::new("node");
        cmd.env(COMPILED_EXEC_PATH_ENV, "/inherited/spoof");

        configure_compiled_process_identity(&mut cmd, launcher_path);

        let configured = cmd
            .get_envs()
            .find_map(|(key, value)| {
                (key == std::ffi::OsStr::new(COMPILED_EXEC_PATH_ENV))
                    .then(|| value.map(PathBuf::from))
                    .flatten()
            })
            .expect("compiled executable path must be set on the Node command");
        assert_eq!(configured, launcher_path);
    }

    /// The old single-call semantics, for tests: take the trusted answer, else
    /// probe the ranked candidates in order. `best_node_in` was split so the real
    /// caller can rank across every version manager BEFORE spending a process on
    /// any one of them; these tests are about which node a directory yields, not
    /// about that ordering, so they go through this.
    fn best_node_in_probed(
        dir: &NodeDir,
        target: &NodeVersion,
        exact_target: bool,
        triple: &str,
    ) -> Option<(PathBuf, NodeVersion)> {
        let target = SmolTarget::legacy(target.clone(), exact_target);
        best_node_in_policy_probed(dir, &target, triple)
    }

    fn best_node_in_policy_probed(
        dir: &NodeDir,
        target: &SmolTarget,
        triple: &str,
    ) -> Option<(PathBuf, NodeVersion)> {
        let (owned, candidates) = best_node_in(dir, target, triple);
        owned.or_else(|| {
            candidates.into_iter().find_map(|(path, _)| {
                let (actual, _) = probe_node_version(&cache::ProbeStore::resolve(), &path)?;
                smol_candidate_matches(&actual, target).then_some((path, actual))
            })
        })
    }

    fn fresh_cache_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nub-launcher-cache-{name}-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        create_staging_dir(&dir).unwrap();
        // `cache::resolve` canonicalizes production cache roots before they are
        // revalidated. Mirror that here so macOS's stable `/var` redirect is not
        // mistaken for an attacker-introduced post-resolution symlink.
        fs::canonicalize(dir).unwrap()
    }

    /// Stage a fixture file the way the extraction path stages a real one — mode
    /// pinned, never taken from the ambient umask.
    ///
    /// `cache_metadata_is_trusted` refuses a file other users can write, and a
    /// bare `fs::write` yields 0o664 under a umask of 002 against the 0o644 a 022
    /// umask gives. A fixture written the bare way therefore passes on one machine
    /// and fails on another for a reason that has nothing to do with what it tests.
    /// Production never has the problem: it writes through `create_private_file`,
    /// which pins 0o600 at open time and again afterwards.
    #[cfg(unix)]
    fn write_staged_fixture(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    fn test_manifest() -> Manifest {
        use sha2::{Digest, Sha256};
        Manifest {
            shape: Shape::Embed,
            entry: "main.js".to_string(),
            node_version: "22.15.0".to_string(),
            provision_version: String::new(),
            smol_exact_target: false,
            smol_version_range: String::new(),
            requires_augmentation: false,
            triple: "darwin-arm64".to_string(),
            node_sha256: format!("{:x}", Sha256::digest(b"node")),
            node_blake3: String::new(),
            node_size: b"node".len() as u64,
            node_frames: Vec::new(),
            node_icu: String::new(),
            node_brings_libatomic: false,
            unpacks_for_node: false,
            app_compressed: false,
            app_sha256: "app-cache-key".to_string(),
            app_dirs: Vec::new(),
            minify: false,
            install_message: None,
            node_flags: Vec::new(),
            sealed_module_graph: false,
            hide_console: false,
            inline_app: false,
            standalone_preamble: false,
        }
    }

    fn test_view() -> PayloadView<'static> {
        PayloadView {
            manifest: test_manifest(),
            app_files: vec![
                AppFile::plain("main.js", &b"app"[..]),
                AppFile::plain(compile::COMPILE_BOOTSTRAP_NAME, &b"bootstrap"[..]),
                AppFile::plain("nested/data.json", &br#"{"ok":true}"#[..]),
            ],
            node_blob: &[],
            node_license_blob: &[],
        }
    }

    fn materialize_test_node(view: &PayloadView<'_>, base: &Path) -> PathBuf {
        let dir = node_cache_dir(base, &view.manifest);
        create_staging_subdirs(base, &dir).unwrap();
        let node = dir.join(node_exe_name());
        write_file(&node, b"node").unwrap();
        set_executable(&node).unwrap();
        seal_cache_dir(&dir).unwrap();
        dir
    }

    fn materialize_test_app(view: &PayloadView<'_>, base: &Path) -> PathBuf {
        let dir = app_cache_dir(base, &view.manifest);
        create_staging_subdirs(base, &dir).unwrap();
        for file in &view.app_files {
            let path = dir.join(&file.name);
            create_staging_subdirs(&dir, path.parent().unwrap()).unwrap();
            write_file(&path, file.bytes).unwrap();
            if file.executable {
                set_app_file_executable(&path).unwrap();
            }
        }
        seal_cache_dir(&dir).unwrap();
        dir
    }

    fn marked_test_artifact_is_ready(cache_dir: &Path, artifact: &Path) -> bool {
        completion_marker_is_ready(cache_dir)
            && fs::symlink_metadata(artifact).is_ok_and(|metadata| metadata.file_type().is_file())
    }

    #[cfg(unix)]
    fn downloader_script(dir: &Path, name: &str, exit_code: u8) -> PathBuf {
        let path = dir.join(name);
        nub_core::test_support::write_executable(&path, &format!("#!/bin/sh\nexit {exit_code}\n"));
        path
    }

    #[cfg(unix)]
    #[test]
    fn download_falls_back_to_wget_after_curl_fails() {
        let dir = fresh_cache_dir("download-curl-fallback");
        let curl = downloader_script(&dir, "curl", 19);
        let wget = downloader_script(&dir, "wget", 0);
        let result = download_via_commands(
            "file:///nub-launcher-test/node.tar.xz",
            &dir.join("node.tar.xz"),
            &FirstRun::new(None),
            Some(&curl),
            Some(&wget),
        );

        assert!(result.is_ok(), "wget must run after curl fails: {result:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn download_reports_curl_and_wget_failures() {
        let dir = fresh_cache_dir("download-both-fail");
        let curl = downloader_script(&dir, "curl", 19);
        let wget = downloader_script(&dir, "wget", 23);
        let error = download_via_commands(
            "file:///nub-launcher-test/node.tar.xz",
            &dir.join("node.tar.xz"),
            &FirstRun::new(None),
            Some(&curl),
            Some(&wget),
        )
        .unwrap_err();
        let message = format!("{error:#}");

        assert!(
            message.contains("curl failed to download"),
            "got: {message}"
        );
        assert!(
            message.contains("wget failed to download"),
            "got: {message}"
        );
        assert!(
            message.find("curl failed").unwrap() < message.find("wget failed").unwrap(),
            "failure order must be deterministic: {message}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn downloader_discovery_skips_non_executable_curl() {
        use std::os::unix::fs::PermissionsExt;

        let dir = fresh_cache_dir("non-executable-curl");
        let curl = downloader_script(&dir, "curl", 0);
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o600)).unwrap();
        let path = std::env::join_paths([dir.as_path()]).unwrap();

        assert!(which_in_path(Some(path.as_os_str()), "curl").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn staging_helpers_pin_private_unix_modes() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_cache_dir("private-staging-modes");
        let stage = base.join("stage");
        let nested = stage.join("nested").join("deeper");
        let existing = stage.join("existing");
        let payload = nested.join("app.js");
        create_staging_dir(&stage).unwrap();
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o777)).unwrap();
        create_staging_subdirs(&stage, &existing).unwrap();
        create_staging_subdirs(&stage, &nested).unwrap();
        write_file(&payload, b"app").unwrap();
        seal_cache_dir(&stage).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&stage), 0o700);
        assert_eq!(mode(&existing), 0o700);
        assert_eq!(mode(&stage.join("nested")), 0o700);
        assert_eq!(mode(&nested), 0o700);
        assert_eq!(mode(&payload), 0o600);
        assert_eq!(mode(&stage.join(CACHE_COMPLETE_MARKER)), 0o600);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn smol_with_a_proven_external_node_uses_a_data_only_cache() {
        assert_eq!(
            cache_use_for(&Shape::Embed, false, false),
            cache::CacheUse::Executable,
            "embedded Node always executes from the cache"
        );
        assert_eq!(
            cache_use_for(&Shape::Smol, false, false),
            cache::CacheUse::Executable,
            "smol provisioning still executes its cached Node"
        );
        assert_eq!(
            cache_use_for(&Shape::Smol, true, false),
            cache::CacheUse::DataOnly,
            "a proved version-manager/PATH Node leaves the cache as app data only"
        );
        assert_eq!(
            cache_use_for(&Shape::Smol, true, true),
            cache::CacheUse::Executable,
            "a payload carrying a spawnable binary makes the cache an execution \
             surface, so a noexec volume must be refused at selection"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_in_use_rename_is_classified_only_while_destination_remains() {
        let base = fresh_cache_dir("windows-in-use-cache");
        let dest = base.join("dest");
        create_staging_dir(&dest).unwrap();
        assert!(cache_path_is_in_use(
            &std::io::Error::from_raw_os_error(32),
            &dest
        ));
        assert!(cache_path_is_in_use(
            &std::io::Error::from_raw_os_error(5),
            &dest
        ));
        fs::remove_dir(&dest).unwrap();
        assert!(!cache_path_is_in_use(
            &std::io::Error::from_raw_os_error(32),
            &dest
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn unix_cache_permission_denial_keeps_the_noexec_remedy() {
        let base = Path::new("/tmp/nub-cache");
        let error = node_spawn_error(
            &base.join("compile-node/node"),
            Some(base),
            std::io::Error::from_raw_os_error(libc::EACCES),
        );
        assert!(format!("{error:#}").contains("mounted noexec"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_cache_permission_denial_preserves_the_spawn_error() {
        let base = Path::new(r"C:\nub-cache");
        let error = node_spawn_error(
            &base.join("compile-node").join("node.exe"),
            Some(base),
            std::io::Error::from_raw_os_error(5),
        );
        let message = format!("{error:#}");
        assert!(message.contains("spawning Node"), "got: {message}");
        assert!(!message.contains("noexec"), "got: {message}");
    }

    #[test]
    fn compiled_webstorage_policy_reads_the_flags_of_the_build_and_node_options() {
        let version = NodeVersion::new(22, 15, 0);
        assert_eq!(
            compile_webstorage_policy(&version, &[], None, None),
            (true, true)
        );
        assert_eq!(
            compile_webstorage_policy(&version, &[], Some("--localstorage-file=/tmp/store"), None),
            (true, false),
            "the launcher injects sessionStorage support but preserves a real user store"
        );
        let built_with = |flag: &str| [flag.to_string()];
        assert_eq!(
            compile_webstorage_policy(
                &version,
                &built_with("--localstorage-file=store"),
                None,
                None
            ),
            (true, false)
        );
        assert_eq!(
            compile_webstorage_policy(
                &version,
                &built_with("--no-experimental-webstorage"),
                None,
                None
            ),
            (false, false)
        );
        assert_eq!(
            compile_webstorage_policy(&version, &[], Some("--no-experimental-webstorage"), None),
            (false, false)
        );
        assert_eq!(
            compile_webstorage_policy(&NodeVersion::new(25, 0, 0), &[], None, None),
            (false, false)
        );
    }

    #[test]
    fn compiled_webstorage_policy_respects_discovered_flag_probe() {
        let version = NodeVersion::new(22, 15, 0);
        let absent = std::collections::BTreeSet::from(["--enable-source-maps".to_string()]);
        assert_eq!(
            compile_webstorage_policy(&version, &[], None, Some(&absent)),
            (false, false),
            "a discovered Node that rejects the flag must not receive it"
        );

        let present = std::collections::BTreeSet::from([
            "--enable-source-maps".to_string(),
            "--experimental-webstorage".to_string(),
        ]);
        assert_eq!(
            compile_webstorage_policy(&version, &[], None, Some(&present)),
            (true, true)
        );
    }

    #[test]
    fn internal_modes_require_the_launcher_control_channel() {
        let probe = ["compiled-app"].map(OsString::from);
        let two_args = ["compiled-app", "123", "3"].map(OsString::from);
        let app_args = ["compiled-app", "__probe"].map(OsString::from);
        let no_args = ["compiled-app"].map(OsString::from);

        assert_eq!(internal_mode(&probe, None), None);
        assert_eq!(internal_mode(&two_args, None), None);
        assert_eq!(internal_mode(&app_args, Some("probe")), None);
        assert_eq!(
            internal_mode(&probe, Some("probe")),
            Some(InternalMode::Probe)
        );
        assert_eq!(internal_mode(&two_args, Some("probe")), None);

        assert_eq!(
            internal_mode(&no_args, Some("licenses")),
            Some(InternalMode::Licenses)
        );
        assert_eq!(internal_mode(&no_args, None), None);
        assert_eq!(internal_mode(&app_args, Some("licenses")), None);
    }

    /// `--licenses` is an ordinary application argument. The compiled launcher
    /// reserves no argument spelling at any count, so a publisher whose CLI
    /// already defines `--licenses` keeps it; the release gate reaches the
    /// embedded notice through the private control channel instead.
    #[test]
    fn licenses_is_never_reserved_as_an_application_argument() {
        let sole = ["compiled-app", "--licenses"].map(OsString::from);
        let with_more = ["compiled-app", "--licenses", "extra"].map(OsString::from);

        for argv in [&sole[..], &with_more] {
            for channel in [None, Some("licenses"), Some("probe")] {
                assert_eq!(
                    internal_mode(argv, channel),
                    None,
                    "argv {argv:?} on channel {channel:?} must reach the application"
                );
            }
        }
    }

    #[test]
    fn embedded_node_requires_its_marker_and_manifest_metadata() {
        let base = fresh_cache_dir("node-integrity");
        let view = test_view();
        let dir = node_cache_dir(&base, &view.manifest);
        create_staging_subdirs(&base, &dir).unwrap();
        let node = dir.join(node_exe_name());
        write_file(&node, b"node").unwrap();
        set_executable(&node).unwrap();
        assert!(
            !embedded_node_cache_is_ready(&view.manifest, &dir),
            "a matching binary without the completion marker is not published"
        );
        seal_cache_dir(&dir).unwrap();
        assert!(embedded_node_cache_is_ready(&view.manifest, &dir));

        fs::write(&node, b"attacker-controlled native code").unwrap();
        set_executable(&node).unwrap();
        assert!(
            !embedded_node_cache_is_ready(&view.manifest, &dir),
            "a marked binary whose expected metadata changed must never execute"
        );

        fs::write(&node, b"node").unwrap();
        set_executable(&node).unwrap();
        write_file(&dir.join("unexpected"), b"resolution input").unwrap();
        assert!(
            !embedded_node_cache_is_ready(&view.manifest, &dir),
            "the embedded-Node tree is exact, not merely marker plus executable"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn completed_exact_node_and_app_make_a_warm_cache() {
        let base = fresh_cache_dir("warm-exact");
        let view = test_view();
        assert!(
            verify_warm_cache(&view, &base).is_none(),
            "absent artifacts are cold"
        );
        materialize_test_node(&view, &base);
        materialize_test_app(&view, &base);
        assert!(
            verify_warm_cache(&view, &base).is_some(),
            "byte-exact completed artifacts are accepted without a write probe"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn app_publication_rejects_changed_marker_files_and_resolution_inputs() {
        let base = fresh_cache_dir("app-integrity");
        let view = test_view();
        let app_dir = materialize_test_app(&view, &base);
        let entry = app_dir.join(&view.manifest.entry);
        let marker = app_dir.join(CACHE_COMPLETE_MARKER);
        assert!(app_cache_matches_payload(&view, &app_dir));

        fs::write(&entry, b"attacker-controlled JavaScript").unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "an entry that no longer has its extracted length is not cache state"
        );
        fs::write(&entry, b"app").unwrap();

        // Publication validates every staged file, not only the entry.
        let nested = app_dir.join("nested/data.json");
        fs::write(&nested, b"").unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "every payload file is length-checked, not only the executable entry"
        );
        fs::write(&nested, br#"{"ok":true}"#).unwrap();

        fs::write(&marker, b"attacker marker").unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "the completion marker has one valid representation: an empty regular file"
        );
        fs::write(&marker, b"").unwrap();

        fs::remove_file(&nested).unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "every payload file must still exist under its exact name"
        );
        write_file(&nested, br#"{"ok":true}"#).unwrap();

        write_file(&app_dir.join("package.json"), br#"{"type":"commonjs"}"#).unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "an unexpected package.json can change Node module interpretation"
        );
        fs::remove_file(app_dir.join("package.json")).unwrap();

        create_staging_subdirs(&app_dir, &app_dir.join("node_modules")).unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "even an empty unexpected directory makes the extracted tree stale"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// Pins the prefix probe directly rather than through the tree walk, because
    /// the walk cannot test it: `read_dir` order decides how much of the map is
    /// still populated when a given directory is reached, so a stray directory
    /// that happens to be visited last is rejected by an already-empty map no
    /// matter what the probe does. Driving the probe itself is what makes each
    /// case below deterministic.
    #[test]
    fn the_expected_under_probe_holds_only_for_directories_carrying_payload_files() {
        let mut expected = std::collections::BTreeMap::new();
        for name in ["main.js", "nested/data.json", "nested/deep/more.json"] {
            expected.insert(PathBuf::from(name), (Extracted::Size(3), false));
        }

        assert!(any_expected_under(&expected, Path::new("nested")));
        assert!(any_expected_under(&expected, Path::new("nested/deep")));
        // Sorts before every key, so the probe lands on a key that does not
        // extend it.
        assert!(!any_expected_under(&expected, Path::new("alpha")));
        // Sorts after every key, so the probe lands on nothing at all.
        assert!(!any_expected_under(&expected, Path::new("zeta")));
        // Lands on "nested/data.json", which starts with "neste" as a STRING
        // and not as a path. Component-wise `starts_with` is what keeps a
        // directory name that merely shares a prefix out of the tree.
        assert!(!any_expected_under(&expected, Path::new("neste")));
    }

    /// A warm launch must not read the payload's file BODIES. Doing so cost a zstd
    /// decode of the whole app region on every start — 0.2 ms on hello world,
    /// 45 ms on the same program with a 20 MB `--include` — because the cost
    /// tracked the bundle's size rather than its file count.
    ///
    /// Pinned by handing the check a payload whose compressed bodies no decoder
    /// will accept. The extracted tree is correct, so a warm launch decided from
    /// recorded lengths accepts it and one that materializes the payload cannot.
    #[test]
    fn a_warm_app_cache_is_accepted_without_decompressing_the_payload() {
        let base = fresh_cache_dir("app-no-decompress");
        let mut view = test_view();
        let app_dir = materialize_test_app(&view, &base);

        view.manifest.app_compressed = true;
        for file in &mut view.app_files {
            // `plain_size` still describes what is on disk; only the body it would
            // have had to decompress to get there is now garbage.
            file.bytes = &b"not a zstd frame"[..];
        }
        assert!(
            app_cache_is_ready(&view, &app_dir),
            "warm readiness must not read or decompress the payload's file bodies"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn executable_caches_reject_symlinks_at_expected_files() {
        let base = fresh_cache_dir("cache-symlinks");
        let view = test_view();
        let app_dir = materialize_test_app(&view, &base);
        let entry = app_dir.join(&view.manifest.entry);
        let attacker = base.join("attacker.mjs");
        fs::write(&attacker, b"attacker-controlled JavaScript").unwrap();
        fs::remove_file(&entry).unwrap();
        std::os::unix::fs::symlink(&attacker, &entry).unwrap();

        assert!(
            !app_cache_is_ready(&view, &app_dir),
            "matching names reached through symlinks are not payload files"
        );

        let node_dir = materialize_test_node(&view, &base);
        let node = node_dir.join(node_exe_name());
        fs::remove_file(&node).unwrap();
        std::os::unix::fs::symlink(&attacker, &node).unwrap();
        assert!(
            !embedded_node_cache_is_ready(&view.manifest, &node_dir),
            "a symlink cannot satisfy the embedded Node cache gate"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn executable_caches_reject_other_principal_write_access() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_cache_dir("cache-write-access");
        let view = test_view();
        let app_dir = materialize_test_app(&view, &base);
        let nested = app_dir.join("nested");
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o757)).unwrap();
        assert!(
            !app_cache_matches_payload(&view, &app_dir),
            "a writable payload directory permits another principal to replace files"
        );
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o755)).unwrap();

        let node_dir = materialize_test_node(&view, &base);
        let node = node_dir.join(node_exe_name());
        fs::set_permissions(&node, fs::Permissions::from_mode(0o757)).unwrap();
        assert!(
            !embedded_node_cache_is_ready(&view.manifest, &node_dir),
            "a writable native executable remains mutable after its hash check"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// Accepting a base that the checks after it refuse would end the program, where
    /// refusing it only moves on to the next candidate.
    #[cfg(unix)]
    #[test]
    fn a_program_unpacks_into_every_base_the_directory_check_accepts() {
        use std::os::unix::fs::PermissionsExt;

        let node_blob = zstd::bulk::compress(b"node", 1).unwrap();
        for mode in [0o700, 0o755, 0o775] {
            let base = fresh_cache_dir("accepted-base");
            fs::set_permissions(&base, fs::Permissions::from_mode(mode)).unwrap();
            if cache::revalidate(&base).is_ok() {
                let view = PayloadView {
                    node_blob: &node_blob,
                    ..test_view()
                };
                acquire_embedded_node(&view, &base, &FirstRun::new(None))
                    .unwrap_or_else(|error| panic!("{mode:o}: {error:#}"));
            } else {
                assert_eq!(mode, 0o775);
            }
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn warm_app_readiness_requires_a_marker_and_safe_regular_launch_files() {
        let base = fresh_cache_dir("app-warm-readiness");
        let mut view = test_view();
        let app_dir = materialize_test_app(&view, &base);
        let marker = app_dir.join(CACHE_COMPLETE_MARKER);
        assert!(app_cache_is_ready(&view, &app_dir));

        fs::write(&marker, b"incomplete").unwrap();
        assert!(!app_cache_is_ready(&view, &app_dir));
        fs::remove_file(&marker).unwrap();
        assert!(!app_cache_is_ready(&view, &app_dir));
        fs::create_dir(&marker).unwrap();
        assert!(!app_cache_is_ready(&view, &app_dir));
        fs::remove_dir(&marker).unwrap();
        write_file(&marker, b"").unwrap();

        for name in [
            view.manifest.entry.as_str(),
            compile::COMPILE_BOOTSTRAP_NAME,
        ] {
            let path = app_dir.join(name);
            fs::remove_file(&path).unwrap();
            assert!(!app_cache_is_ready(&view, &app_dir), "{name}");
            assert_eq!(ensure_app(&view, &base).unwrap(), app_dir);
            assert!(app_cache_matches_payload(&view, &app_dir));
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            assert!(!app_cache_is_ready(&view, &app_dir), "{name}");
            assert_eq!(ensure_app(&view, &base).unwrap(), app_dir);
            assert!(app_cache_matches_payload(&view, &app_dir));
        }

        for name in ["../outside.js", "/outside.js", CACHE_COMPLETE_MARKER] {
            view.manifest.entry = name.to_string();
            assert!(!app_cache_is_ready(&view, &app_dir), "{name}");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn warm_app_readiness_rejects_writable_roots_and_launch_file_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = fresh_cache_dir("app-warm-trust");
        let view = test_view();
        let app_dir = materialize_test_app(&view, &base);
        for path in [
            app_dir.clone(),
            app_dir.parent().unwrap().to_path_buf(),
            app_dir.join(CACHE_COMPLETE_MARKER),
            app_dir.join(&view.manifest.entry),
            app_dir.join(compile::COMPILE_BOOTSTRAP_NAME),
        ] {
            let permissions = fs::metadata(&path).unwrap().permissions();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(!app_cache_is_ready(&view, &app_dir), "{path:?}");
            fs::set_permissions(&path, permissions).unwrap();
            assert!(app_cache_is_ready(&view, &app_dir));
        }
        for name in [
            CACHE_COMPLETE_MARKER,
            &view.manifest.entry,
            compile::COMPILE_BOOTSTRAP_NAME,
        ] {
            let path = app_dir.join(name);
            let moved = base.join("moved");
            fs::rename(&path, &moved).unwrap();
            symlink(&moved, &path).unwrap();
            assert!(!app_cache_is_ready(&view, &app_dir), "{name}");
            fs::remove_file(&path).unwrap();
            fs::rename(&moved, &path).unwrap();
        }

        // Nothing is written through a link that is in the way.
        let (nested, elsewhere) = (app_dir.join("nested"), base.join("elsewhere"));
        fs::rename(&nested, &elsewhere).unwrap();
        fs::remove_file(elsewhere.join("data.json")).unwrap();
        symlink(&elsewhere, &nested).unwrap();
        ensure_app(&view, &base).unwrap();
        assert!(!elsewhere.join("data.json").exists());
        assert!(app_cache_matches_payload(&view, &app_dir));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn an_app_that_misses_a_file_is_never_published() {
        let base = fresh_cache_dir("app-incomplete-stage");
        let view = test_view();
        let staged = base.join("staged");
        let dest = app_cache_dir(&base, &view.manifest);
        create_staging_dir(&staged).unwrap();
        write_file(&staged.join(&view.manifest.entry), b"app").unwrap();
        write_file(&staged.join(compile::COMPILE_BOOTSTRAP_NAME), b"bootstrap").unwrap();

        // The entry exists, but nested/data.json doesn't.
        let error = publish_cache_dir(&staged, &dest, Flush::Noted, |dir| {
            app_cache_is_ready(&view, dir)
        })
        .unwrap_err();
        assert!(error.to_string().contains("staged cache failed integrity"));
        assert!(!dest.exists(), "an incomplete tree must never be published");
        assert!(!staged.exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// What its program writes to its own folder has no other copy, so nothing but the
    /// damaged file is written again.
    #[test]
    fn a_damaged_file_is_unpacked_again_and_what_the_program_wrote_stays() {
        let base = fresh_cache_dir("app-repair");
        let view = test_view();
        let app_dir = ensure_app(&view, &base).unwrap();
        let (data, log) = (app_dir.join("nested/data.json"), app_dir.join("log.txt"));
        fs::write(&data, b"").unwrap();
        fs::write(&log, b"started").unwrap();

        for (name, damaged) in [
            ("main.js", Some("")),
            ("main.js", Some("longer than it was")),
            (compile::COMPILE_BOOTSTRAP_NAME, Some("boot")),
            (compile::COMPILE_BOOTSTRAP_NAME, None),
        ] {
            let path = app_dir.join(name);
            let whole = fs::read(&path).unwrap();
            match damaged {
                Some(content) => fs::write(&path, content).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
            assert!(!app_cache_is_ready(&view, &app_dir), "{name}: {damaged:?}");
            assert_eq!(ensure_app(&view, &base).unwrap(), app_dir);
            assert_eq!(fs::read(&path).unwrap(), whole, "{name}: {damaged:?}");
            assert_eq!(fs::read(&data).unwrap(), b"", "it is the program's own");
            assert!(log.exists());
        }

        fs::remove_dir_all(app_dir.join("nested")).unwrap();
        ensure_app(&view, &base).unwrap();
        assert_eq!(fs::read(&data).unwrap(), br#"{"ok":true}"#);
        assert!(log.exists());
        assert!(app_cache_is_ready(&view, &app_dir));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_node_in_parts_is_put_together_in_order() {
        let base = fresh_cache_dir("node-parts");
        let dest = base.join("node");
        // Each an eighth of the one before, so that later ones are ready first.
        let parts: Vec<Vec<u8>> = (0..8u8).map(|n| vec![n; (32 << 20) >> (n * 3)]).collect();
        let frames: Vec<Vec<u8>> = parts
            .iter()
            .map(|part| zstd::bulk::compress(part, 1).unwrap())
            .collect();
        let blob = frames.concat();
        let mut view = PayloadView {
            node_blob: &blob,
            ..test_view()
        };
        view.manifest.node_frames = frames.iter().map(|frame| frame.len() as u64).collect();
        unpack_frames(&node_frames(&view).unwrap(), &dest).unwrap();
        assert!(fs::read(&dest).unwrap() == parts.concat());

        let mut damaged = node_frames(&view).unwrap();
        damaged[5] = b"not a frame";
        assert!(unpack_frames(&damaged, &dest).is_err());
        view.manifest.node_frames.pop();
        assert!(node_frames(&view).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    /// No start waits for the disk, so the first one after a restart reads everything once.
    #[test]
    fn a_restart_has_what_was_unpacked_read_once() {
        let base = fresh_cache_dir("restart");
        let node_blob = zstd::bulk::compress(b"node", 1).unwrap();
        let mut view = PayloadView {
            node_blob: &node_blob,
            ..test_view()
        };
        view.manifest.node_version = "99.99.99".to_string();
        view.manifest.node_blake3 = blake3::hash(b"node").to_hex().to_string();
        let app = app_cache_dir(&base, &view.manifest);
        let node = node_cache_dir(&base, &view.manifest);
        let unpack = || {
            acquire_embedded_node(&view, &base, &FirstRun::new(None)).unwrap();
            ensure_app(&view, &base).unwrap();
        };
        let (data, log) = (app.join("nested/data.json"), app.join("log.txt"));
        let assert_whole = |label: &Path| {
            assert_eq!(fs::read(app.join("main.js")).unwrap(), b"app", "{label:?}");
            let node = fs::read(node.join(node_exe_name())).unwrap();
            assert_eq!(node, b"node", "{label:?}");
            // What the program wrote is not compared with what was unpacked.
            assert_eq!(fs::read(&data).unwrap(), b"[]", "{label:?}");
            assert!(log.exists(), "{label:?}");
        };
        let restart = || {
            for dir in [&app, &node] {
                let _ = fs::remove_dir_all(dir);
            }
            unpack();
            // The clock that dates files stands still for some milliseconds.
            std::thread::sleep(Duration::from_millis(20));
            fs::write(&data, b"[]").unwrap();
            fs::write(&log, b"started").unwrap();
            assert!(verify_warm_cache(&view, &base).is_some());
            for dir in [&app, &node] {
                on_disk::restart(dir);
            }
        };

        for damaged in [app.join("main.js"), node.join(node_exe_name())] {
            restart();
            let length = fs::metadata(&damaged).unwrap().len() as usize;
            fs::write(&damaged, vec![0; length]).unwrap();
            assert!(verify_warm_cache(&view, &base).is_none(), "{damaged:?}");
            unpack();
            assert_whole(&damaged);
        }

        restart();
        assert!(verify_warm_cache(&view, &base).is_some());
        assert_whole(&app);
        for dir in [&app, &node] {
            assert!(on_disk::unpacked_at(dir).is_none(), "it is on the disk now");
        }

        // One that nobody wrote to since is.
        restart();
        let note = unpacked::note_path(&app);
        let note = fs::File::options().write(true).open(note).unwrap();
        note.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        unpack();
        assert_eq!(fs::read(&data).unwrap(), br#"{"ok":true}"#);
        assert!(log.exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// An image is built on one computer and started on others, often without a writable
    /// disk. Its files were copied, so there is nothing to look for in them.
    #[cfg(unix)]
    #[test]
    fn a_copied_cache_is_not_read_again_and_a_read_only_one_still_starts() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_cache_dir("copied");
        let view = test_view();
        let app = ensure_app(&view, &base).unwrap();
        let parent = app.parent().unwrap();
        let note = unpacked::note_path(&app);

        on_disk::restart(&app);
        assert!(on_disk::is_doubtful(&app));
        fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(app_is_usable(&view, &app));
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();

        ensure_app(&view, &base).unwrap();
        fs::remove_dir_all(&app).unwrap();
        ensure_app(&view, &base).unwrap();
        on_disk::restart(&app);
        let copy = note.with_extension("copy");
        fs::copy(&note, &copy).unwrap();
        fs::rename(&copy, &note).unwrap();
        assert!(!on_disk::is_doubtful(&app));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_start_waits_for_the_one_that_is_unpacking() {
        let base = fresh_cache_dir("unpack-turn");
        let view = test_view();
        let app = app_cache_dir(&base, &view.manifest);
        let turn = turn_to_unpack(&app, || false).unwrap();
        assert!(turn.is_some());
        std::thread::scope(|scope| {
            let start = scope.spawn(|| ensure_app(&view, &base).unwrap());
            std::thread::sleep(Duration::from_millis(200));
            assert!(!app.exists(), "it waits");
            materialize_test_app(&view, &base);
            write_file(&app.join("first"), b"").unwrap();
            start.join().unwrap();
        });
        drop(turn);
        assert!(app.join("first").exists(), "it unpacked its own");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_folder_is_a_leftover_once_nobody_unpacks_into_it() {
        let base = fresh_cache_dir("leftover");
        let (tmp, held) = new_staging_dir(&base, unpacked::COMPILED_NODES).unwrap();
        for (held, stays) in [(held, true), (None, false)] {
            unpacked::set_age(&tmp, Duration::from_secs(60 * 60));
            unpacked::clean_compiled(&base, &[]);
            assert_eq!(tmp.exists(), stays);
            held.into_iter().for_each(unpacked::release);
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// A directory no file creates is part of the published tree: extraction makes
    /// it, validation accepts it, and a staged tree without it is refused. One the
    /// payload does not name is still refused.
    #[test]
    fn a_named_directory_is_extracted_and_validated_without_a_file_in_it() {
        let base = fresh_cache_dir("app-dirs");
        let mut view = test_view();
        view.manifest.app_dirs = vec!["src/shapes".into()];

        let app_dir = ensure_app(&view, &base).unwrap();
        assert!(is_real_directory(&app_dir.join("src/shapes")));
        assert!(app_cache_matches_payload(&view, &app_dir));

        fs::create_dir(app_dir.join("src/other")).unwrap();
        assert!(!app_cache_matches_payload(&view, &app_dir));
        fs::remove_dir(app_dir.join("src/other")).unwrap();
        fs::remove_dir(app_dir.join("src/shapes")).unwrap();
        assert!(!app_cache_matches_payload(&view, &app_dir));

        view.manifest.app_dirs = vec!["../escape".into()];
        fs::remove_file(app_dir.join(CACHE_COMPLETE_MARKER)).unwrap();
        assert!(ensure_app(&view, &base).is_err());
        assert!(!base.join("escape").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_app_removes_its_staging_dir_when_extraction_fails() {
        let base = fresh_cache_dir("app-extract-fails");
        let mut view = test_view();
        // Last, so the files ahead of it are already written into the stage.
        view.app_files
            .push(AppFile::plain("../outside.js", &b"escape"[..]));

        let error = ensure_app(&view, &base).unwrap_err();
        assert_eq!(
            error.to_string(),
            r#"compiled payload has an unsafe file name: "../outside.js""#
        );
        let stages: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().starts_with(".compile-app."))
            .collect();
        assert!(stages.is_empty(), "staging left behind: {stages:?}");
        assert!(!app_cache_dir(&base, &view.manifest).exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// A bundled platform binary (esbuild's Go executable, a per-platform
    /// `bin/<tool>`) has to come out of the cache spawnable, and everything else
    /// has to stay as private as it was before per-file modes existed.
    #[cfg(unix)]
    #[test]
    fn extraction_restores_the_executable_bit_only_where_the_payload_marks_it() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_cache_dir("app-exec-bit");
        let mut view = test_view();
        view.manifest.app_sha256 = "app-exec-key".to_string();
        view.app_files.push(AppFile {
            name: "bin/helper".to_string(),
            bytes: &b"#!/bin/sh\necho hi\n"[..],
            executable: true,
            plain_size: Some(b"#!/bin/sh\necho hi\n".len() as u64),
        });

        let app_dir = ensure_app(&view, &base).unwrap();
        let mode = |name: &str| {
            fs::metadata(app_dir.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("bin/helper"), 0o700, "a marked file must be spawnable");
        assert_eq!(mode("main.js"), 0o600, "an unmarked file stays owner-rw");
        assert_eq!(mode("nested/data.json"), 0o600);
        assert!(app_cache_matches_payload(&view, &app_dir));

        // A helper that lost the bit can't be started, so it is unpacked again.
        fs::set_permissions(
            app_dir.join("bin/helper"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(!app_cache_matches_payload(&view, &app_dir));
        assert_eq!(ensure_app(&view, &base).unwrap(), app_dir);
        assert_eq!(mode("bin/helper"), 0o700);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn acquire_embedded_node_repairs_a_completed_binary_with_the_wrong_length() {
        let base = fresh_cache_dir("node-repair");
        let test = test_view();
        let mut manifest = test.manifest;
        manifest.node_version = "99.99.99".to_string();
        let node_blob = zstd::bulk::compress(b"node", 1).unwrap();
        let view = PayloadView {
            manifest,
            app_files: test.app_files,
            node_blob: &node_blob,
            node_license_blob: &[],
        };
        let node_dir = materialize_test_node(&view, &base);
        let node = node_dir.join(node_exe_name());
        fs::write(&node, b"attacker-controlled native code").unwrap();
        set_executable(&node).unwrap();
        let official = node_in_version_dir(&base.join("node").join(&view.manifest.node_version));
        create_staging_subdirs(&base, official.parent().unwrap()).unwrap();
        write_file(&official, b"official node").unwrap();
        set_executable(&official).unwrap();

        let notice = FirstRun::new(None);
        assert_eq!(acquire_embedded_node(&view, &base, &notice).unwrap(), node);
        assert_eq!(fs::read(&node).unwrap(), b"node");
        assert_ne!(
            fs::read(&node).unwrap(),
            fs::read(&official).unwrap(),
            "a stale embedded cache is repaired rather than hidden by store dedup"
        );
        assert!(embedded_node_cache_is_ready(&view.manifest, &node_dir));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn acquire_embedded_node_refuses_a_blob_that_misses_the_manifest_hash() {
        let base = fresh_cache_dir("node-staged-integrity");
        let test = test_view();
        let mut manifest = test.manifest;
        manifest.node_version = "98.98.98".to_string();
        let node_blob = zstd::bulk::compress(b"different native bytes", 1).unwrap();
        let view = PayloadView {
            manifest,
            app_files: test.app_files,
            node_blob: &node_blob,
            node_license_blob: &[],
        };

        let error = acquire_embedded_node(&view, &base, &FirstRun::new(None)).unwrap_err();
        assert!(
            format!("{error:#}").contains("staged cache failed integrity validation"),
            "got: {error:#}"
        );
        assert!(
            !node_cache_dir(&base, &view.manifest).exists(),
            "mismatched native bytes must not be published"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn an_official_store_node_and_completed_app_make_a_warm_cache() {
        let base = fresh_cache_dir("official-store-warm");
        let view = test_view();
        let official = node_in_version_dir(&base.join("node").join(&view.manifest.node_version));
        create_staging_subdirs(&base, official.parent().unwrap()).unwrap();
        write_file(&official, b"official node").unwrap();
        set_executable(&official).unwrap();
        materialize_test_app(&view, &base);

        let warm =
            verify_warm_cache(&view, &base).expect("a valid official Node plus exact app is warm");
        assert_eq!(warm.node_path, official);
        assert!(
            !node_cache_dir(&base, &view.manifest).exists(),
            "the official store is the Node artifact; no extracted duplicate is needed"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// An ICU-trimmed payload must extract its OWN Node even when an official one of
    /// the same version is sitting in the store, ready and free.
    ///
    /// The dedup exists because a stripped Node and an official one run identically.
    /// A trim breaks that, and the resulting bug is the nastiest shape available: the
    /// artifact would format through full ICU on a developer's machine (which has
    /// Node) and through English-only data on an end user's (which does not), so the
    /// publisher could never reproduce the report. This is the assertion that stops
    /// it, and it is exactly the previous test with one field set.
    #[test]
    fn a_trimmed_payload_refuses_an_official_store_node() {
        let base = fresh_cache_dir("trimmed-refuses-official");
        let mut view = test_view();
        view.manifest.node_icu = "en".into();

        let official = node_in_version_dir(&base.join("node").join(&view.manifest.node_version));
        create_staging_subdirs(&base, official.parent().unwrap()).unwrap();
        write_file(&official, b"official node").unwrap();
        set_executable(&official).unwrap();
        materialize_test_app(&view, &base);

        assert!(
            official_node_for_manifest(&base, &view.manifest).is_none(),
            "a trimmed payload must never adopt the official Node — its ICU data is \
             the whole reason it carries its own"
        );
        assert!(
            verify_warm_cache(&view, &base).is_none(),
            "and no warm verdict may rest on that official Node either"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn completed_cache_stays_warm_when_its_root_is_read_only() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_cache_dir("read-only-warm");
        let view = test_view();
        materialize_test_node(&view, &base);
        materialize_test_app(&view, &base);

        fs::set_permissions(&base, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(
            verify_warm_cache(&view, &base).is_some(),
            "content verification must not require write access"
        );
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    /// A program's cleanup takes what no program starts any more. It leaves its own
    /// trees, however old, and those of a program that is running.
    #[cfg(unix)]
    #[test]
    fn cleanup_takes_an_unused_programs_trees_and_leaves_a_running_ones() {
        let base = fresh_cache_dir("unused-cache-eviction");
        // `test_view`'s own keys aren't hashes, so nothing would recognize them and
        // the current program's trees would stay for the wrong reason.
        let program = |app: &str, node: &str| {
            let mut view = test_view();
            view.manifest.app_sha256 = app.repeat(4);
            materialize_test_app(&view, &base);
            let node = base
                .join(unpacked::COMPILED_NODES)
                .join(format!("22.1.0-{node}"));
            create_staging_subdirs(&base, &node).unwrap();
            write_file(&node.join(node_exe_name()), b"node").unwrap();
            let code = compile_cache_dir(&base, &view.manifest);
            create_staging_subdirs(&base, &code).unwrap();
            (view, node, code)
        };
        let (current, _, current_code) = program("0f1e2d3c4b5a6978", "00000000000000a1");
        let (running, running_node, _) = program("1122334455667788", "00000000000000b2");
        let (unused, unused_node, unused_code) = program("99aabbccddeeff00", "00000000000000c3");
        materialize_test_node(&current, &base);
        let app = |view: &PayloadView<'_>| app_cache_dir(&base, &view.manifest);

        let held = hold_unpacked(
            &base,
            &running_node.join(node_exe_name()),
            Some(&app(&running)),
        );
        assert_eq!(held.len(), 2, "its own files and its Node");
        for dir in [
            &app(&current),
            &node_cache_dir(&base, &current.manifest),
            &current_code,
            &app(&running),
            &running_node,
            &app(&unused),
            &unused_node,
            &unused_code,
        ] {
            unpacked::set_age(dir, unpacked::UNUSED_AGE * 2);
        }

        clean_cache(&base, &current.manifest);

        for gone in [&app(&unused), &unused_node, &unused_code] {
            assert!(!gone.exists(), "unused: {}", gone.display());
        }
        assert!(
            app_cache_is_ready(&running, &app(&running)) && running_node.is_dir(),
            "a running program keeps its files, however long ago it started"
        );
        assert!(
            verify_warm_cache(&current, &base).is_some() && current_code.is_dir(),
            "a program never removes its own"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn warm_launch_reclaims_owned_stage_and_moved_stale_orphans() {
        let base = fresh_cache_dir("warm-orphan-cleanup");
        let view = test_view();
        materialize_test_node(&view, &base);
        materialize_test_app(&view, &base);
        assert!(verify_warm_cache(&view, &base).is_some());

        let stage = base.join(".compile-app.400.1.tmp");
        create_staging_dir(&stage).unwrap();
        let app = app_cache_dir(&base, &view.manifest);
        let app_stale = app.parent().unwrap().join(format!(
            ".{}.stale.400.2",
            app.file_name().unwrap().to_string_lossy()
        ));
        create_staging_dir(&app_stale).unwrap();
        let node = node_cache_dir(&base, &view.manifest);
        let node_stale = node.parent().unwrap().join(format!(
            ".{}.stale.400.3",
            node.file_name().unwrap().to_string_lossy()
        ));
        create_staging_dir(&node_stale).unwrap();
        let retired_stale = app.parent().unwrap().join(".retired-payload.stale.400.4");
        create_staging_dir(&retired_stale).unwrap();
        let unrelated = app.parent().unwrap().join(format!(
            ".{}.stale.not-a-launcher-suffix",
            app.file_name().unwrap().to_string_lossy()
        ));
        create_staging_dir(&unrelated).unwrap();
        for path in [&stage, &app_stale, &node_stale, &retired_stale, &unrelated] {
            unpacked::set_age(path, unpacked::LEFTOVER_AGE * 2);
        }

        // Process A left the old paths, process B already published the complete
        // artifacts above, and process C reaches this unconditionally after warm
        // cache resolution.
        clean_cache(&base, &view.manifest);

        assert!(!stage.exists(), "old app stage survived a warm launch");
        assert!(!app_stale.exists(), "old app swap survived a warm launch");
        assert!(!node_stale.exists(), "old Node swap survived a warm launch");
        assert!(
            !retired_stale.exists(),
            "a swap from an older compiled payload survived a warm launch"
        );
        assert!(
            unrelated.exists(),
            "unrecognized stale lookalike was removed"
        );
        assert!(verify_warm_cache(&view, &base).is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn publication_moves_an_incomplete_tree_aside_before_replacement() {
        let base = fresh_cache_dir("transactional-repair");
        let dest = base.join("dest");
        create_staging_dir(&dest).unwrap();
        write_file(&dest.join("partially-extracted"), b"old").unwrap();

        let stale = match move_incomplete_cache_path_aside_locked(&dest, |_| false).unwrap() {
            ExistingCachePath::Moved(stale) => stale,
            _ => panic!("incomplete destination was not moved aside"),
        };
        assert!(
            !dest.exists(),
            "the old tree must leave the canonical name before anything deletes it"
        );
        assert_eq!(fs::read(stale.join("partially-extracted")).unwrap(), b"old");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn publication_replaces_unmarked_destination() {
        let base = fresh_cache_dir("repair");
        let tmp = base.join("tmp");
        let dest = base.join("dest");
        create_staging_dir(&tmp).unwrap();
        write_file(&tmp.join("node"), b"complete").unwrap();
        create_staging_dir(&dest).unwrap();
        write_file(&dest.join("node"), b"interrupted").unwrap();

        publish_cache_dir(&tmp, &dest, Flush::Noted, |dir| {
            marked_test_artifact_is_ready(dir, &dir.join("node"))
        })
        .unwrap();
        assert_eq!(fs::read(dest.join("node")).unwrap(), b"complete");
        assert!(dest.join(CACHE_COMPLETE_MARKER).is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn what_is_unpacked_carries_no_download_mark() {
        use std::os::unix::ffi::OsStrExt;

        let base = fresh_cache_dir("quarantine");
        let tmp = base.join("tmp");
        let dest = base.join("dest");
        create_staging_dir(&tmp).unwrap();
        create_staging_subdirs(&tmp, &tmp.join("node_modules/addon")).unwrap();
        let files = ["node", "node_modules/addon/addon.node"];
        for file in files {
            let path = tmp.join(file);
            write_file(&path, b"code").unwrap();
            // As the system does with every file that a program in such an app writes.
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            let mark = b"0081;00000000;Example;";
            // SAFETY: both strings end with a NUL and outlive the call.
            let marked = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    c"com.apple.quarantine".as_ptr(),
                    mark.as_ptr().cast(),
                    mark.len(),
                    0,
                    0,
                )
            };
            assert_eq!(marked, 0);
        }

        publish_cache_dir(&tmp, &dest, Flush::Noted, |dir| {
            marked_test_artifact_is_ready(dir, &dir.join("node"))
        })
        .unwrap();
        for file in files {
            let was_marked = nub_core::quarantine::clear(&dest.join(file)).unwrap();
            assert!(!was_marked, "{file} still had the mark");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn publication_adopts_a_complete_concurrent_winner() {
        let base = fresh_cache_dir("winner");
        let tmp = base.join("tmp");
        let dest = base.join("dest");
        create_staging_dir(&tmp).unwrap();
        write_file(&tmp.join("node"), b"candidate").unwrap();
        create_staging_dir(&dest).unwrap();
        write_file(&dest.join("node"), b"winner").unwrap();
        seal_cache_dir(&dest).unwrap();

        publish_cache_dir(&tmp, &dest, Flush::Noted, |dir| {
            marked_test_artifact_is_ready(dir, &dir.join("node"))
        })
        .unwrap();
        assert_eq!(fs::read(dest.join("node")).unwrap(), b"winner");
        assert!(
            !tmp.exists(),
            "the losing staged tree must be discarded after adopting the winner"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn concurrent_publications_serialize_stale_cleanup() {
        use std::sync::{Arc, Barrier};

        let base = fresh_cache_dir("concurrent-publication");
        let dest = base.join("dest");
        create_staging_dir(&dest).unwrap();
        write_file(&dest.join("node"), b"interrupted").unwrap();

        let make_tmp = |name: &str, contents: &[u8]| {
            let tmp = base.join(name);
            create_staging_dir(&tmp).unwrap();
            write_file(&tmp.join("node"), contents).unwrap();
            tmp
        };
        let first = make_tmp("first", b"first complete");
        let second = make_tmp("second", b"second complete");

        // Start two real publishers at the same stale destination. Each seals a
        // distinct tree, then contends on the production per-artifact lock;
        // exactly one may remove the unmarked tree and the other must adopt the
        // completed winner.
        let start = Arc::new(Barrier::new(3));
        let publish = |tmp: PathBuf| {
            let dest = dest.clone();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                publish_cache_dir(&tmp, &dest, Flush::Noted, |dir| {
                    marked_test_artifact_is_ready(dir, &dir.join("node"))
                })
            })
        };
        let first_publisher = publish(first);
        let second_publisher = publish(second);
        start.wait();

        first_publisher.join().unwrap().unwrap();
        second_publisher.join().unwrap().unwrap();
        let node = fs::read(dest.join("node")).unwrap();
        assert!(node == b"first complete" || node == b"second complete");
        assert!(marked_test_artifact_is_ready(&dest, &dest.join("node")));
        let _ = fs::remove_dir_all(&base);
    }

    /// The `--smol` checksum gate: an archive whose SHA-256 does not match
    /// SHASUMS256.txt must be REFUSED (so provisioning bails before the
    /// rename-into-store), and a matching one accepted. This is what keeps a
    /// shell-out-provisioned Node from poisoning the shared store.
    #[test]
    fn checksum_gate_refuses_mismatch_and_accepts_match() {
        let dir = std::env::temp_dir().join(format!("nub-smol-sum-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let filename = "node-v99.99.99-test.tar.xz";
        let tarball = dir.join(filename);
        fs::write(&tarball, b"pretend tarball bytes").unwrap();
        let real = sha256_hex_of_file(&tarball).unwrap();

        // Wrong hash listed → refused (mismatch), nothing extracted.
        let bad = format!("{}  {filename}\n", "0".repeat(64));
        let err = verify_archive_checksum(&tarball, &bad, filename).unwrap_err();
        assert!(
            format!("{err:#}").contains("checksum mismatch"),
            "got: {err:#}"
        );

        // Not listed at all → refused (fail-closed, never accept an absent entry).
        let absent = format!("{real}  some-other-file.tar.xz\n");
        assert!(verify_archive_checksum(&tarball, &absent, filename).is_err());

        // Correct hash → accepted.
        let good = format!("{real}  {filename}\n");
        assert!(verify_archive_checksum(&tarball, &good, filename).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smol_selects_the_archive_format_published_for_each_host() {
        assert_eq!(archive_ext_for_os("windows"), "zip");
        assert_eq!(archive_ext_for_os("macos"), "tar.xz");
        assert_eq!(archive_ext_for_os("linux"), "tar.xz");
    }

    #[test]
    fn smol_publication_marks_and_validates_the_staged_node_tree() {
        let base = fresh_cache_dir("smol-publication");
        let store = base.join("node");
        create_staging_subdirs(&base, &store).unwrap();
        let staged = base.join("staged-node");
        create_staging_dir(&staged).unwrap();
        let staged_node = node_in_version_dir(&staged);
        create_staging_subdirs(&staged, staged_node.parent().unwrap()).unwrap();
        write_file(&staged_node, b"node").unwrap();
        set_executable(&staged_node).unwrap();
        let dest = store.join("22.15.0");

        publish_cache_dir(&staged, &dest, Flush::First, smol_node_cache_is_ready).unwrap();
        assert!(completion_marker_is_ready(&dest));
        assert!(smol_node_cache_is_ready(&dest));
        fs::write(node_in_version_dir(&dest), b"").unwrap();
        assert!(!smol_node_cache_is_ready(&dest), "an empty Node is none");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_first_launch_waits_for_the_process_already_installing_its_node() {
        let base = fresh_cache_dir("smol-turn");
        let store = base.join("node");
        create_staging_subdirs(&base, &store).unwrap();
        let staged = base.join("staged-node");
        create_staging_dir(&staged).unwrap();
        let staged_node = node_in_version_dir(&staged);
        create_staging_subdirs(&staged, staged_node.parent().unwrap()).unwrap();
        write_file(&staged_node, b"node").unwrap();
        set_executable(&staged_node).unwrap();
        // No such release exists, so a launch that downloads instead of waiting
        // fails.
        let version: NodeVersion = "99.99.99".parse().unwrap();
        let dest = store.join("99.99.99");
        let turn = nub_core::install_lock::install_turn(&store, "99.99.99", || false, || {});
        assert!(turn.is_some());

        std::thread::scope(|scope| {
            let launch = scope.spawn(|| provision_smol_node(&version, &base, &FirstRun::new(None)));
            std::thread::sleep(Duration::from_millis(500));
            publish_cache_dir(&staged, &dest, Flush::First, smol_node_cache_is_ready).unwrap();
            drop(turn);
            let node = launch.join().unwrap().expect("the waited-for install");
            assert_eq!(node, node_in_version_dir(&dest));
        });
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    fn write_everyone_writable_test_file(path: &Path, bytes: &[u8]) {
        let shared = path
            .parent()
            .unwrap()
            .join(format!(".shared-{}", rand_suffix()));
        cache::create_shared_test_directory(&shared).unwrap();
        let inherited = shared.join("payload");
        fs::write(&inherited, bytes).unwrap();
        fs::rename(&inherited, path).unwrap();
        fs::remove_dir(&shared).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_rejects_shared_nested_app_and_node_files() {
        let base = fresh_cache_dir("windows-shared-nested-artifacts");
        let view = test_view();
        let app = materialize_test_app(&view, &base);
        let nested = app.join("nested").join("data.json");
        fs::remove_file(&nested).unwrap();
        write_everyone_writable_test_file(&nested, br#"{"ok":true}"#);
        assert!(
            !app_cache_matches_payload(&view, &app),
            "an Everyone-writable nested app file was accepted"
        );

        let version_dir = base.join("node").join(&view.manifest.node_version);
        create_staging_subdirs(&base, &version_dir).unwrap();
        let node = node_in_version_dir(&version_dir);
        write_everyone_writable_test_file(&node, b"node");
        seal_cache_dir(&version_dir).unwrap();
        assert!(
            !smol_node_cache_is_ready(&version_dir),
            "an Everyone-writable Node executable was accepted"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_rejects_a_shared_parent() {
        let base = fresh_cache_dir("windows-shared-publication-parent");
        let tmp = base.join("tmp");
        create_staging_dir(&tmp).unwrap();
        write_file(&tmp.join("node"), b"candidate").unwrap();
        let parent = base.join("shared-parent");
        cache::create_shared_test_directory(&parent).unwrap();
        let dest = parent.join("dest");

        let error = publish_cache_dir(&tmp, &dest, Flush::Noted, |dir| {
            marked_test_artifact_is_ready(dir, &dir.join("node"))
        })
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("trusted directory")
                || format!("{error:#}").contains("revalidating"),
            "got: {error:#}"
        );
        assert!(
            !dest.exists(),
            "artifact was published below a shared parent"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_rejects_a_shared_lock_file() {
        let base = fresh_cache_dir("windows-shared-publication-lock");
        let tmp = base.join("tmp");
        create_staging_dir(&tmp).unwrap();
        write_file(&tmp.join("node"), b"candidate").unwrap();
        let dest = base.join("dest");
        write_everyone_writable_test_file(&base.join("dest.nub-publish.lock"), b"");

        let error = publish_cache_dir(&tmp, &dest, Flush::Noted, |dir| {
            marked_test_artifact_is_ready(dir, &dir.join("node"))
        })
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("not a trusted regular file"),
            "got: {error:#}"
        );
        assert!(
            !dest.exists(),
            "artifact was published through a shared lock"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn smol_candidate_policy_matches_path_and_store_discovery() {
        let floor = NodeVersion::new(22, 15, 0);
        let older = NodeVersion::new(20, 11, 0);
        let newer = NodeVersion::new(24, 14, 0);
        let exact = SmolTarget::legacy(floor.clone(), true);
        let legacy_floor = SmolTarget::legacy(floor.clone(), false);

        assert!(smol_candidate_matches(&floor, &exact));
        assert!(!smol_candidate_matches(&older, &exact));
        assert!(!smol_candidate_matches(&newer, &exact));
        assert!(smol_candidate_matches(&newer, &legacy_floor));

        let range = SmolTarget {
            floor: NodeVersion::new(22, 0, 0),
            exact: false,
            range: Some(parse_target_spec(">=22 <23").unwrap()),
            requires_augmentation: false,
        };
        assert!(smol_candidate_matches(&NodeVersion::new(22, 23, 1), &range));
        assert!(!smol_candidate_matches(&NodeVersion::new(21, 7, 3), &range));
        assert!(!smol_candidate_matches(&NodeVersion::new(23, 0, 0), &range));
        assert!(!smol_candidate_matches(&NodeVersion::new(26, 5, 0), &range));
    }

    /// A payload carrying a `registerHooks` shim must refuse a discovered Node that
    /// lacks the API, whatever the version policy says about it.
    ///
    /// 23.0–23.4 is the band that makes this more than bookkeeping: it sorts above a
    /// 22.15 floor and satisfies a `>=22.15` range, so every version-shaped check
    /// admits it, and `registerHooks` did not reach the 23.x line until 23.5. A
    /// `--smol --external` artifact built against a 22.15 floor therefore shipped
    /// clean and threw `registerHooks is not a function` on a box running 23.2.
    #[test]
    fn a_shim_bearing_smol_artifact_refuses_a_node_without_register_hooks() {
        let floor = NodeVersion::new(22, 15, 0);
        let in_band = NodeVersion::new(23, 2, 0);
        let above_band = NodeVersion::new(23, 5, 0);

        let shimmed = SmolTarget {
            floor: floor.clone(),
            exact: false,
            range: None,
            requires_augmentation: true,
        };
        assert!(
            !smol_candidate_matches(&in_band, &shimmed),
            "23.2 clears the 22.15 floor but predates registerHooks, so the shim cannot run"
        );
        assert!(
            smol_candidate_matches(&above_band, &shimmed),
            "23.5 has the API and must still be accepted"
        );
        assert!(smol_candidate_matches(&floor, &shimmed));

        // A carried range admits the same band, so the capability term has to
        // survive the range arm rather than only the floor arm.
        let shimmed_range = SmolTarget {
            floor: floor.clone(),
            exact: false,
            range: Some(parse_target_spec(">=22.15").unwrap()),
            requires_augmentation: true,
        };
        assert!(!smol_candidate_matches(&in_band, &shimmed_range));

        // Without a shim the band is perfectly runnable and must not be refused —
        // this is what keeps the fix from becoming a blanket 23.x ban.
        let plain = SmolTarget::legacy(floor, false);
        assert!(
            smol_candidate_matches(&in_band, &plain),
            "a payload with no shim has no reason to reject 23.2"
        );
    }

    /// The capability term has to arrive from the MANIFEST, not from a hand-built
    /// `SmolTarget`. Every other test of this rule constructs the target directly,
    /// so `requires_augmentation: m.requires_augmentation` in `smol_target` could
    /// be replaced with a literal `false` — deleting the fix on the reading side —
    /// and stay green. This is the test that goes red for that.
    #[test]
    fn the_shim_requirement_reaches_the_target_from_the_manifest() {
        let mut manifest = test_manifest();
        manifest.shape = Shape::Smol;
        manifest.node_version = "22.15.0".to_string();
        manifest.requires_augmentation = true;
        let target = smol_target(&manifest).unwrap();
        assert!(
            !target.matches(&NodeVersion::new(23, 2, 0)),
            "23.2 clears the 22.15 floor but predates registerHooks on the 23.x line, \
             so a payload that says it needs the API must not accept it"
        );

        // Same manifest, one field flipped: without it 23.2 is a fine runtime, which
        // is what proves the refusal above came from the field and not the floor.
        manifest.requires_augmentation = false;
        assert!(
            smol_target(&manifest)
                .unwrap()
                .matches(&NodeVersion::new(23, 2, 0)),
            "a payload with no shim has no claim on registerHooks"
        );
    }

    #[test]
    fn smol_manifest_range_is_parsed_once_and_malformed_data_fails_closed() {
        let mut manifest = test_manifest();
        manifest.shape = Shape::Smol;
        manifest.node_version = "22.0.0".to_string();
        manifest.smol_version_range = ">=22 <23".to_string();
        let target = smol_target(&manifest).unwrap();
        assert!(target.matches(&NodeVersion::new(22, 23, 1)));
        assert!(!target.matches(&NodeVersion::new(23, 0, 0)));

        manifest.smol_version_range = ">=".to_string();
        assert!(
            smol_target(&manifest)
                .unwrap_err()
                .to_string()
                .contains("compiled target range"),
            "corrupt range metadata must fail before any external Node relaxes the cache"
        );

        manifest.smol_version_range = "22".to_string();
        assert!(
            smol_target(&manifest)
                .unwrap_err()
                .to_string()
                .contains("is not a semver range"),
            "the dedicated field must not silently reinterpret another pin form"
        );

        manifest.smol_exact_target = true;
        manifest.smol_version_range = ">=22 <23".to_string();
        assert!(
            smol_target(&manifest)
                .unwrap_err()
                .to_string()
                .contains("both exact and a semver range"),
            "conflicting manifest policy bits must fail closed"
        );

        manifest.smol_exact_target = false;
        manifest.node_version = "24.0.0".to_string();
        assert!(
            smol_target(&manifest)
                .unwrap_err()
                .to_string()
                .contains("does not satisfy its range"),
            "the encoded floor must remain consistent with the encoded range"
        );
    }

    #[cfg(unix)]
    fn fake_version_manager_node(root: &Path, claimed: &str, script: &str) -> PathBuf {
        let node = node_in_version_dir(&root.join(claimed));
        fs::create_dir_all(node.parent().unwrap()).unwrap();
        nub_core::test_support::write_executable(&node, script);
        node
    }

    /// Only a path that IS the Node that answered may have its version remembered: a
    /// version manager's shim serves whichever Node the directory selects, so a
    /// verdict recorded through it in one project is wrong in the next.
    #[cfg(unix)]
    #[test]
    fn a_probe_through_a_shim_is_not_counted_as_the_binary_itself() {
        let base = fresh_cache_dir("smol-probe-shim");
        let node = fake_version_manager_node(
            &base,
            "24.14.0",
            "#!/bin/sh\nprintf 'v24.14.0\\n%s\\n--one\\n--two' \"$0\"\n",
        );
        let shim = base.join("shim-node");
        nub_core::test_support::write_executable(
            &shim,
            &format!("#!/bin/sh\nexec '{}' \"$@\"\n", node.display()),
        );

        let answered = |direct| ProbedNode {
            version: NodeVersion::new(24, 14, 0),
            direct,
            env_flags: "--one\n--two".to_string(),
        };
        assert_eq!(probe_node_version_inner(&node), Some(answered(true)));
        assert_eq!(probe_node_version_inner(&shim), Some(answered(false)));
        let _ = fs::remove_dir_all(&base);
    }

    /// 23.2 is inside the range and lacks the API the program needs, 26 is above it, and
    /// one doesn't start.
    #[cfg(unix)]
    #[test]
    fn a_later_node_on_path_is_used_when_the_first_ones_are_not_accepted() {
        let base = fresh_cache_dir("smol-path-order");
        let node = |folder: &str, script: &str| {
            let node = base.join(folder).join("node");
            fs::create_dir_all(node.parent().unwrap()).unwrap();
            nub_core::test_support::write_executable(&node, script);
            node
        };
        node("a", "#!/bin/sh\nprintf 'v23.2.0\\n'\n");
        node("b", "#!/definitely/not/a/real/interpreter\n");
        node("d", "#!/bin/sh\nprintf 'v26.0.0\\n'\n");
        let good = node("e", "#!/bin/sh\nprintf 'v24.14.0\\n'\n");
        node("f", "#!/bin/sh\nprintf 'v25.0.0\\n'\n");
        let target = SmolTarget {
            floor: NodeVersion::new(22, 15, 0),
            exact: false,
            range: Some(parse_target_spec(">=22.15 <26").unwrap()),
            requires_augmentation: true,
        };

        let path = std::env::join_paths(["a", "b", "c", "d", "e", "f"].map(|dir| base.join(dir)));
        let found = probe_path_node(
            &cache::ProbeStore::resolve(),
            &target,
            Some(path.unwrap().as_os_str()),
        );
        assert_eq!(
            found.map(|(node, version, _)| (node, version)),
            Some((good, NodeVersion::new(24, 14, 0)))
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn node_gets_the_programs_name_and_a_shim_its_own() {
        let called = || Some(OsString::from("./tool"));
        for (origin, called, want) in [
            (NodeOrigin::Managed, called(), "./tool"),
            (NodeOrigin::Discovered, called(), "./tool"),
            (NodeOrigin::Shim, called(), "node"),
            (NodeOrigin::Managed, None, "node"),
        ] {
            assert_eq!(name_for_node(origin, called), want, "{origin:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn version_manager_scan_rejects_a_deceptive_directory_version_then_falls_through() {
        let base = fresh_cache_dir("smol-probed-version-manager");
        let root = base.join("versions");
        fake_version_manager_node(&root, "26.0.0", "#!/bin/sh\nprintf 'v20.11.0\\n'\n");
        let valid =
            fake_version_manager_node(&root, "24.14.0", "#!/bin/sh\nprintf 'v24.14.0\\n'\n");
        let dir = NodeDir {
            root,
            inner: "",
            cache_owned: false,
        };

        let found = best_node_in_probed(&dir, &NodeVersion::new(22, 15, 0), false, "darwin-arm64");
        assert_eq!(found, Some((valid, NodeVersion::new(24, 14, 0))));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn version_manager_scan_skips_an_unrunnable_candidate_then_falls_through() {
        let base = fresh_cache_dir("smol-unrunnable-version-manager");
        let root = base.join("versions");
        fake_version_manager_node(&root, "26.0.0", "#!/definitely/not/a/real/interpreter\n");
        let valid =
            fake_version_manager_node(&root, "24.14.0", "#!/bin/sh\nprintf 'v24.14.0\\n'\n");
        let dir = NodeDir {
            root,
            inner: "",
            cache_owned: false,
        };

        let found = best_node_in_probed(&dir, &NodeVersion::new(22, 15, 0), false, "darwin-arm64");
        assert_eq!(found, Some((valid, NodeVersion::new(24, 14, 0))));
        let _ = fs::remove_dir_all(&base);
    }

    /// A truncated extraction is rejected, and an intact one accepted.
    ///
    /// This is the failure the size check exists for, and it is not hypothetical: an
    /// OS or antivirus sweep clearing cached files is what made `vercel/pkg` ship an
    /// always-copy warm path and then revert it, and macOS `~/Library/Caches` is
    /// purgeable, so a compiled artifact sits in the same blast radius. The digest
    /// that used to run here caught this too — for the cost of re-hashing ~107 MB on
    /// every launch, which measured as 62% of the artifact's entire warm start.
    ///
    /// The intact half is the control: without it a check that rejected everything
    /// would satisfy the truncation assertion and look correct.
    #[cfg(unix)]
    #[test]
    fn a_truncated_extraction_is_rejected_and_an_intact_one_is_not() {
        let base = fresh_cache_dir("node-size-check");
        let node = base.join("node");
        let bytes = b"#!/bin/sh\nprintf 'v26.5.0\\n'\n";
        write_staged_fixture(&node, bytes);

        let mut manifest = test_view().manifest;
        // Digests that can never match, so any fallback to hashing fails BOTH halves
        // — the test cannot pass by silently taking the old path.
        manifest.node_blake3 = "0".repeat(64);
        manifest.node_sha256 = "0".repeat(64);
        manifest.node_size = bytes.len() as u64;

        assert!(
            embedded_node_file_is_ready(&node, &manifest),
            "an intact extraction whose length matches the manifest must be accepted"
        );

        write_staged_fixture(&node, &bytes[..bytes.len() - 1]);
        assert!(
            !embedded_node_file_is_ready(&node, &manifest),
            "a truncated extraction must be rejected — this is the field failure the \
             size check replaced the per-launch digest to catch"
        );
        write_staged_fixture(&node, bytes);
        manifest.node_size = 0;
        manifest.node_blake3 = blake3::hash(bytes).to_hex().to_string();
        assert!(
            !embedded_node_file_is_ready(&node, &manifest),
            "a zero node_size must be rejected rather than reaching an unshipped \
             digest-compatibility path"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// Runtime-generated code-cache files stay outside the published payload.
    #[cfg(unix)]
    #[test]
    fn a_node_written_compile_cache_does_not_invalidate_the_app_extraction() {
        let base = fresh_cache_dir("compile-cache-outside-app");
        let view = test_view();
        let app_dir = app_cache_dir(&base, &view.manifest);
        // Staged through the production helper, not `create_dir_all`: the readiness
        // check trusts a directory only while it is not group- or other-writable,
        // and `create_dir_all` takes its mode from the umask (0o775 under 002).
        create_staging_subdirs(&base, &app_dir).unwrap();
        for file in &view.app_files {
            let dest = app_dir.join(&file.name);
            create_staging_subdirs(&base, dest.parent().unwrap()).unwrap();
            write_staged_fixture(&dest, file.bytes);
        }
        // The marker is an EMPTY regular file — `completion_marker_is_ready`
        // requires len == 0, so any content here would fail the control below.
        write_staged_fixture(&app_dir.join(CACHE_COMPLETE_MARKER), b"");
        assert!(
            app_cache_matches_payload(&view, &app_dir),
            "control: a freshly written extraction must be ready, or the assertion \
             below would pass for the wrong reason"
        );

        // Exactly what Node does with NODE_COMPILE_CACHE pointed at a directory.
        let cache = compile_cache_dir(&base, &view.manifest);
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("12345.blob"), b"v8 code cache").unwrap();

        assert!(
            app_cache_matches_payload(&view, &app_dir),
            "runtime-written code cache must not change the published payload"
        );
        assert!(
            !cache.starts_with(&app_dir),
            "the compile cache directory must not be inside the app extraction"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// Collecting external candidates must not execute any of them.
    ///
    /// This is the property the split exists for: ranking is decided from directory
    /// NAMES, which cost nothing, so a host with several version managers spends one
    /// `node` spawn instead of one per manager. Measured on a four-manager box:
    /// 4 execs and 75 ms before the app's own Node started, where the first probe had
    /// already found a satisfying release; after, 1 exec and 26 ms.
    ///
    /// The fixtures are deliberately NOT runnable as Node — they exit non-zero and
    /// print no version. If collection probed them they would be rejected and the
    /// list would come back empty, so an empty list is exactly the failure this
    /// catches. Verification still happens, just later and only for the winner.
    #[cfg(unix)]
    #[test]
    fn external_candidates_are_ranked_by_name_without_being_executed() {
        let base = fresh_cache_dir("external-rank-no-exec");
        let root = base.join("versions");
        // `exit 1`: a real probe of either of these yields None.
        fake_version_manager_node(&root, "22.15.0", "#!/bin/sh\nexit 1\n");
        fake_version_manager_node(&root, "26.5.0", "#!/bin/sh\nexit 1\n");

        // `cache_owned: false` is the whole point — `NodeDir::plain` means nub's OWN
        // store, whose directory names it wrote itself and therefore trusts. An
        // external manager's names are only a hint, which is the path under test.
        let dir = NodeDir {
            root,
            inner: "",
            cache_owned: false,
        };
        let target = SmolTarget::legacy(NodeVersion::new(22, 15, 0), false);
        let (owned, ranked) = best_node_in(&dir, &target, "darwin-arm64");

        assert!(
            owned.is_none(),
            "an external directory is never trusted unprobed"
        );
        assert_eq!(
            ranked.len(),
            2,
            "both candidates must be collected WITHOUT being executed — an empty or \
             short list means collection probed them"
        );
        assert_eq!(
            ranked[0].1,
            NodeVersion::new(26, 5, 0),
            "candidates must be ranked newest-first, so the caller probes the best one"
        );

        // And the control for the claim above: these fixtures really are unprobeable,
        // so the assertions cannot be passing because probing happens to succeed.
        assert!(
            probe_node_version(&cache::ProbeStore::resolve(), &ranked[0].0).is_none(),
            "the fixture must be unprobeable, otherwise this test proves nothing"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn version_manager_scan_applies_exact_policy_to_the_reported_version() {
        let base = fresh_cache_dir("smol-exact-probed-version-manager");
        let root = base.join("versions");
        fake_version_manager_node(&root, "26.0.0", "#!/bin/sh\nprintf 'v24.14.0\\n'\n");
        let valid =
            fake_version_manager_node(&root, "22.15.0", "#!/bin/sh\nprintf 'v22.15.0\\n'\n");
        let dir = NodeDir {
            root,
            inner: "",
            cache_owned: false,
        };

        let found = best_node_in_probed(&dir, &NodeVersion::new(22, 15, 0), true, "darwin-arm64");
        assert_eq!(found, Some((valid, NodeVersion::new(22, 15, 0))));
        let _ = fs::remove_dir_all(&base);
    }

    /// The install-root scanner behind both nub's own store and every version
    /// manager: newest satisfying install wins, a below-floor or non-`x.y.z` dir
    /// name is skipped (mise's `22` / `lts` alias dirs), and the fnm layout's
    /// `installation/` segment is honored.
    #[test]
    fn provisioning_prefers_the_resolved_version_over_the_floor() {
        // The floor is the ACCEPTANCE rule, not a download instruction. Fetching it
        // installs the oldest release the binary tolerates, which is how `--target 26`
        // landed on 26.0.0 with 26.6.0 already out.
        let mut m = test_manifest();
        m.node_version = "26.0.0".to_string();
        m.provision_version = "26.6.0".to_string();
        assert_eq!(
            smol_provision_version(&m).map(|v| v.to_string()).as_deref(),
            Some("26.6.0"),
            "a resolved provision version must win over the floor"
        );

        // A legacy payload names none, and a malformed one must not fail the launch:
        // the floor is always a valid thing to fetch.
        for raw in ["", "   ", "not-a-version"] {
            m.provision_version = raw.to_string();
            assert!(
                smol_provision_version(&m).is_none(),
                "{raw:?} must fall back to the floor rather than failing the launch"
            );
        }
    }

    #[test]
    fn scans_an_install_root_for_the_newest_satisfying_node() {
        let dir = fresh_cache_dir("smol-scan");
        let plain = dir.join("plain");
        let install = |root: &Path, ver: &str, inner: &str| {
            let bin = node_in_version_dir(&root.join(ver).join(inner));
            create_staging_subdirs(&dir, bin.parent().unwrap()).unwrap();
            fs::write(&bin, b"#!/bin/sh\n").unwrap();
            set_executable(&bin).unwrap();
        };
        for ver in ["v20.11.0", "v22.15.0", "v24.14.0", "lts", "22"] {
            install(&plain, ver, "");
        }

        let target = NodeVersion::new(22, 15, 0);
        let found = best_node_in_probed(
            &NodeDir::plain(plain.clone()),
            &target,
            false,
            "darwin-arm64",
        );
        assert_eq!(
            found.map(|(_, v)| v.to_string()).as_deref(),
            Some("24.14.0"),
            "the newest install at or above the floor must win"
        );

        // Nothing satisfies a floor above every install → provisioning territory.
        let above = NodeVersion::new(26, 0, 0);
        assert!(
            best_node_in_probed(
                &NodeDir::plain(plain.clone()),
                &above,
                false,
                "darwin-arm64"
            )
            .is_none(),
            "a floor above every install must find nothing rather than a lower Node"
        );

        assert_eq!(
            best_node_in_probed(
                &NodeDir::plain(plain.clone()),
                &target,
                true,
                "darwin-arm64"
            )
            .map(|(_, v)| v),
            Some(target.clone()),
            "exact-target payloads must reject the newer install and select only their target"
        );

        // Once the shared scanner rejects every exact-policy candidate,
        // `acquire_smol_node` reaches its existing exact-version provisioning step.
        let exact_miss = dir.join("exact-miss");
        install(&exact_miss, "v24.14.0", "");
        assert!(
            best_node_in_probed(&NodeDir::plain(exact_miss), &target, true, "darwin-arm64")
                .is_none(),
            "a rejected exact candidate must leave discovery empty for provisioning"
        );

        let bounded = SmolTarget {
            floor: NodeVersion::new(22, 0, 0),
            exact: false,
            range: Some(parse_target_spec(">=22 <23").unwrap()),
            requires_augmentation: false,
        };
        assert_eq!(
            best_node_in_policy_probed(&NodeDir::plain(plain.clone()), &bounded, "darwin-arm64")
                .map(|(_, version)| version),
            Some(NodeVersion::new(22, 15, 0)),
            "the install-root scan must skip newer Nodes above a compiled range ceiling"
        );

        // fnm nests the dist under `installation/`; without the segment the same
        // tree looks empty.
        let fnm = dir.join("fnm");
        install(&fnm, "v24.14.0", "installation");
        let as_fnm = NodeDir {
            root: fnm.clone(),
            inner: "installation",
            // This assertion isolates the nested layout; external execution and
            // version probing are covered by the dedicated Unix fixtures above.
            cache_owned: true,
        };
        assert!(best_node_in_probed(&as_fnm, &target, false, "darwin-arm64").is_some());
        assert!(
            best_node_in_probed(&NodeDir::plain(fnm), &target, false, "darwin-arm64").is_none(),
            "the fnm layout must not resolve without its installation/ segment"
        );

        // The libc gate runs INSIDE the scan, not just as a standalone predicate: a
        // shell script where a Linux payload expects an ELF must not be selected and
        // then fail at spawn. (A darwin triple short-circuits the gate, which is why
        // the assertions above could not have caught this.)
        let elf = dir.join("elf");
        let glibc = node_in_version_dir(&elf.join("24.14.0"));
        create_staging_subdirs(&dir, glibc.parent().unwrap()).unwrap();
        fs::write(&glibc, elf_with_interp("/lib64/ld-linux-x86-64.so.2")).unwrap();
        set_executable(&glibc).unwrap();
        assert!(
            best_node_in_probed(&NodeDir::plain(elf.clone()), &target, false, "linux-x64")
                .is_some(),
            "a glibc Node must be accepted for a glibc target"
        );
        assert!(
            best_node_in_probed(&NodeDir::plain(elf), &target, false, "linux-x64-musl").is_none(),
            "a glibc Node must not be selected for a musl target"
        );

        #[cfg(unix)]
        {
            // A present but non-executable node loses to the next candidate rather
            // than being chosen and failing at spawn. Windows has no executable
            // mode bit; a regular `node.exe` is its executable-file predicate.
            let stripped = dir.join("stripped");
            let bin = node_in_version_dir(&stripped.join("24.14.0"));
            create_staging_subdirs(&dir, bin.parent().unwrap()).unwrap();
            fs::write(&bin, b"#!/bin/sh\n").unwrap();
            assert!(
                best_node_in_probed(&NodeDir::plain(stripped), &target, false, "darwin-arm64")
                    .is_none(),
                "a non-executable bin/node must be skipped"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_escaping_payload_file_names() {
        assert!(is_safe_relative_name("main.js"));
        assert!(is_safe_relative_name("chunk-abc.js"));
        assert!(is_safe_relative_name("nested/chunk.js"));
        assert!(!is_safe_relative_name(""));
        assert!(!is_safe_relative_name("../evil"));
        assert!(!is_safe_relative_name("a/../../evil"));
        assert!(!is_safe_relative_name("/etc/passwd"));
        assert!(!is_safe_relative_name("./main.js"));
    }

    /// A minimal 64-bit LE ELF carrying one `PT_INTERP` program header pointing at
    /// `interp` — enough to exercise the libc classifier without a real binary.
    fn elf_with_interp(interp: &str) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2; // 64-bit
        b[5] = 1; // little-endian
        b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize (64-bit)
        b[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let interp_off = 64 + 56;
        let mut interp_bytes = interp.as_bytes().to_vec();
        interp_bytes.push(0);
        let mut ph = vec![0u8; 56];
        ph[0..4].copy_from_slice(&3u32.to_le_bytes()); // p_type = PT_INTERP
        ph[8..16].copy_from_slice(&(interp_off as u64).to_le_bytes()); // p_offset
        ph[32..40].copy_from_slice(&(interp_bytes.len() as u64).to_le_bytes()); // p_filesz
        b.extend_from_slice(&ph);
        b.extend_from_slice(&interp_bytes);
        b
    }

    /// A 64-bit LE ELF with no program headers → statically linked.
    fn elf_static() -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        b[0x38..0x3a].copy_from_slice(&0u16.to_le_bytes());
        b
    }

    #[test]
    fn elf_interp_classifier_reads_the_libc() {
        assert_eq!(
            classify_elf_interp(&elf_with_interp("/lib64/ld-linux-x86-64.so.2")),
            Some(Some(ElfLibc::Glibc))
        );
        assert_eq!(
            classify_elf_interp(&elf_with_interp("/lib/ld-linux-aarch64.so.1")),
            Some(Some(ElfLibc::Glibc))
        );
        assert_eq!(
            classify_elf_interp(&elf_with_interp("/lib/ld-musl-x86_64.so.1")),
            Some(Some(ElfLibc::Musl))
        );
        // Valid ELF, no interpreter → static, libc-agnostic.
        assert_eq!(classify_elf_interp(&elf_static()), Some(None));
        // Not an ELF at all → unclassifiable.
        assert_eq!(classify_elf_interp(b"#!/usr/bin/env node\n"), None);
    }

    /// The dedup gate: a musl store Node is refused for a glibc payload (the VM
    /// bug), a glibc one for a musl payload, and either is reused for its matching
    /// libc; a non-Linux target has no libc split and always reuses.
    #[test]
    fn store_node_gate_matches_only_compatible_libc() {
        let dir = std::env::temp_dir().join(format!("nub-libc-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let glibc = dir.join("glibc-node");
        let musl = dir.join("musl-node");
        fs::write(&glibc, elf_with_interp("/lib64/ld-linux-x86-64.so.2")).unwrap();
        fs::write(&musl, elf_with_interp("/lib/ld-musl-x86_64.so.1")).unwrap();

        assert!(store_node_matches_target(&glibc, "linux-x64"));
        assert!(!store_node_matches_target(&musl, "linux-x64"));
        assert!(store_node_matches_target(&musl, "linux-x64-musl"));
        assert!(!store_node_matches_target(&glibc, "linux-x64-musl"));
        // No libc concept off Linux → always compatible.
        assert!(store_node_matches_target(&musl, "darwin-arm64"));

        let _ = fs::remove_dir_all(&dir);
    }
}
