//! Programs that ran before `"module": "commonjs"` compiled TypeScript to CommonJS
//! still run, and print what they printed then, or what plain Node prints where the
//! two differed. One case per program in tests/ts-commonjs/regressions.json: its
//! files, its command line and its output, run under `nub` and (on Unix) the
//! standalone loader, on the Node on `PATH` and each pinned Node CI installs.
//!
//! A case may name a Node range (`since`, `before`), expect another output below a Node
//! version (`older`: where Nub's hooks run in a loader worker, a `"module": "commonjs"`
//! file runs as an ES module and prints what it printed then), say what it does where
//! its `--import` puts Nub's hooks in a loader worker (`worker`: another output, or `true`
//! or `false` to run only there or only elsewhere), need `require()` of an ES module
//! (`requireEsm`), compare only the lines containing `grep`, carry a second
//! command line over the same files (`also`), link directories (`links`, Unix only), name
//! the standalone loader's entry (`loader`, preloaded with `--require` when it is a
//! `.cjs` file), set environment variables (`env`), opt out of the standalone loader or
//! Windows, or name the extra pinned Nodes it also runs on (`nodes`): a release whose
//! own behavior one case is about runs that case alone.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A Node to run on: its directory (`None` for the one on `PATH`), its version, and
/// whether its `require()` loads ES modules.
struct Leg {
    name: String,
    dir: Option<PathBuf>,
    version: (u32, u32, u32),
    require_esm: bool,
    /// Runs only the cases whose `nodes` name it.
    extra: bool,
}

fn parse_version(text: &str) -> (u32, u32, u32) {
    let mut parts = text
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// Whether another `--import` puts Nub's hooks in a loader worker on this Node: below
/// 24.12, and on 25.0 to 25.1, where a `registerHooks` hook can't run beside a
/// `module.register()` one (`nodeHookComposeBroken` in runtime/preload-common.cjs).
fn worker_beside_import(version: (u32, u32, u32)) -> bool {
    version < (24, 12, 0) || ((25, 0, 0)..(25, 2, 0)).contains(&version)
}

fn path_with(dir: Option<&Path>) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = dir.into_iter().map(Path::to_path_buf).collect();
    dirs.extend(std::env::split_paths(&path));
    std::env::join_paths(dirs).unwrap()
}

fn leg(name: &str, dir: Option<PathBuf>, extra: bool) -> Leg {
    let node = dir
        .as_ref()
        .map_or(PathBuf::from("node"), |d| d.join("node"));
    let out = Command::new(node)
        .args([
            "-p",
            "process.versions.node + ' ' + (process.features.require_module === true)",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let (version, require_esm) = text.trim().split_once(' ').unwrap();
    Leg {
        name: name.to_string(),
        dir,
        version: parse_version(version),
        require_esm: require_esm == "true",
        extra,
    }
}

fn legs() -> Vec<Leg> {
    let mut legs = vec![leg("PATH node", None, false)];
    for (key, extra) in [
        ("TEST_NODE_BIN_20_11_0", false),
        ("TEST_NODE_BIN_22_13_0", false),
        ("TEST_NODE_BIN_22_15_0", false),
        ("TEST_NODE_BIN_26_5_0", false),
        ("TEST_NODE_BIN_24_2_0", true),
        ("TEST_NODE_BIN_24_8_0", true),
    ] {
        match std::env::var_os(key) {
            Some(dir) => legs.push(leg(key, Some(PathBuf::from(dir)), extra)),
            None => eprintln!("skipping the {key} leg: it is not set"),
        }
    }
    legs
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn slurp<R: std::io::Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// stdout, stderr and the exit code, or `None` for one the deadline killed: a
/// program that should exit and keeps serving is one of the cases.
fn run(command: &mut Command) -> (String, String, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = slurp(child.stdout.take().unwrap());
    let stderr = slurp(child.stderr.take().unwrap());
    let started = Instant::now();
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if started.elapsed() > Duration::from_secs(60) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    #[cfg(unix)]
    // SAFETY: the child leads its own process group, so this names only its processes.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    let _ = child.wait();
    (stdout.join().unwrap(), stderr.join().unwrap(), code)
}

struct Job<'c> {
    label: String,
    case: &'c Value,
    leg: &'c Leg,
    standalone: bool,
    args: Vec<String>,
    expected: String,
    root: PathBuf,
}

/// The difference, or `None` when the run printed what was expected and exited 0.
fn check(job: &Job<'_>) -> Option<String> {
    for (name, body) in job.case["files"].as_object().unwrap() {
        write(&job.root, name, body.as_str().unwrap());
    }
    #[cfg(unix)]
    if let Some(links) = job.case["links"].as_object() {
        for (link, target) in links {
            let at = job.root.join(link);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target.as_str().unwrap(), at).unwrap();
        }
    }
    let mut command = if job.standalone {
        let node = job
            .leg
            .dir
            .as_ref()
            .map_or(PathBuf::from("node"), |d| d.join("node"));
        let mut command = Command::new(node);
        let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
        let loader = job.case["loader"].as_str().unwrap_or("loader-register.mjs");
        let flag = if loader.ends_with(".cjs") {
            "require"
        } else {
            "import"
        };
        command.arg(format!("--{flag}={}/{loader}", runtime.display()));
        command
    } else {
        Command::new(env!("CARGO_BIN_EXE_nub"))
    };
    command
        .args(&job.args)
        .current_dir(&job.root)
        .env("PATH", path_with(job.leg.dir.as_deref()))
        .env("XDG_CACHE_HOME", job.root.join(".cache"))
        .env("PORT", "0")
        .env_remove("NODE_COMPAT")
        .env_remove("NODE_OPTIONS")
        .env_remove("__NUB_RUNTIME_CONFIG")
        .env_remove("__NUB_TSCONFIG_REPORTED");
    if let Some(env) = job.case["env"].as_object() {
        for (key, value) in env {
            command.env(key, value.as_str().unwrap());
        }
    }
    let (stdout, stderr, code) = run(&mut command);
    let mut got = stdout.trim().replace("\r\n", "\n");
    if let Some(needle) = job.case["grep"].as_str() {
        got = got
            .lines()
            .filter(|line| line.contains(needle))
            .map(|line| {
                let line = line.trim_start_matches(['#', 'ℹ', ' ']);
                line.split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if code == Some(0) && got == job.expected {
        return None;
    }
    Some(format!(
        "--- {} (exit {code:?})\n  want: {:?}\n  got:  {got:?}\n{stderr}",
        job.label, job.expected
    ))
}

#[test]
fn programs_that_ran_before_the_commonjs_emit_still_run() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/ts-commonjs/regressions.json");
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    let legs = legs();
    let dir = tempfile::tempdir().unwrap();

    let mut jobs = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let name = case["name"].as_str().unwrap();
        if cfg!(windows) && (case["windows"] == false || case.get("links").is_some()) {
            continue;
        }
        let mut commands = vec![(case["args"].clone(), case["stdout"].clone())];
        if let Some(also) = case["also"].as_array() {
            commands.push((also[0].clone(), also[1].clone()));
        }
        for (l, leg) in legs.iter().enumerate() {
            let at_least = |key: &str| {
                case[key]
                    .as_str()
                    .is_none_or(|v| leg.version >= parse_version(v))
            };
            let below = case["before"]
                .as_str()
                .is_none_or(|v| leg.version < parse_version(v));
            let named = case["nodes"].as_array().is_some_and(|nodes| {
                nodes
                    .iter()
                    .any(|v| v.as_str().map(parse_version) == Some(leg.version))
            });
            let worker = worker_beside_import(leg.version);
            if !at_least("since")
                || !below
                || (case["requireEsm"] == true && !leg.require_esm)
                || (leg.extra && !named)
                || case["worker"].as_bool().is_some_and(|only| only != worker)
            {
                continue;
            }
            let older = match &case["worker"] {
                Value::String(_) if worker => Some(case["worker"].clone()),
                _ => case["older"]
                    .as_array()
                    .filter(|older| leg.version < parse_version(older[0].as_str().unwrap()))
                    .map(|older| older[1].clone()),
            };
            let mut runners = vec![false];
            if cfg!(unix) && case["standalone"] != false {
                runners.push(true);
            }
            for standalone in runners {
                for (k, (args, expected)) in commands.iter().enumerate() {
                    let expected = match (k, &older) {
                        (0, Some(older)) => older,
                        _ => expected,
                    };
                    let args: Vec<String> = args
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| a.as_str().unwrap().to_string())
                        .collect();
                    let runner = if standalone { "standalone" } else { "nub" };
                    jobs.push(Job {
                        label: format!(
                            "{name} [{} {}, {runner}, `{}`]",
                            leg.name,
                            {
                                let (a, b, c) = leg.version;
                                format!("{a}.{b}.{c}")
                            },
                            args.join(" ")
                        ),
                        case,
                        leg,
                        standalone,
                        args,
                        expected: expected.as_str().unwrap().to_string(),
                        root: dir.path().join(format!("{i}-{l}-{runner}-{k}")),
                    });
                }
            }
        }
    }

    // Each run is a Node process of its own; eight at a time.
    let failures: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .chunks(jobs.len().div_ceil(8))
            .map(|chunk| scope.spawn(move || chunk.iter().filter_map(check).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    assert!(
        failures.is_empty(),
        "{} of {} runs differ:\n{}",
        failures.len(),
        jobs.len(),
        failures.join("\n")
    );
}
