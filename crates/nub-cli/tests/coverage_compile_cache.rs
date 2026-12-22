//! A process collecting V8 coverage runs without Nub's default compile cache, whose
//! warm bytecode changes the counts V8 reports, so a module's coverage matches the
//! host `node`'s. Two such processes start outside Nub's own spawn of the program:
//! a child the program spawns itself, as c8 does, and one a `nub run` script starts.
//! A child that collects no coverage keeps the cache.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

const LIB: &str = "export function a(x) {\n  if (x > 0) return \"pos\";\n  return \"neg\";\n}\nexport function b() {\n  return \"b\";\n}\n";
const RUN: &str = "import { a } from \"./lib.mjs\";\nconsole.log(a(1));\n";
const SPAWN: &str = "import { spawnSync } from \"node:child_process\";\n\
    const env = { ...process.env, NODE_V8_COVERAGE: process.env.COV_DIR };\n\
    const r = spawnSync(process.execPath, [\"run.mjs\"], { stdio: \"inherit\", env });\n\
    process.exitCode = r.status;\n";
const CACHE_DIR: &str = "import module from \"node:module\";\n\
    const known = typeof module.getCompileCacheDir === \"function\";\n\
    console.log(known ? String(module.getCompileCacheDir()) : \"n/a\");\n";
const SPAWN_CACHE_DIR: &str = "import { spawnSync } from \"node:child_process\";\n\
    const r = spawnSync(process.execPath, [\"cache-dir.mjs\"], { encoding: \"utf8\" });\n\
    process.stdout.write(r.stdout);\n\
    process.exitCode = r.status;\n";

/// `lib.mjs`'s functions with their ranges and counts, from the coverage V8 wrote.
fn lib_coverage(cov: &Path) -> String {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(cov).unwrap() {
        let report: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap()).unwrap();
        for script in report["result"].as_array().unwrap() {
            if !script["url"].as_str().unwrap().ends_with("/lib.mjs") {
                continue;
            }
            for function in script["functions"].as_array().unwrap() {
                let ranges: Vec<String> = function["ranges"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| format!("{}-{}x{}", r["startOffset"], r["endOffset"], r["count"]))
                    .collect();
                found.push(format!("{}:{}", function["functionName"], ranges.join("/")));
            }
        }
    }
    std::fs::remove_dir_all(cov).unwrap();
    assert!(!found.is_empty(), "no coverage for lib.mjs");
    found.join(" ")
}

#[test]
fn coverage_children_count_like_the_host_node_after_a_warm_run() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("project");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.mjs"), LIB).unwrap();
    std::fs::write(dir.join("run.mjs"), RUN).unwrap();
    std::fs::write(dir.join("spawn.mjs"), SPAWN).unwrap();
    std::fs::write(dir.join("cache-dir.mjs"), CACHE_DIR).unwrap();
    std::fs::write(dir.join("spawn-cache-dir.mjs"), SPAWN_CACHE_DIR).unwrap();
    std::fs::write(
        dir.join("package.json"),
        "{ \"scripts\": { \"cov\": \"NODE_V8_COVERAGE=$COV_DIR node run.mjs\" } }\n",
    )
    .unwrap();
    let cov = temp.path().join("cov");
    let run = |program: &str, args: &[&str]| {
        let output = Command::new(program)
            .args(args)
            .current_dir(&dir)
            .env("COV_DIR", &cov)
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_COMPILE_CACHE")
            .env_remove("NODE_DISABLE_COMPILE_CACHE")
            .env_remove("NODE_V8_COVERAGE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let nub = env!("CARGO_BIN_EXE_nub");

    run("node", &["spawn.mjs"]);
    let expected = lib_coverage(&cov);

    // Fills Nub's default compile cache with both modules.
    run(nub, &["run.mjs"]);
    run(nub, &["spawn.mjs"]);
    assert_eq!(lib_coverage(&cov), expected, "a child the program spawns");
    run(nub, &["run", "cov"]);
    assert_eq!(
        lib_coverage(&cov),
        expected,
        "a child a `nub run` script starts"
    );

    let cache_dir = run(nub, &["cache-dir.mjs"]);
    assert!(
        cache_dir == "n/a" || cache_dir.contains("v8-compile-cache"),
        "Nub's default compile cache: {cache_dir}"
    );
    assert_eq!(
        run(nub, &["spawn-cache-dir.mjs"]),
        cache_dir,
        "a child collecting no coverage"
    );
}
