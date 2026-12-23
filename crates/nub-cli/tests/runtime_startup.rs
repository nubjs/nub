//! The preload's hooks keep working after user code has altered the intrinsics
//! they might lean on.

mod scratch;

use std::path::{Path, PathBuf};

fn repo_file(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel)
        .canonicalize()
        .unwrap()
}

fn node_version() -> String {
    let out = scratch::command("node")
        .args(["-p", "process.versions.node"])
        .output()
        .expect("failed to spawn node");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A script that deletes `Array.prototype[Symbol.iterator]` and then imports still
/// gets its module. The load hook scans every result for a pending runtime V8 flag
/// while any is armed, and a scan that spread its list threw on the deleted
/// iterator and failed the import. The launcher arms the only such flag from Node
/// 26.4, so this drives the preload under plain `node` and arms it by hand, stamped
/// with this Node's version as the launcher would; the fixture uses no `import
/// defer`, so the flag is scanned for and never turned on. The compat tier runs its
/// hooks in a loader worker with intrinsics of its own, so only the fast tier can
/// reach the failure.
#[test]
fn load_hook_survives_a_deleted_array_iterator() {
    let f = repo_file("tests/fixtures/runtime-startup/delete-array-iterator.js");
    let output = scratch::command("node")
        .arg("--require")
        .arg(repo_file("runtime/preload.cjs"))
        .arg(&f)
        .current_dir(f.parent().unwrap())
        .env(
            "__NUB_RUNTIME_V8_FLAGS",
            format!("{} --js-defer-import-eval", node_version()),
        )
        .output()
        .expect("failed to spawn node");
    assert!(
        output.status.success(),
        "node exited {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        r#"{"ok":true}"#
    );
}

/// With require(esm) off, both `--require` entries still compile TypeScript: each loads
/// its transform core as CommonJS rather than giving up the hooks. Where Node has sync
/// hooks, a shim required first deletes `module.register()` so any Node in the matrix
/// can stand in for Node 28, which removed it, and neither entry may need it there.
#[test]
fn preloads_compile_typescript_without_require_esm() {
    let major: u32 = node_version().split('.').next().unwrap().parse().unwrap();
    if major < 22 {
        eprintln!("skipping: Node {major} predates --no-experimental-require-module");
        return;
    }
    let sync_hooks = scratch::command("node")
        .args(["-p", "typeof require('node:module').registerHooks"])
        .output()
        .expect("failed to spawn node");
    let sync_hooks = String::from_utf8_lossy(&sync_hooks.stdout).trim() == "function";
    let entry = repo_file("tests/fixtures/runtime-startup/enum.ts");
    for preload in ["runtime/preload.cjs", "runtime/loader-register.cjs"] {
        let mut command = scratch::command("node");
        command.arg("--no-experimental-require-module");
        if sync_hooks {
            command.arg("--require").arg(repo_file(
                "tests/fixtures/runtime-startup/no-module-register.cjs",
            ));
        }
        let output = command
            .arg("--require")
            .arg(repo_file(preload))
            .arg(&entry)
            .current_dir(entry.parent().unwrap())
            .env_remove("NODE_OPTIONS")
            .output()
            .expect("failed to spawn node");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{preload}: node exited {:?}\nstderr: {stderr}",
            output.status
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            r#"{"ok":true}"#,
            "{preload}: stderr: {stderr}"
        );
    }
}
