//! On-demand bootstrap of `node-gyp` into an aube-owned cache dir.
//!
//! Many npm packages ship a native addon and rely on `node-gyp` being
//! available on `PATH` during their `install` lifecycle — either
//! explicitly (`"install": "node-gyp rebuild"`), implicitly through
//! aube's `default_install_script` fallback when the package ships a
//! `binding.gyp` with no install/preinstall, or transitively via
//! tooling like `node-gyp-build` that shells out to `node-gyp`. pnpm
//! and npm solve this by bundling node-gyp with themselves; aube (a
//! Rust binary) bootstraps it lazily on first need.
//!
//! User precedence: if `node-gyp` is already resolvable from the
//! package's own `.bin` or ambient `PATH` (system install, nvm, a shim
//! in a test fixture), [`lazy_shim_bin_dir`] stays out of the way — the
//! user's copy wins. Otherwise it prepends a cheap shim that installs
//! node-gyp under `<cache_dir>/tools/node-gyp/<bucket>/` only if invoked.
//!
//! The install runs in-process against a freshly-written
//! `package.json` that pins node-gyp, via
//! [`super::run_with_project_lock`] with scripts ignored. It
//! deliberately does *not* shell out to the aube binary: an embedder
//! links this crate into its own executable, so
//! `std::env::current_exe` would name the host program and the
//! recursive `install --ignore-scripts --silent` would be parsed as
//! host arguments.
//!
//! The bootstrap install resolves against the tool dir, so by itself it
//! would only pick up `~/.npmrc`. What the outer project says about its
//! registries, their logins, and what may be installed comes along as for
//! a `dlx`. All projects share the result, so nothing else does.
//!
//! The tool dir is a project of its own, whose lock stays disjoint from
//! the outer install's. The one of the folder above serializes concurrent
//! bootstraps across processes. The fast-path existence
//! check short-circuits every subsequent invocation.
use crate::diagnostic::IntoDiagnostic;
use miette::{WrapErr, miette};
use std::path::{Path, PathBuf};

/// Major-version pin. Bumping the bucket invalidates the cache and
/// triggers a re-bootstrap on the next install.
const BUCKET: &str = "v12";
/// Semver range passed to `aube install`. Keep aligned with `BUCKET`.
const SPEC: &str = "^12.0.0";

#[cfg(windows)]
const BINARY_NAMES: &[&str] = &["node-gyp.cmd", "node-gyp.exe", "node-gyp"];
#[cfg(not(windows))]
const BINARY_NAMES: &[&str] = &["node-gyp"];

/// Whether the user has a `node-gyp`. An install that a script starts finds the lazy shims on
/// `PATH`, which don't work in a jail.
fn node_gyp_on_path() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let shim_dir = lazy_shim_dir().ok();
    std::env::split_paths(&path)
        .any(|dir| Some(&dir) != shim_dir.as_ref() && node_gyp_bin_exists(&dir))
}

/// True if `bin_dir` contains any of the platform's accepted
/// `node-gyp` shim filenames. On Windows npm installs `node-gyp.cmd`
/// (sometimes `.exe` alongside), so a bare-string check would always
/// miss the bootstrapped shim and the fast-path would never fire.
pub(crate) fn node_gyp_bin_exists(bin_dir: &Path) -> bool {
    node_gyp_binary(bin_dir).is_some()
}

fn node_gyp_binary(bin_dir: &Path) -> Option<PathBuf> {
    BINARY_NAMES
        .iter()
        .map(|name| bin_dir.join(name))
        .find(|path| path.is_file())
}

/// Resolve a cached binary all the way through an aube-generated wrapper.
///
/// Isolated installs use regular shell/cmd wrappers rather than symlinks so
/// they can inject `NODE_PATH`. The wrapper itself remains a valid file after
/// its virtual-store target disappears, which made the cache fast path accept
/// a broken node-gyp install. Unknown regular files are retained for forward
/// compatibility; only wrappers we can decode are held to target existence.
fn cached_node_gyp_binary(bin_dir: &Path) -> Option<PathBuf> {
    let mut opaque_binary = None;
    let mut stale_wrapper = false;
    for path in BINARY_NAMES.iter().map(|name| bin_dir.join(name)) {
        if !path.is_file() {
            continue;
        }
        match aube_linker::sys::resolve_bin_shim(&path) {
            // A decoded live wrapper wins. Record stale wrappers so their
            // opaque Windows siblings cannot make the cache look healthy,
            // while still allowing a later decoded live wrapper to win.
            Ok(Some(shim)) if shim.target.is_file() => return Some(path),
            Ok(Some(_)) => stale_wrapper = true,
            Ok(None) => {
                opaque_binary.get_or_insert(path);
            }
            Err(_) => continue,
        };
    }
    (!stale_wrapper).then_some(opaque_binary).flatten()
}

fn tool_root() -> miette::Result<PathBuf> {
    let cache = aube_store::dirs::cache_dir()
        .ok_or_else(|| miette!("could not resolve cache dir for node-gyp bootstrap"))?;
    Ok(cache.join("tools").join("node-gyp"))
}

fn lazy_shim_dir() -> miette::Result<PathBuf> {
    Ok(tool_root()?.join("lazy-bin"))
}

/// Install (or reuse) the pinned node-gyp under the tool dir and return its
/// `.bin`. Reached only through the lazy shims — nothing bootstraps eagerly,
/// so an install whose builds never invoke node-gyp never pays for this.
///
/// It takes what a `dlx` run in `project_dir` would take of the settings there.
pub(crate) async fn ensure_cached(project_dir: &Path) -> miette::Result<PathBuf> {
    let root = tool_root()?;
    let tool_dir = root.join(BUCKET);
    std::fs::create_dir_all(&tool_dir).into_diagnostic()?;
    // They lie in the user's home, perhaps inside a workspace, whose lock the outer install holds.
    aube_util::path::mark_standalone_root(&root);
    aube_util::path::mark_standalone_root(&tool_dir);
    // The settings of a folder are read once, also by its lock, and those of the tool dir aren't
    // there yet. For the layout only the user's count, which hold for the folder above as well.
    let modules_dir = crate::commands::resolve_modules_dir_name_for_cwd(&root);
    let bin_dir = tool_dir.join(modules_dir).join(".bin");
    // The project's logins can be in there, so none is left behind.
    let remove_npmrc = || std::fs::remove_file(tool_dir.join(".npmrc"));
    let is_installed = || cached_node_gyp_binary(&bin_dir).is_some();
    if is_installed() {
        let _ = remove_npmrc();
        return Ok(bin_dir);
    }
    let _writing = crate::commands::take_project_lock(&root)?;
    // Another process may have been faster.
    if is_installed() {
        return Ok(bin_dir);
    }
    write_bootstrap_project(&tool_dir, project_dir)?;
    let lock = crate::commands::take_project_lock(&tool_dir)?;

    tracing::info!("bootstrapping node-gyp {SPEC} into {}", tool_dir.display());
    let mut opts = super::InstallOptions::with_mode(super::FrozenMode::Prefer);
    // Equivalent of the `install --ignore-scripts --silent` this used to shell
    // out for. node-gyp's own dependency tree needs no build scripts, and
    // running them here would recurse straight back into this bootstrap.
    opts.set_ignore_scripts(Some(true));
    opts.control = super::InstallControl::silent();
    let installed = super::run_with_project_lock(opts, &lock).await;
    let _ = remove_npmrc();
    installed.wrap_err_with(|| {
        format!(
            "failed to bootstrap node-gyp {SPEC} into {} — \
             pre-populate it or run `{}` once while online",
            tool_dir.display(),
            aube_util::cmd("install")
        )
    })?;

    if !is_installed() {
        return Err(miette!(
            "node-gyp bootstrap into {} reported success but left no node-gyp binary in {}",
            tool_dir.display(),
            bin_dir.display()
        ));
    }
    Ok(bin_dir)
}

/// Eager counterpart to [`lazy_shim_bin_dir`], for builds that will run jailed.
///
/// A jailed script cannot use the lazy shim. The jail clears the environment
/// and substitutes a temporary HOME, so the shim's `__node-gyp-bootstrap`
/// re-entry resolves [`aube_store::dirs::cache_dir`] under *that* HOME, finds
/// no tool dir, and cannot refill one because the jail also denies network.
/// Pre-warming the real cache does not help — the re-entry never looks there.
/// Resolving out here, outside the jail, puts a directly executable node-gyp on
/// the script's PATH.
///
/// This covers the PATH channel only. `npm_config_node_gyp` is a separate one:
/// [`lazy_js_shim_path`] is stamped unconditionally and jail-unaware, so a
/// consumer reading that variable still re-enters from inside the jail and hits
/// the same empty tool dir. That is pre-existing rather than new — the variable
/// already pointed at the lazy shim — but it is the half this function does not
/// close.
///
/// `None` when node-gyp already resolves without us, same as the lazy path.
pub(crate) async fn ensure_bin_dir_for_jail(
    project_bin_dir: &Path,
    project_dir: &Path,
) -> miette::Result<Option<PathBuf>> {
    if node_gyp_bin_exists(project_bin_dir) || node_gyp_on_path() {
        return Ok(None);
    }
    ensure_cached(project_dir).await.map(Some)
}

pub(crate) fn lazy_shim_bin_dir(project_bin_dir: &Path) -> miette::Result<Option<PathBuf>> {
    if node_gyp_bin_exists(project_bin_dir) || node_gyp_on_path() {
        return Ok(None);
    }
    let shim_dir = lazy_shim_dir()?;
    write_lazy_shims(&shim_dir)?;
    Ok(Some(shim_dir))
}

/// Path to the lazy `node-gyp.js` shim, exported as `npm_config_node_gyp`
/// for parity with npm/pnpm (which point it at their bundled
/// `node-gyp/bin/node-gyp.js`). Unlike [`lazy_shim_bin_dir`], this is
/// returned unconditionally — `npm_config_node_gyp` is a separate channel
/// from `PATH`, and npm/pnpm always set it even when a system node-gyp
/// exists. Writing the shim is cheap (a few tiny files) and never
/// bootstraps; the real node-gyp install is deferred until a tool runs
/// `node $npm_config_node_gyp`. Content-checked on every call (like
/// [`lazy_shim_bin_dir`]) so a shipped shim fix self-heals rather than
/// being pinned to whatever first landed in the cache — see
/// [`write_lazy_shims`] for why that check beats an unconditional
/// rewrite.
// `pub`: an embedder that spawns Node itself (nub's file runner) points
// `npm_config_node_gyp` at this shim so a `node-gyp` invocation inside the
// child resolves through the cached bootstrap.
pub fn lazy_js_shim_path() -> miette::Result<PathBuf> {
    let shim_dir = lazy_shim_dir()?;
    write_lazy_shims(&shim_dir)?;
    Ok(shim_dir.join("node-gyp.js"))
}

/// Materialize aube's cached node-gyp installation and return its executable.
///
/// Aube's lazy `node-gyp` shims invoke the current executable with the private
/// `__node-gyp-bootstrap <project-dir>` command. For a standalone aube process
/// that executable is aube itself. An embedding host must intercept that
/// command before its own argument parser, call this function, and print the
/// returned path to stdout.
///
/// The bootstrap stays fully in-process and inherits the outer project's
/// registry configuration. Aube owns the cache layout, version selection, and
/// cross-process locking; the host does not need an `aube` or `npm` executable.
pub async fn bootstrap_node_gyp(project_dir: &Path) -> miette::Result<PathBuf> {
    let bin_dir = ensure_cached(project_dir).await?;
    node_gyp_binary(&bin_dir).ok_or_else(|| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_EMBED_INSTALL_FAILED,
            "node-gyp bootstrap completed but no executable exists in {}",
            bin_dir.display()
        )
    })
}

/// The `node-gyp` shell shim: resolves the real binary through the
/// hidden `__node-gyp-bootstrap` subcommand, then execs it.
///
/// `AUBE_NODE_GYP_PROJECT_DIR` is optional (cwd fallback, matching the `.js`
/// shim below), so it is expanded defensively — under `set -u` a bare
/// `$AUBE_NODE_GYP_PROJECT_DIR` aborts with "unbound variable" on any path
/// that doesn't set it. `AUBE_NODE_GYP_EXE` is the one hard requirement, and
/// it gets an explicit message rather than an exec of the empty string. There
/// is deliberately no fallback to a bare `node-gyp`: this file *is* the
/// `node-gyp` on PATH, so resolving that name again would re-exec the shim
/// forever.
const SH_SHIM: &str = r#"#!/usr/bin/env sh
set -eu
if [ -z "${AUBE_NODE_GYP_EXE:-}" ]; then
  echo "node-gyp shim invoked outside a lifecycle script (AUBE_NODE_GYP_EXE unset)" >&2
  exit 1
fi
real="$("$AUBE_NODE_GYP_EXE" __node-gyp-bootstrap "${AUBE_NODE_GYP_PROJECT_DIR:-$PWD}")"
exec "$real" "$@"
"#;

/// `node-gyp.js`: the value of `npm_config_node_gyp`. Consumers run it
/// as `node $npm_config_node_gyp …`, so it must be a Node script (not
/// the shell `node-gyp` shim above). It resolves the real node-gyp the
/// same way, via the hidden `__node-gyp-bootstrap` subcommand, then
/// forwards argv. Falls back to a `node-gyp` on PATH when aube's env
/// markers are absent (e.g. a script spawned outside aube's wrappers).
///
/// On Windows it runs the script behind the command, which is a `.cmd`
/// there and needs a shell: a space or an `&` in the user's folder is enough
/// for cmd to look for another program. Not elsewhere, since the command
/// starts the `node` on PATH. That one can be the embedder's, which puts the
/// headers where node-gyp's arguments say, and a tool that runs this file
/// with `process.execPath`, as node-pre-gyp does, has gone past it once.
const JS_SHIM: &str = r#"#!/usr/bin/env node
"use strict";
// aube lazy node-gyp stand-in for npm_config_node_gyp. Resolves (and
// bootstraps on first use) aube's node-gyp, then forwards argv. Kept
// dependency-free; writing this file is free, the bootstrap only fires
// when something actually invokes it. Bare `require` (no `node:` prefix)
// so the shim runs under any Node the user drives, including pre-16.
const { execFileSync, spawnSync } = require("child_process");
const { join } = require("path");
const isWin = process.platform === "win32";
const args = process.argv.slice(2);
let program = isWin ? "node-gyp.cmd" : "node-gyp";
const exe = process.env.AUBE_NODE_GYP_EXE;
if (exe) {
  const dir = process.env.AUBE_NODE_GYP_PROJECT_DIR || process.cwd();
  program = execFileSync(exe, ["__node-gyp-bootstrap", dir], { encoding: "utf8" }).trim();
  if (isWin) {
    const root = join(program, "..", "..", "node-gyp");
    const { bin } = require(join(root, "package.json"));
    args.unshift(join(root, typeof bin === "string" ? bin : bin["node-gyp"]));
    program = process.execPath;
  }
}
const result = spawnSync(program, args, { stdio: "inherit", shell: isWin && !exe });
if (result.error) {
  console.error("aube: failed to run node-gyp (" + program + "): " + result.error.message);
  process.exit(1);
}
process.exit(result.status === null ? 1 : result.status);
"#;

/// The Windows `node-gyp.cmd` shim, which leaves the work to the `.js` one
/// beside it. Batch can't do it: `for /f` reads what a program prints in the
/// console's code page, so a path with an `ö` comes out wrong, and it takes
/// neither an `&` in an argument nor a program at `\\?\C:\…`, which is how
/// an embedder may spell itself.
///
/// Outside a script it says so itself. The `.js` one would look for a
/// `node-gyp` on `PATH` there, and that is this file.
#[cfg(windows)]
fn cmd_shim() -> String {
    let call = aube_linker::sys::cmd_shim_beside("node-gyp.js");
    format!(
        "@IF NOT DEFINED AUBE_NODE_GYP_EXE (ECHO node-gyp shim invoked outside a lifecycle script \
         ^(AUBE_NODE_GYP_EXE unset^)>&2 & EXIT /B 1)\r\n{call}"
    )
}

/// Write one shim, skipping the write when the file on disk already
/// matches — see [`write_lazy_shims`] for why that matters.
///
/// The comparison reads through a single open handle and takes the mode
/// from that same handle's `fstat`, so a hit costs open + fstat + read +
/// close and touches nothing. A miss (absent, stale content, or an exec
/// bit that got stripped) falls through to the original
/// atomic-write-then-chmod, which is also what repairs the file.
fn write_shim_if_stale(path: &Path, contents: &str) -> miette::Result<()> {
    if shim_is_current(path, contents) {
        return Ok(());
    }
    // `atomic_write` creates the parent dir, so the fast path above can
    // skip `create_dir_all` entirely: a matching file proves the dir.
    aube_util::fs_atomic::atomic_write(path, contents.as_bytes()).into_diagnostic()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(SHIM_MODE))
            .into_diagnostic()?;
    }
    Ok(())
}

#[cfg(unix)]
const SHIM_MODE: u32 = 0o755;

/// True when `path` already holds exactly `contents` and (on unix) is
/// still executable. Any error — missing file, permission trouble,
/// unreadable — reports "not current" so the caller rewrites it.
fn shim_is_current(path: &Path, contents: &str) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() != contents.len() as u64 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Compare only the permission bits; `st_mode` also carries the
        // file type, which `is_file` above has already vetted.
        if meta.permissions().mode() & 0o777 != SHIM_MODE {
            return false;
        }
    }
    let mut on_disk = Vec::with_capacity(contents.len());
    f.read_to_end(&mut on_disk).is_ok() && on_disk == contents.as_bytes()
}

/// Materialize the lazy shims into `shim_dir`.
///
/// Called on *every* `aube run` (twice — once for `PATH`, once for
/// `npm_config_node_gyp`) and once per dependency during install
/// lifecycle scripts, so the steady state has to be cheap. Each shim is
/// only rewritten when its on-disk copy differs, which keeps the common
/// case to a couple of small reads instead of a
/// create-dir + write-temp + rename + chmod per file per invocation.
/// Content-addressed rather than pinned, so a shipped shim fix still
/// self-heals on the first run of the new binary — the bytes change, the
/// comparison misses, and the file is rewritten.
///
/// Not writing unless the content changed also stops concurrent
/// lifecycle jobs from renaming over each other's shims, and stops the
/// interrupted-write temp files from accumulating in the cache dir.
fn write_lazy_shims(shim_dir: &Path) -> miette::Result<()> {
    write_shim_if_stale(&shim_dir.join("node-gyp"), SH_SHIM)?;
    write_shim_if_stale(&shim_dir.join("node-gyp.js"), JS_SHIM)?;
    #[cfg(windows)]
    write_shim_if_stale(&shim_dir.join("node-gyp.cmd"), &cmd_shim())?;
    Ok(())
}

/// Write the project that node-gyp is installed in.
fn write_bootstrap_project(tool_dir: &Path, project_dir: &Path) -> miette::Result<()> {
    // The scratch manifest lands in the embedder's own cache tree, so even its
    // `name` follows the active brand rather than hardcoding the engine's.
    let manifest = format!(
        r#"{{"name":"{tool}-tool-node-gyp","private":true,"dependencies":{{"node-gyp":"{SPEC}"}}}}"#,
        tool = aube_util::prog()
    );
    aube_util::fs_atomic::atomic_write(&tool_dir.join("package.json"), manifest.as_bytes())
        .into_diagnostic()?;
    // An earlier try can have left those of another project.
    let yaml_names = aube_manifest::workspace::workspace_yaml_names();
    for file in yaml_names.into_iter().chain([".npmrc"]) {
        let _ = std::fs::remove_file(tool_dir.join(file));
    }
    let root = crate::dirs::find_install_root(project_dir);
    let root = root.as_deref().unwrap_or(project_dir);
    crate::commands::scratch::take_project_config(root, tool_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aube-gyp-shim-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The shims land even though nothing created `shim_dir` first —
    /// the entry points rely on `atomic_write` for that.
    #[test]
    fn writes_shims_into_a_missing_dir() {
        let dir = tempdir().join("lazy-bin");
        write_lazy_shims(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("node-gyp")).unwrap(),
            SH_SHIM
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("node-gyp.js")).unwrap(),
            JS_SHIM
        );
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// The point of the change: a second call with the content already
    /// in place must not touch the files.
    #[test]
    fn repeat_calls_do_not_rewrite() {
        let dir = tempdir().join("lazy-bin");
        write_lazy_shims(&dir).unwrap();
        let sh = dir.join("node-gyp");
        let js = dir.join("node-gyp.js");
        let before = (
            std::fs::metadata(&sh).unwrap().modified().unwrap(),
            std::fs::metadata(&js).unwrap().modified().unwrap(),
        );
        assert!(shim_is_current(&sh, SH_SHIM));
        assert!(shim_is_current(&js, JS_SHIM));

        write_lazy_shims(&dir).unwrap();

        let after = (
            std::fs::metadata(&sh).unwrap().modified().unwrap(),
            std::fs::metadata(&js).unwrap().modified().unwrap(),
        );
        assert_eq!(before, after, "shims were rewritten despite matching bytes");
        // No temp files left behind either.
        let strays: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(strays.is_empty(), "left temp files behind: {strays:?}");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// Self-heal: a shim whose bytes drifted (an older aube shipped
    /// different content) is rewritten rather than pinned.
    #[test]
    fn stale_content_is_rewritten() {
        let dir = tempdir().join("lazy-bin");
        write_lazy_shims(&dir).unwrap();
        let sh = dir.join("node-gyp");
        std::fs::write(&sh, "#!/usr/bin/env sh\necho from an older aube\n").unwrap();
        assert!(!shim_is_current(&sh, SH_SHIM));

        write_lazy_shims(&dir).unwrap();

        assert_eq!(std::fs::read_to_string(&sh).unwrap(), SH_SHIM);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// Same-length-but-different content must not slip through the
    /// length pre-check.
    #[test]
    fn same_length_different_bytes_is_not_current() {
        let dir = tempdir().join("lazy-bin");
        write_lazy_shims(&dir).unwrap();
        let sh = dir.join("node-gyp");
        let mut drifted = SH_SHIM.as_bytes().to_vec();
        *drifted.last_mut().unwrap() = b' ';
        std::fs::write(&sh, &drifted).unwrap();
        assert_eq!(drifted.len(), SH_SHIM.len());
        assert!(!shim_is_current(&sh, SH_SHIM));

        write_lazy_shims(&dir).unwrap();

        assert_eq!(std::fs::read_to_string(&sh).unwrap(), SH_SHIM);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// All projects share it, so it takes how a project gets its packages and nothing of where
    /// they go. A failed install can have left another project's files.
    #[test]
    fn the_install_takes_the_registries_of_the_workspace_that_needs_it() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("workspace/package.json", "{}");
        write("workspace/a/package.json", "{}");
        let yaml = "minimumReleaseAge: 5\n";
        let members = "packages: [a]\nmodulesDir: modules\n";
        write("workspace/pnpm-workspace.yaml", &format!("{members}{yaml}"));
        let npmrc = "registry=https://npm.acme.test/\n";
        write("workspace/.npmrc", &format!("{npmrc}modules-dir=modules\n"));
        write("bare/package.json", "{}");

        let tool_dir = dir.path().join("tool");
        std::fs::create_dir(&tool_dir).unwrap();
        let taken_from = |project: &str| {
            write_bootstrap_project(&tool_dir, &dir.path().join(project)).unwrap();
            let files = std::fs::read_dir(&tool_dir).unwrap();
            let files = files.map(|file| file.unwrap().path());
            let files = files.filter(|file| !file.ends_with("package.json"));
            let mut texts: Vec<_> = files
                .map(|file| std::fs::read_to_string(file).unwrap())
                .collect();
            texts.sort();
            texts
        };
        assert_eq!(taken_from("workspace/a"), [yaml, npmrc]);
        assert!(taken_from("bare").is_empty());
    }

    #[test]
    fn missing_file_is_not_current() {
        let dir = tempdir();
        assert!(!shim_is_current(&dir.join("nope"), SH_SHIM));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A shim that lost its exec bit is still repaired — the mode is
    /// part of "current", not just the bytes.
    #[cfg(unix)]
    #[test]
    fn stripped_exec_bit_is_restored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().join("lazy-bin");
        write_lazy_shims(&dir).unwrap();
        let sh = dir.join("node-gyp");
        assert_eq!(
            std::fs::metadata(&sh).unwrap().permissions().mode() & 0o777,
            SHIM_MODE
        );
        std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!shim_is_current(&sh, SH_SHIM));

        write_lazy_shims(&dir).unwrap();

        assert_eq!(
            std::fs::metadata(&sh).unwrap().permissions().mode() & 0o777,
            SHIM_MODE
        );
        assert_eq!(std::fs::read_to_string(&sh).unwrap(), SH_SHIM);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// A directory sitting where the shim belongs must not read as
    /// current (and must not panic).
    #[test]
    fn directory_in_the_way_is_not_current() {
        let dir = tempdir();
        let path = dir.join("node-gyp");
        std::fs::create_dir_all(&path).unwrap();
        assert!(!shim_is_current(&path, SH_SHIM));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn resolves_exe_only_cache() {
        let dir = tempdir();
        let exe = dir.join("node-gyp.exe");
        std::fs::write(&exe, b"").unwrap();

        assert_eq!(node_gyp_binary(&dir), Some(exe.clone()));
        assert!(exe.is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn live_decoded_wrapper_wins_over_an_earlier_stale_wrapper() {
        let dir = tempdir();
        let target = dir.join("target/node-gyp.js");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        aube_linker::create_bin_shim(
            &dir,
            "node-gyp",
            &target,
            aube_linker::BinShimOptions::default(),
        )
        .unwrap();
        std::fs::remove_file(target).unwrap();
        let live_target = dir.join("live.js");
        std::fs::write(&live_target, "#!/usr/bin/env node\n").unwrap();
        let shell_wrapper = dir.join("node-gyp");
        std::fs::write(
            &shell_wrapper,
            format!(
                "#!/bin/sh\n{}live.js\n",
                aube_linker::sys::POSIX_SHIM_MARKER_PREFIX
            ),
        )
        .unwrap();

        assert_eq!(cached_node_gyp_binary(&dir), Some(shell_wrapper));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cached_wrapper_requires_its_target() {
        let dir = tempdir();
        let bin_dir = dir.join("node_modules/.bin");
        let target = dir.join("node_modules/node-gyp/bin/node-gyp.js");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        aube_linker::create_bin_shim(
            &bin_dir,
            "node-gyp",
            &target,
            aube_linker::BinShimOptions {
                prefer_symlinked_executables: Some(false),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(node_gyp_bin_exists(&bin_dir));
        assert!(cached_node_gyp_binary(&bin_dir).is_some());

        std::fs::remove_file(target).unwrap();
        assert!(
            node_gyp_bin_exists(&bin_dir),
            "the wrapper itself should still exist"
        );
        assert!(cached_node_gyp_binary(&bin_dir).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
