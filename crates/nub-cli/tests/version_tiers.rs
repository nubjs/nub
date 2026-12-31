//! End-to-end tier behavior: exercise `nub` against specific Node binaries
//! discovered via PATH, asserting the contract from
//! `internal/research/supported-node-versions.md`:
//!
//! - **Compat tier (18.19 – 22.14):** runs silently, full feature surface
//!   works (TS executes, stdout is clean, stderr stays empty — no
//!   user-visible distinction from the fast path).
//! - **Hard-error tier (≤ 18.18):** stderr carries the canonical refusal text
//!   including the upgrade-or-fall-back guidance, non-zero exit, no Node spawn.
//!
//! These tests are gated on the presence of a real installed Node at the
//! exact version under test (resolved via nvm layout). When the version is
//! absent locally the test is skipped, not failed — they are a local + CI
//! signal, not a hard build-time dependency. CI installs the matrix via
//! `actions/setup-node`, so the gating only hides them on developer
//! machines that don't have the full nvm matrix.

mod scratch;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn fixtures_dir() -> PathBuf {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    Path::new(&manifest).join("../../tests/fixtures")
}

/// Locate a `bin/` directory containing a `node` binary that reports the
/// requested version. Looks first in `$TEST_NODE_BIN_<MAJOR>_<MINOR>_<PATCH>`
/// (set by `tests/lib/side-nodes.sh`, on CI and the builder) and
/// then falls back to the standard nvm layout under `$NVM_DIR` /
/// `$HOME/.nvm`. Returns `None` when the version isn't installed — the
/// caller skips the test in that case, except under `TEST_NODE_BIN_REQUIRED`,
/// where a missing version panics.
///
/// The env var deliberately does NOT use the `NUB_*` prefix (brand-boundary
/// rule applies even to test-only knobs). It is set by CI, read by this
/// test binary only, and never touches the `nub` runtime's process env.
fn find_node_bin_dir(want: (u32, u32, u32)) -> Option<PathBuf> {
    let (maj, min, pat) = want;

    // CI override: a pre-installed Node whose bin dir is named by env.
    let override_key = format!("TEST_NODE_BIN_{maj}_{min}_{pat}");
    if let Ok(dir) = std::env::var(&override_key) {
        let p = PathBuf::from(dir);
        if verify_node_version(&p, want) {
            return Some(p);
        }
    }

    let nvm_dir = std::env::var_os("NVM_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".nvm")))?;
    let candidate = nvm_dir
        .join("versions/node")
        .join(format!("v{maj}.{min}.{pat}"))
        .join("bin");
    if verify_node_version(&candidate, want) {
        Some(candidate)
    } else {
        // tests/lib/side-nodes.sh sets this once it has installed every version this
        // file asks for. A version it lacks then fails instead of skipping green,
        // which is how four tests went unexercised on CI.
        assert!(
            std::env::var_os("TEST_NODE_BIN_REQUIRED").is_none(),
            "Node {maj}.{min}.{pat} is not installed but TEST_NODE_BIN_REQUIRED is set: \
             add it to tests/lib/side-nodes.sh"
        );
        None
    }
}

fn home_dir() -> Option<PathBuf> {
    // Test-only home lookup — std::env::home_dir is deprecated, but for a test
    // we just need $HOME / %USERPROFILE%, no symlink resolution needed.
    if cfg!(windows) {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn verify_node_version(bin_dir: &Path, want: (u32, u32, u32)) -> bool {
    let node = bin_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    if !node.is_file() {
        return false;
    }
    let Ok(output) = scratch::command(&node).arg("--version").output() else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("v{}.{}.{}", want.0, want.1, want.2);
    stdout.trim() == expected
}

/// Run `nub` with PATH pointing at the chosen Node bin dir, so that
/// discovery picks up the exact requested version. Returns `None` when
/// the version isn't installed (test skip).
fn run_nub_against_node(
    want: (u32, u32, u32),
    fixture: &str,
    file: &str,
) -> Option<(String, String, i32)> {
    let bin_dir = find_node_bin_dir(want)?;
    let fixture_path = fixtures_dir().join(fixture);

    // Prepend the chosen bin dir to PATH. Discovery walks PATH in order
    // and stops at the first `node`, so the chosen version wins even if
    // a different Node is also installed on the inherited PATH.
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir];
    paths.extend(std::env::split_paths(&existing));
    let new_path = std::env::join_paths(paths).expect("join PATH");

    let output = scratch::nub()
        .arg(fixture_path.join(file))
        .current_dir(&fixture_path)
        .env("PATH", new_path)
        .output()
        .expect("failed to spawn nub");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let code = output.status.code().unwrap_or(-1);
    Some((stdout, stderr, code))
}

/// `run_nub_against_node` for an invocation with Node flags ahead of the file, and
/// bounded by a deadline: the failure this exists to catch is a process that never
/// exits, which `Output` alone would wait on forever. The exit code is `None` when
/// the deadline killed it.
fn run_nub_args_against_node(
    want: (u32, u32, u32),
    fixture: &str,
    args: &[&str],
    deadline: Duration,
) -> Option<(String, String, Option<i32>)> {
    let bin_dir = find_node_bin_dir(want)?;
    let fixture_path = fixtures_dir().join(fixture);
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir];
    paths.extend(std::env::split_paths(&existing));
    let new_path = std::env::join_paths(paths).expect("join PATH");

    // `PORT=0`, as for a server: when the defect under test is a run that serves where
    // it should exit, the listener takes a free port rather than a shared default.
    let mut command = scratch::nub();
    command
        .args(args)
        .current_dir(&fixture_path)
        .env("PATH", new_path)
        .env("PORT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_in_own_group(&mut command);
    // Both pipes drain on their own threads, so a chatty child can neither block
    // nor be blocked by the wait below.
    let stdout = slurp(child.stdout.take().unwrap());
    let stderr = slurp(child.stderr.take().unwrap());
    let started = Instant::now();
    let code = loop {
        if let Some(status) = child.try_wait().expect("wait on nub") {
            break status.code();
        }
        if started.elapsed() > deadline {
            kill_group(&mut child);
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Whatever the leader left behind holds the pipes open, so the readers below
    // would wait on it too.
    kill_group(&mut child);
    Some((stdout.join().unwrap(), stderr.join().unwrap(), code))
}

/// Like `run_nub_args_against_node` for a process that is not expected to exit — a
/// server. Waits for a stderr line containing `needle` (or the deadline), hands that
/// line to `ready` while the process is still up, kills it, and returns what `ready`
/// made of it (`None` when the line never came) beside everything stdout said.
fn run_nub_args_until<T>(
    want: (u32, u32, u32),
    fixture: &str,
    args: &[&str],
    needle: &str,
    deadline: Duration,
    ready: impl FnOnce(&str) -> T,
) -> Option<(Option<T>, String)> {
    run_nub_args_until_with_env(want, fixture, args, &[], needle, deadline, ready)
}

fn run_nub_args_until_with_env<T>(
    want: (u32, u32, u32),
    fixture: &str,
    args: &[&str],
    env: &[(&str, &str)],
    needle: &str,
    deadline: Duration,
    ready: impl FnOnce(&str) -> T,
) -> Option<(Option<T>, String)> {
    let bin_dir = find_node_bin_dir(want)?;
    let fixture_path = fixtures_dir().join(fixture);
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir];
    paths.extend(std::env::split_paths(&existing));
    let new_path = std::env::join_paths(paths).expect("join PATH");

    let mut command = scratch::nub();
    command
        .args(args)
        .current_dir(&fixture_path)
        .env("PATH", new_path)
        .env("PORT", "0")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_in_own_group(&mut command);
    let stdout = slurp(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let started = Instant::now();
    let seen = loop {
        let left = deadline.saturating_sub(started.elapsed());
        match rx.recv_timeout(left) {
            Ok(line) if line.contains(needle) => break Some(ready(&line)),
            Ok(_) => continue,
            Err(_) => break None,
        }
    };
    kill_group(&mut child);
    Some((seen, stdout.join().unwrap()))
}

/// Spawn `command` as the leader of a fresh process group, so [`kill_group`] reaches
/// every process the run started, however deep — a run that recurses included.
fn spawn_in_own_group(command: &mut Command) -> std::process::Child {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    command.spawn().expect("failed to spawn nub")
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    // SAFETY: `spawn_in_own_group` made the child the leader of its own group, so a
    // negative pid names only that run's processes.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    let _ = child.wait();
}

/// One `GET /` against the server a `Listening on http://<host>:<port>` line
/// announced, as a body. Raw sockets, like the fetch-handler suite: no client crate.
fn get_root(listening: &str) -> String {
    use std::io::{Read as _, Write as _};
    let authority = listening
        .trim()
        .strip_prefix("Listening on http://")
        .unwrap_or_else(|| panic!("not a listening line: {listening:?}"));
    let (host, port) = authority.rsplit_once(':').unwrap();
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let mut stream = std::net::TcpStream::connect((host, port.parse::<u16>().unwrap())).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let raw = String::from_utf8_lossy(&raw);
    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    // A short body arrives chunked from node:http; strip the one chunk's framing.
    let body = body.trim_end_matches("0\r\n\r\n").trim_end();
    match body.split_once("\r\n") {
        Some((size, rest)) if usize::from_str_radix(size, 16).is_ok() => rest.to_string(),
        _ => body.to_string(),
    }
}

fn slurp<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Node 22.13.0 is the compat-tier representative: above the 18.19 floor,
/// below the 22.15 fast-path floor. The contract: TS still transpiles and
/// runs to completion *silently* — no compat-mode notice on stderr. The
/// two augmentation tiers are an internal mechanism distinction with no
/// user-visible difference. See internal/research/supported-node-versions.md
/// for the rationale on dropping the notice.
#[test]
fn compat_tier_runs_ts_silently() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "version-verify", "hello.ts")
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or install via nvm)"
        );
        return;
    };

    assert_eq!(code, 0, "compat-tier run must succeed: stderr={stderr}");

    // Stdout: the fixture transpiled + ran. The greet() output is the
    // canonical proof that TS reached the runtime (arrow fn + type
    // annotation stripped; `import` resolved).
    assert!(
        stdout.contains("hello, nub"),
        "ts must transpile + run on compat tier: stdout={stdout:?}"
    );

    // Stderr: no notice. The earlier design fired a permanent
    // "Nub running in compatibility mode on Node <ver>..." line on every
    // invocation; that was removed 2026-05-29. Regression-guard against
    // it returning.
    assert!(
        !stderr.contains("running in compatibility mode"),
        "compat-mode notice must NOT fire (dropped 2026-05-29): stderr={stderr:?}"
    );
    assert!(
        !stderr.contains("compatibility mode"),
        "no 'compatibility mode' phrasing should appear on stderr: stderr={stderr:?}"
    );
}

/// Import Text on the COMPAT tier (async `module.register` loader worker). The
/// feature is served by a load-hook branch that exists in BOTH tier entrypoints
/// (`preload.cjs`'s sync `registerHooks` and `preload-async-hooks.mjs`'s async
/// worker); the `integration.rs` cases run on the host's fast-tier Node, so this
/// pins the async path a modern host would otherwise mask. Node 22.13.0 is the
/// compat-tier representative (>18.20 so `with {}` parses, <22.15 so the async
/// worker is used).
#[test]
fn import_text_works_on_compat_tier() {
    let Some((stdout, stderr, code)) = run_nub_against_node((22, 13, 0), "import-text", "main.ts")
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
        );
        return;
    };
    assert_eq!(
        code, 0,
        "compat-tier import-text must succeed: stderr={stderr}"
    );
    assert!(
        stdout.contains(r##"md:"# Release notes\n\n- first\n- second\n""##),
        "compat tier: .md read as text via the async loader worker: stdout={stdout:?}"
    );
    assert!(
        stdout.contains("yaml-is-string:true") && stdout.contains("json-is-string:true"),
        "compat tier: the attribute wins over data-loader parsing on the async path: stdout={stdout:?}"
    );
}

/// What `data-loaders-require/main.cjs` prints when every document parses.
const DATA_REQUIRE_LINES: [&str; 6] = [
    r#"yaml:{"host":"example.test","port":8080}"#,
    r#"toml:{"title":"from toml"}"#,
    r#"jsonc:{"ok":true}"#,
    r#"txt:"plain text body\n""#,
    // A null-parsing document reads as `undefined`, matching what `loadData`
    // emits for the ESM path — reporting `null` here would give one file two
    // answers depending on how it was loaded.
    "empty-yaml:undefined",
    "null-json5:undefined",
];

/// Data-format `require()` on the COMPAT tier — the CJS twin of the `import`
/// coverage next door, and the case that had none.
///
/// Below the require(esm) floor a data file is served by the classic
/// `require.extensions` shim, not the load hook. Nub registered handlers only for
/// the TS family, so `findLongestRegisteredExtension` fell through to `.js` and
/// compiled the document AS JavaScript: `host: example.test` is a valid labeled
/// statement, so `require("./config.yaml")` returned `{}` — a silent wrong
/// answer, not an error. Every other data-loader fixture is a `main.ts` entered
/// through `import`, which is exactly why nothing caught it.
///
/// Asserts the parsed VALUES, so a handler that resolves but yields an empty
/// module fails here instead of passing on a zero exit.
#[test]
fn data_formats_load_through_require_on_the_compat_tier() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "data-loaders-require", "main.cjs")
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
        );
        return;
    };
    assert_eq!(
        code, 0,
        "compat-tier data require() must succeed: stderr={stderr}"
    );
    for expected in DATA_REQUIRE_LINES {
        assert!(
            stdout.contains(expected),
            "compat tier require() must parse the document, not compile it as JS \
             (missing {expected:?}): stdout={stdout:?}"
        );
    }
}

/// Data-format `require()` on the fast tier with require(esm) turned off. The load
/// hook's data module is an ES module, which `require()` can't load there, so the
/// hook answers `require()` with the document as CommonJS instead.
#[test]
fn data_formats_load_through_require_with_require_esm_off() {
    for want in [(22, 15, 0), (26, 5, 0)] {
        let Some((stdout, stderr, code)) = run_nub_args_against_node(
            want,
            "data-loaders-require",
            &["--no-experimental-require-module", "main.cjs"],
            Duration::from_secs(60),
        ) else {
            eprintln!("skipping: Node {want:?} not installed");
            continue;
        };
        assert_eq!(code, Some(0), "Node {want:?}: stderr={stderr}");
        for expected in DATA_REQUIRE_LINES {
            assert!(
                stdout.contains(expected),
                "Node {want:?}: missing {expected:?}: stdout={stdout:?}"
            );
        }
    }
}

/// The compat tier's twin of `data_formats_keep_values_json_cannot_carry`: the
/// ESM path runs in the loader worker and `require()` through the classic
/// extension shim, both on the same emitted literal.
#[test]
fn data_formats_keep_values_json_cannot_carry_on_the_compat_tier() {
    let expected =
        std::fs::read_to_string(fixtures_dir().join("data-loaders-fidelity/expected.txt"))
            .expect("read expected.txt");
    for entry in ["import.mjs", "require.cjs"] {
        let Some((stdout, stderr, code)) =
            run_nub_against_node((22, 13, 0), "data-loaders-fidelity", entry)
        else {
            eprintln!(
                "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
            );
            return;
        };
        assert_eq!(code, 0, "{entry} failed on the compat tier: {stderr}");
        assert_eq!(
            stdout.trim(),
            expected.trim(),
            "{entry} rendered the documents differently on the compat tier"
        );
    }
}

/// A `loader` redirect in EITHER direction, plus the dependency boundary that
/// makes one extension mean two things at once.
///
/// The classic shim keys handlers by extension, but the right answer depends on
/// the URL: with `{".yaml": "ts"}` the project's `.yaml` is TypeScript while a
/// dependency's `.yaml` is still data, because `dataExtsFor` pins node_modules to
/// the built-in loaders so a project's config cannot redefine how a dependency
/// reads its own files. Registering a data handler and a transpile handler in two
/// passes cannot express that — whichever ran second simply won, which made
/// `{".yaml": "ts"}` compile TypeScript as raw JavaScript here while the ESM path
/// transpiled it. One dispatcher decides per URL instead.
#[test]
fn loader_redirects_resolve_per_url_on_the_compat_tier() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "loader-redirect-both-ways", "main.cjs")
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
        );
        return;
    };
    assert_eq!(code, 0, "redirect fixture must run: stderr={stderr}");
    for expected in [
        // A data extension pointed at `ts` transpiles rather than parsing.
        r#"yaml-as-ts:{"answer":42}"#,
        // A code extension pointed at `text` yields its source.
        r#"cts-as-text:"const x: number = 5;""#,
        // ...while the dependency's own `.yaml` keeps the built-in data loader.
        r#"dep-yaml-is-data:{"depkey":"from-dependency"}"#,
        // Plain JS pointed at a data loader. Owned by the `.js`/`.cjs` wrapper
        // rather than the registration loop, so it needs its own case: the loop
        // skips those two extensions and the wrapper runs after it.
        r#"js-as-text:"module.exports = { real: \"CODE\" };""#,
    ] {
        assert!(
            stdout.contains(expected),
            "loader redirects must resolve per URL (missing {expected:?}): stdout={stdout:?}"
        );
    }
}

/// Plain JS pointed at a CODE dialect, which is the other half of the `.js`
/// redirect and reaches a different mechanism than the data half.
///
/// `.js` is owned by the plain-JS wrapper, whose job is to lower only what needs
/// lowering — and it decides by parsing with lang "ts", which cannot parse JSX.
/// So for `{".js": "jsx"}` it answered "nothing to lower" and handed raw JSX to
/// Node, which rejects it with `SyntaxError: Unexpected token '<'`, while the ESM
/// path and the fast tier transpiled the same file. A configured code dialect now
/// takes the unconditional transpile path.
#[test]
fn plain_js_redirected_to_jsx_transpiles_on_the_compat_tier() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "loader-js-to-jsx", "main.cjs")
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
        );
        return;
    };
    assert_eq!(code, 0, "js-as-jsx fixture must run: stderr={stderr}");
    assert!(
        stdout.contains(r#"js-as-jsx:{"tag":"widget"}"#),
        "a `.js` file configured as jsx must transpile rather than reach Node raw: \
         stdout={stdout:?} stderr={stderr}"
    );
}

/// Registering those handlers must change LOADING only, never RESOLUTION. Node
/// builds extensionless resolution from `ObjectKeys(Module._extensions)`, so a
/// plain assignment would make `require("./config")` newly find `config.yaml`
/// here while the fast tier — which registers nothing — still throws. The
/// handlers are non-enumerable for that reason, and this pins it.
#[test]
fn data_handlers_do_not_join_extensionless_resolution() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "data-loaders-require", "resolution.cjs")
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
        );
        return;
    };
    assert_eq!(code, 0, "resolution probe must succeed: stderr={stderr}");
    for expected in [
        "sibling-js-wins:true",
        "extensionless-data:MODULE_NOT_FOUND",
        "enumerable-data-exts:0",
    ] {
        assert!(
            stdout.contains(expected),
            "registering data handlers must leave resolution identical to the fast \
             tier (missing {expected:?}): stdout={stdout:?}"
        );
    }
}

/// A tsconfig mapper's register written for `registerHooks` cannot run on this tier,
/// and nobody asked for it on this run, so it must not stop a file that imports nothing
/// mapped. Importing its extension then fails naming the cause. Both shapes real
/// registers use are listed: a call on the default export throws when it runs, a named
/// import is a link error. The fixture is built here because `node_modules` is ignored.
#[test]
fn a_register_needing_registerhooks_is_skipped_on_the_compat_tier() {
    let dir = tempfile::tempdir_in(scratch::dir()).unwrap();
    let root = dir.path();
    for (name, source) in [
        (
            "called",
            "import m from 'node:module'; m.registerHooks({});\n",
        ),
        (
            "linked",
            "import { registerHooks } from 'node:module'; registerHooks({});\n",
        ),
    ] {
        let package = root.join("node_modules").join(name);
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("package.json"),
            format!(r#"{{ "name": "{name}", "exports": {{ "./register": "./register.mjs" }} }}"#),
        )
        .unwrap();
        std::fs::write(package.join("register.mjs"), source).unwrap();
    }
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{ "contentMappers": [
            { "package": "called", "extensions": [".one"] },
            { "package": "linked", "extensions": [".two"] }
        ] }"#,
    )
    .unwrap();
    std::fs::write(root.join("plain.mjs"), "console.log('plain ran');\n").unwrap();
    std::fs::write(root.join("a.two"), "x\n").unwrap();
    std::fs::write(root.join("mapped.mjs"), "await import('./a.two');\n").unwrap();

    let fixture = root.to_str().unwrap();
    let deadline = Duration::from_secs(120);
    let Some((stdout, stderr, code)) =
        run_nub_args_against_node((22, 13, 0), fixture, &["plain.mjs"], deadline)
    else {
        eprintln!(
            "skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0 or nvm install)"
        );
        return;
    };
    assert_eq!(code, Some(0), "stderr={stderr}");
    assert!(stdout.contains("plain ran"), "stdout={stdout:?}");

    let (_, stderr, code) =
        run_nub_args_against_node((22, 13, 0), fixture, &["mapped.mjs"], deadline).unwrap();
    assert_ne!(code, Some(0), "stderr={stderr}");
    assert!(
        stderr.contains(r#"by "linked", whose "./register" did not load it on Node v22.13.0"#),
        "the error must name the mapper: stderr={stderr}"
    );
}

/// Import Text on the FAST tier where the flag does NOT exist (Node 24.4.0): sync
/// `module.registerHooks`, but native `--experimental-import-text` is absent — it landed
/// at 26.5.0 and was backported no lower than 24.19.0 — so nub serves text imports via
/// its own `loadTextImport` short-circuit (the `nativeImportText() === false` arm of the
/// makeHooks load hook). Pins the polyfill path deterministically — the host-Node
/// `integration.rs` cases migrate to the native-defer path on any host that knows the
/// flag, leaving the polyfill band otherwise uncovered.
#[test]
fn import_text_works_on_fast_tier_without_native_flag() {
    let Some((stdout, stderr, code)) = run_nub_against_node((24, 4, 0), "import-text", "main.ts")
    else {
        eprintln!("skipping: Node 24.4.0 not installed (set TEST_NODE_BIN_24_4_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "fast-tier polyfill import-text must succeed via nub's short-circuit: stderr={stderr}"
    );
    assert!(
        stdout.contains(r##"md:"# Release notes\n\n- first\n- second\n""##),
        "fast-tier polyfill: .md read as text via nub's loadTextImport: stdout={stdout:?}"
    );
    assert!(
        stdout.contains("yaml-is-string:true") && stdout.contains("json-is-string:true"),
        "fast-tier polyfill: the attribute wins over data-loader parsing: stdout={stdout:?}"
    );
}

/// Import Text on the NATIVE tier (Node >= 26.5.0). There nub injects
/// `--experimental-import-text` and its preload DEFERS `with { type: "text" }` to
/// Node's native text translator (feature-detected via the `nativeImportText()` probe
/// in preload-common.cjs, `process.allowedNodeEnvironmentFlags`) instead of
/// serving it with nub's own `loadTextImport`. The user-visible result must be
/// byte-identical to the compat/host tiers — SAME fixture, SAME assertions — proving
/// the mechanism swap is transparent, and the experimental warning native emits must
/// stay suppressed by nub's injected `--disable-warning=ExperimentalWarning`.
#[test]
fn import_text_works_via_native_on_26_5() {
    let Some((stdout, stderr, code)) = run_nub_against_node((26, 5, 0), "import-text", "main.ts")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "native-tier import-text must succeed: stderr={stderr}"
    );
    assert!(
        stdout.contains(r##"md:"# Release notes\n\n- first\n- second\n""##),
        "native tier: .md read as text via Node's native translator: stdout={stdout:?}"
    );
    assert!(
        stdout.contains("yaml-is-string:true") && stdout.contains("json-is-string:true"),
        "native tier: the attribute wins over data-loader parsing on the native path: stdout={stdout:?}"
    );
    // Native's textStrategy emits ExperimentalWarning('Text import'); nub's injected
    // --disable-warning=ExperimentalWarning must keep it off the user's stderr.
    assert!(
        !stderr.contains("ExperimentalWarning"),
        "native import-text experimental warning must stay suppressed: stderr={stderr:?}"
    );
}

/// Node 18.18.0 is one patch below the 18.19 floor — the boundary case
/// for the hard-error tier. Contract: stderr carries the canonical
/// refusal text, exit is non-zero, and (implicitly) Node was never
/// spawned to evaluate the file (the fixture would have printed
/// `hello, nub` if it ran; we assert stdout is empty of that string).
#[test]
fn unsupported_tier_refuses_with_canonical_text() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((18, 18, 0), "version-verify", "hello.ts")
    else {
        eprintln!(
            "skipping: Node 18.18.0 not installed (set TEST_NODE_BIN_18_18_0 or install via nvm)"
        );
        return;
    };

    assert_ne!(code, 0, "must refuse with non-zero exit, got {code}");

    // The canonical refusal text from
    // `internal/research/supported-node-versions.md`. Pinning the exact
    // sentence is deliberate — paraphrasing is the failure mode the
    // research doc warned about.
    assert!(
        stderr.contains("Nub requires Node 18.19 or newer for runtime augmentation."),
        "missing canonical refusal lead-in: stderr={stderr:?}"
    );
    // No pin file lives in the `version-verify` fixture, so the PATH-discovered
    // Node hits the no-pin branch — which, per the committed decision (commit
    // f2adefa, the maintainer 2026-05-29), must NOT attribute a Node choice to the
    // project: no "This project pins …" sentence, no " via " clause.
    assert!(
        !stderr.contains("This project") && !stderr.contains(" via "),
        "no-pin refusal must not claim the project pinned a Node version: stderr={stderr:?}"
    );
    assert!(
        stderr.contains("upgrade Node to 18.19+") || stderr.contains("update the pin to 18.19+"),
        "refusal must offer the upgrade path: stderr={stderr:?}"
    );
    assert!(
        stderr.contains("run plain `node` directly"),
        "refusal must offer the plain-node escape hatch: stderr={stderr:?}"
    );

    // Node was never spawned: the fixture's stdout marker must be absent.
    assert!(
        !stdout.contains("hello, nub"),
        "fixture must not have run — Node spawn should have been refused: stdout={stdout:?}"
    );
}

/// Compat-tier CommonJS `require()` parity (the 2026-05-30 fix). `module.register`
/// hooks only the ESM loader, so before the fix `require()` of a `.ts`, a
/// tsconfig-paths alias, or an extensionless specifier silently failed on Node
/// 18.19–22.14 while working on the fast path — a "feature surface not identical
/// across tiers" break. The fix installs a main-thread Module._resolveFilename +
/// require.extensions shim and corrects the loader-worker's module-format
/// detection (a CJS-content `.ts` is now reported `commonjs`, so Node's
/// CJS-translator loads it as CJS). `cjs-ts-require/main.cts` exercises both a
/// `require("@lib/config")` alias and an extensionless `require("./lib/config")`
/// whose targets are CJS-content `.ts` files. The fast tier prints
/// `alias:42 extless:42`; the compat tier must now print byte-identical output.
#[test]
fn compat_tier_augments_commonjs_require() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "cjs-ts-require", "main.cts")
    else {
        eprintln!("skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0)");
        return;
    };

    assert_eq!(
        code, 0,
        "compat-tier require() of TS must succeed: stderr={stderr}"
    );
    assert!(
        stdout.contains("alias:42 extless:42"),
        "require() of a tsconfig alias + extensionless TS must resolve, transpile, and run \
         on the compat tier identically to the fast tier (was MODULE_NOT_FOUND before the \
         require-side augmentation landed): stdout={stdout:?}"
    );
}

/// Compat-tier `using` / `await using` lowering (the L129 fix). Node 18 (V8 10.2)
/// has no native Explicit Resource Management, so without oxc's `target: 'es2022'`
/// lowering a `using`-using TS file `SyntaxError`s at parse time. The fix routes
/// both tiers through the shared transform core (which always passes
/// `target: 'es2022'`), so the lowering is identical. `using-syntax.ts` declares
/// sync + async disposables; the lowered output must run to `using:done` with the
/// disposers firing in reverse order — proof the `using` was lowered, not left
/// verbatim.
#[test]
fn compat_tier_lowers_using_declarations() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "vanilla-ts", "using-syntax.ts")
    else {
        eprintln!("skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0)");
        return;
    };

    assert_eq!(
        code, 0,
        "compat-tier `using` lowering must succeed: stderr={stderr}"
    );
    assert!(
        !stderr.contains("SyntaxError"),
        "`using` must be lowered, not left verbatim (a verbatim `using` SyntaxErrors on Node \
         18–22.14's V8): stderr={stderr:?}"
    );
    // Reverse-order disposal is the observable signature of correct lowering.
    assert!(
        stdout.contains("close:b.txt")
            && stdout.contains("close:a.txt")
            && stdout.contains("using:done"),
        "lowered `using` must dispose in reverse declaration order and run to completion: stdout={stdout:?}"
    );
}

/// Compat-tier propagation of the Stage-3-decorator rejection. The fast tier's
/// `stage3_decorators_error_clearly` (integration.rs) throws the diagnostic
/// in-thread; on the compat tier the same shared-core check throws inside the
/// loader worker and Node must surface it across the worker boundary. This locks
/// that the worker propagates the Nub-branded diagnostic — not a swallowed error
/// or a bare V8 `SyntaxError` from oxc's verbatim decorator passthrough. (The
/// stack framing differs between tiers; the message + non-zero exit must not.)
#[test]
fn compat_tier_propagates_stage3_decorator_rejection() {
    let Some((_stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "vanilla-ts", "stage3-decorators.ts")
    else {
        eprintln!("skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0)");
        return;
    };

    assert_ne!(
        code, 0,
        "Stage 3 decorators must be rejected on the compat tier too"
    );
    assert!(
        stderr.contains("Stage 3 decorators are not supported"),
        "the loader worker must propagate the Nub diagnostic across the worker boundary, \
         not swallow it or emit a bare V8 SyntaxError: stderr={stderr:?}"
    );
}

/// `require()` of an ESM-syntax TS module on Node WITHOUT native `.ts` support
/// (here 22.13) — the one case nub can't make WORK (it needs Node's require(esm) of
/// a transpiled ES module, whose loader-worker translator path crashes below the
/// #60380 fix). The contract is that nub turns Node's opaque `cjsCache.get(...)`
/// TypeError into a clean, actionable ERR_REQUIRE_ESM naming the file and the fix —
/// surfaced by the main-thread Module._resolveFilename pre-check before Node's
/// special-require reaches it. The message MUST NOT leak internal mechanism names
/// ("compat tier", "fast tier", a specific Node-version floor). (`require()` of
/// CJS-content TS — the common case — works; covered by
/// `compat_tier_augments_commonjs_require`.)
#[test]
fn compat_tier_rejects_require_of_esm_ts_with_clean_error() {
    let Some((_stdout, stderr, code)) =
        run_nub_against_node((22, 13, 0), "ts-resolution", "requires-esm.cts")
    else {
        eprintln!("skipping: Node 22.13.0 not installed (set TEST_NODE_BIN_22_13_0)");
        return;
    };

    assert_ne!(
        code, 0,
        "require() of an ESM-syntax TS module must be rejected here"
    );
    assert!(
        stderr.contains("ERR_REQUIRE_ESM") && stderr.contains("it is an ES module"),
        "must be nub's clean ERR_REQUIRE_ESM, not Node's opaque cjsCache crash: stderr={stderr:?}"
    );
    // The message is user-facing: no internal tier names or version floors leaking out.
    for leak in ["compat tier", "fast tier", "augmented tier", "22.15"] {
        assert!(
            !stderr.contains(leak),
            "error message must not leak the internal mechanism name {leak:?}: stderr={stderr:?}"
        );
    }
    assert!(
        !stderr.contains("cjsCache"),
        "the pre-check must fire BEFORE Node's special-require crashes: stderr={stderr:?}"
    );
}

/// Run `nub run <script>` in a fixture dir with PATH pinned to the requested
/// Node (same discovery + skip-if-absent contract as `run_nub_against_node`).
fn run_nub_script(
    want: (u32, u32, u32),
    fixture: &str,
    script: &str,
) -> Option<(String, String, i32)> {
    run_nub_with_env(want, fixture, &["run", script], &[])
}

/// `nub <args>` in a fixture dir with PATH pinned to the requested Node and `env` added.
fn run_nub_with_env(
    want: (u32, u32, u32),
    fixture: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Option<(String, String, i32)> {
    let bin_dir = find_node_bin_dir(want)?;
    let fixture_path = fixtures_dir().join(fixture);
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir];
    paths.extend(std::env::split_paths(&existing));
    let new_path = std::env::join_paths(paths).expect("join PATH");

    let output = scratch::nub()
        .args(args)
        .current_dir(&fixture_path)
        .env("PATH", new_path)
        .envs(env.iter().copied())
        .output()
        .expect("failed to spawn nub");
    Some((
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    ))
}

/// The resolveSync hook-composition fix (nodejs/node#59666). On the broken band
/// (22.15.0–24.11.1 and 25.0–25.1) nub's sync `module.registerHooks` fast tier crashes with
/// ERR_METHOD_NOT_IMPLEMENTED when it composes with a foreign async loader
/// (tsx/ts-node), because the async loader's `resolveSync` is a throwing stub
/// there. nub avoids it by registering its own hooks via the async tier for that
/// process, signalled by `__NUB_FORCE_ASYNC_TIER`. The tier CHOICE is the
/// contract, so this asserts the signal directly (a hermetic proxy for the crash,
/// which needs a real tsx to reproduce — see the PR for the manual tsx validation).
#[test]
fn force_async_tier_signal_gated_on_broken_band_and_foreign_loader() {
    // Broken band (22.16.0): a script carrying `--import` (a foreign async loader)
    // forces the async tier; the signal propagates to the child that prints it.
    if let Some((out, err, code)) = run_nub_script((22, 16, 0), "force-async-tier", "loader") {
        assert_eq!(code, 0, "loader script must run: stderr={err}");
        assert!(
            out.contains("FORCE=1"),
            "a loader-hosting script on the broken band must force the async tier: {out:?}"
        );
        // Broken band + a PLAIN script keeps the sync fast tier (no common-case
        // degradation) — the whole point of gating on foreign-loader presence.
        let (plain, _e, c) = run_nub_script((22, 16, 0), "force-async-tier", "plain").unwrap();
        assert_eq!(c, 0);
        assert!(
            plain.contains("FORCE=unset"),
            "a plain script must keep the sync fast tier on the broken band: {plain:?}"
        );
    } else {
        eprintln!("skipping: Node 22.16.0 not installed (broken-band representative)");
    }

    // Fixed Node (26.2.0): even a loader-hosting script keeps the fast tier —
    // Node implemented the sync methods, so there is nothing to work around.
    if let Some((out, err, code)) = run_nub_script((26, 2, 0), "force-async-tier", "loader") {
        assert_eq!(
            code, 0,
            "loader script must run on fixed Node: stderr={err}"
        );
        assert!(
            out.contains("FORCE=unset"),
            "a fixed Node must NOT force the async tier (fast tier is safe there): {out:?}"
        );
    } else {
        eprintln!("skipping: Node 26.2.0 not installed (fixed-band representative)");
    }
}

/// A user's `--import` on the broken band puts Nub's hooks in a loader worker beside the
/// user's, whether `nub <file>` or a script inherits it (Nub folds it into its preload
/// chainer, out of `NODE_OPTIONS`) or a parent started with no loader adds it for a
/// `node` it spawns. The user's load hook then sees the entry, and CommonJS TypeScript
/// runs as on the sync tier: the `"module": "commonjs"` compile, an extensionless
/// `require()` of a CommonJS `.ts`, `__dirname`.
#[test]
fn a_user_import_on_the_broken_band_reaches_its_hook_and_keeps_commonjs() {
    let inherited = [("NODE_OPTIONS", "--import ./hook.mjs")];
    // The `spawn` script's parent inherits nothing; it adds the import for its child.
    let runs = [
        (&["p.ts"][..], true),
        (&["run", "entry"][..], true),
        (&["run", "spawn"][..], false),
    ];
    for (want, hooked) in [((22, 16, 0), true), ((26, 2, 0), false)] {
        for (args, inherits) in runs {
            let env: &[(&str, &str)] = if inherits { &inherited } else { &[] };
            let Some((out, err, code)) = run_nub_with_env(want, "folded-import-tier", args, env)
            else {
                eprintln!("skipping: Node {want:?} not installed");
                break;
            };
            assert_eq!(code, 0, "{want:?} {args:?}: stderr={err}");
            assert!(
                out.contains("ran lib lib! string"),
                "{want:?} {args:?}: the CommonJS program must run as on the sync tier: {out:?}"
            );
            if hooked {
                assert!(
                    err.contains("HOOK p.ts"),
                    "{want:?} {args:?}: the user's load hook must see the entry: {err:?}"
                );
            }
        }
    }
}

/// Module syntax detection — the `--experimental-detect-module` matrix bands
/// [20.10.0, 20.19.0) ∪ [21.1.0, 22.7.0). Node 20.11.0 carries the flag but does not
/// default it on (that came at 20.19), so an ambiguous ESM `.js` — ES-module syntax, a
/// `package.json` with no `"type"` field — that bare Node 20.11 refuses ("To load an ES
/// module, set type: module", exit 1) runs as ESM under nub, which injects the flag from
/// the matrix band. This is the in-band, still-required case; a default-on Node needs no
/// injection.
#[test]
fn detect_module_ambiguous_esm_runs_as_esm_on_compat_tier() {
    let Some((stdout, stderr, code)) = run_nub_against_node((20, 11, 0), "detect-module", "amb.js")
    else {
        eprintln!(
            "skipping: Node 20.11.0 not installed (set TEST_NODE_BIN_20_11_0 or nvm install)"
        );
        return;
    };
    assert_eq!(
        code, 0,
        "compat-tier ambiguous ESM .js must run as ESM under nub (bare Node 20.11 refuses it): stderr={stderr}"
    );
    assert!(
        stdout.contains("detect-module:ran-as-esm:true"),
        "ambiguous .js must be detected and run as an ES module: stdout={stdout:?}"
    );
}

/// The node:ffi (26.1+), node:vfs (26.4+), and node:stream/iter (25.9+) enabler bands.
/// Each module is flag-gated and default-off — bare Node throws
/// ERR_UNKNOWN_BUILTIN_MODULE on import — so nub injecting the three `--experimental-*`
/// flags from the matrix is exactly what makes them importable. Run on Node 26.5.0, which
/// carries all three; the fixture imports each and the markers all read true.
#[test]
fn module_enabler_flags_make_ffi_vfs_stream_iter_importable() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((26, 5, 0), "module-enablers", "enablers.mjs")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "node:ffi/vfs/stream-iter must import under nub (bare Node rejects them default-off): stderr={stderr}"
    );
    assert!(
        stdout.contains("module-enablers:true,true,true"),
        "all three enabler modules must load once nub injects their flags: stdout={stdout:?}"
    );
}

/// `import defer` must actually DEFER under nub on Node 26.4+, with no flag and no
/// configuration from the user.
///
/// This exercises the WIRING rather than the table: the spawn layer arming the flag
/// for the preload, and the load hook turning it on before Node compiles the entry.
/// The matrix unit tests assert that `runtime_v8_flags_for` returns the flag; they
/// would all still pass if every `runtime_inject_flags` call site were deleted and the
/// feature silently did nothing. This one fails in that case, because the entry does
/// not even parse without the flag.
///
/// The assertion is ORDERING, not merely a successful run: `dep.ts` prints at top
/// level, so a non-deferring implementation would print it BEFORE the entry's
/// "before-access" marker. Entry and dependency are both `.ts`, which also covers the
/// transpiler path the docs page advertises.
#[test]
fn import_defer_actually_defers_evaluation() {
    let Some((stdout, stderr, code)) = run_nub_against_node((26, 5, 0), "import-defer", "entry.ts")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "`import defer` must run under nub on Node 26.5 without a user flag \
         (bare Node rejects the syntax): stderr={stderr}"
    );

    let before = stdout
        .find("import-defer:before-access")
        .unwrap_or_else(|| panic!("entry never ran: stdout={stdout:?} stderr={stderr}"));
    let evaluated = stdout
        .find("import-defer:dep-evaluated")
        .unwrap_or_else(|| panic!("deferred module never evaluated: stdout={stdout:?}"));

    assert!(
        before < evaluated,
        "the deferred module must not evaluate until first property access, but its \
         side effect ran first — evaluation was not deferred: stdout={stdout:?}"
    );
    assert!(
        stdout.contains("import-defer:value=42"),
        "the namespace must still resolve on access: stdout={stdout:?}"
    );
}

/// The flag must stay OFF for a program that never writes `import defer`.
///
/// This is what the runtime flip buys: V8 at its default flags keeps Node's embedded
/// builtin code cache valid, so the ~6–20 ms the flag used to cost every program on
/// 26.4+ is paid only by programs that use the syntax. The observable is the dynamic
/// form. With the flag off, Node raises a catchable `SyntaxError` for `import.defer()`;
/// with it on, the same file aborts the process (a V8 fatal in Node's phase wiring,
/// exit 133). The fixture never uses the static form, so a nub that armed the flag for
/// every program would fail this with a dead process instead of the marker.
#[test]
fn import_defer_flag_stays_off_for_a_program_that_never_uses_it() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((26, 5, 0), "import-defer", "dynamic-only.mjs")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "a program without the static form must not have the V8 flag on — with it on, \
         `import.defer()` is a fatal abort instead of a SyntaxError: stdout={stdout:?} \
         stderr={stderr}"
    );
    assert!(
        stdout.contains("import-defer:dynamic-error=SyntaxError"),
        "with the flag off, the dynamic form must fail with bare Node's catchable \
         SyntaxError: stdout={stdout:?}"
    );
}

/// A child that opts out on its own argv must not be re-armed by the signal it inherits.
///
/// The parent runs on 26.5 with the flag armed for its preload and spawns
/// `--no-js-defer-import-eval nested-child.mjs` twice: as `node` through the PATH it
/// was started with, and by `process.execPath`. Each path has its own guard. The PATH
/// child re-enters nub, whose launch decision must replace or remove the inherited
/// signal rather than leave it in place; the absolute-path child makes no nub launch
/// decision and inherits the env verbatim, so the preload itself must skip a flag
/// whose polarity already sits on its own `process.execArgv`. Either gap turns the
/// user's opt-out into a working `import defer`.
#[test]
fn import_defer_user_negation_survives_an_inherited_signal() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((26, 5, 0), "import-defer", "nested-negation.mjs")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "the parent must run: stdout={stdout:?} stderr={stderr}"
    );
    for path in ["path", "abs"] {
        assert!(
            stdout.contains(&format!("{path}:nested:error=SyntaxError")),
            "a child ({path}) negating the flag on its own argv must keep bare Node's \
             SyntaxError, not inherit the parent's armed signal: stdout={stdout:?} \
             stderr={stderr}"
        );
        assert!(
            !stdout.contains(&format!("{path}:nested:deferred")),
            "the inherited signal re-armed the flag over the child's ({path}) explicit \
             opt-out: stdout={stdout:?}"
        );
    }
}

/// Deferral must work inside a Worker that received the parent's `process.execArgv`,
/// and nothing nub leaves in that array may be a flag Node refuses back.
///
/// Regression guard for a real break: a Next.js 16 + Turbopack build died under nub with
/// `ERR_WORKER_INVALID_EXEC_ARGV` — "`--js-defer-import-eval` is not allowed in
/// NODE_OPTIONS" — because the flag then rode argv and tooling forwards `execArgv` into
/// Workers. The flag no longer touches argv at all; this pins that, and pins the half
/// that makes it worth anything: the worker inherits nub's preload and the runtime-flag
/// signal, so its own load hook turns the flag on and `import defer` works there.
#[test]
fn import_defer_works_inside_a_worker_fed_exec_argv() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((26, 5, 0), "import-defer", "execargv.mjs")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "forwarding process.execArgv to a Worker must not fail under nub: \
         stdout={stdout:?} stderr={stderr}"
    );
    assert!(
        stdout.contains("execargv:rejected=[]"),
        "every flag left in process.execArgv must be one Node accepts in NODE_OPTIONS, \
         or tools that forward it break: stdout={stdout:?}"
    );
    assert!(
        !stdout.contains("execargv:worker-error"),
        "the worker must start: stdout={stdout:?}"
    );
    assert!(
        stdout.contains("execargv:worker-value=42"),
        "keeping the flag off execArgv must NOT disable the feature — the worker's own \
         load hook has to turn it on, so deferral still works there: stdout={stdout:?}"
    );
}

/// The same contract one level down: a worker thread's OWN `execArgv` has to be clean too.
///
/// The guard above hands its Worker an EXPLICIT `execArgv`, so Node uses that
/// already-filtered list and the thread never meets the problem. The DEFAULT shape is what
/// broke: given no `execArgv`, Node starts the thread from the process's REAL exec argv, so
/// nub's argv-only flags arrive there whatever the main thread filtered. The worker runs
/// nub's preload again and can filter them again — but while the signal saying WHICH flags
/// to filter was consumed on first use, the worker's copy of the environment no longer
/// carried it. `--js-defer-import-eval` reappeared in the worker's `execArgv`, and a worker
/// forwarding that onward died with `ERR_WORKER_INVALID_EXEC_ARGV`: the identical Turbopack
/// break, relocated into precisely the worker pools most likely to forward `execArgv` in
/// the first place.
///
/// Two env shapes, because they reach the thread by different channels. A DEFAULT worker
/// gets a copy of `process.env`; one given an explicit `env` gets only what the caller
/// passed, so nothing in `process.env` arrives and the signal has to travel as worker
/// environment data instead. `{ ...process.env, POOL_ID }` is the common pool shape and is
/// exactly what an env-only signal fails silently.
///
/// `env: {}` is deliberately not covered: wiping the environment drops NODE_OPTIONS, so
/// nub's preload never runs in that thread and no signal can reach code that does not
/// execute. Such a worker has no nub augmentation at all.
///
/// The nested worker resolves an `import defer` namespace, which keeps this honest in the
/// other direction — filtering a flag out of `execArgv` must not turn the feature off,
/// because V8 parsed it at process start.
#[test]
fn injected_argv_only_flags_are_hidden_inside_an_inherited_worker() {
    let Some((stdout, stderr, code)) =
        run_nub_against_node((26, 5, 0), "import-defer", "execargv-inherited.mjs")
    else {
        eprintln!("skipping: Node 26.5.0 not installed (set TEST_NODE_BIN_26_5_0 or nvm install)");
        return;
    };
    assert_eq!(
        code, 0,
        "the inherited-execArgv worker chain must run clean: stdout={stdout:?} stderr={stderr}"
    );
    for tag in ["default", "explicitenv"] {
        assert!(
            stdout.contains(&format!("execargv:worker-rejected-{tag}=[]")),
            "a worker's own execArgv must carry no flag Node would refuse back, or every \
             worker pool that forwards it breaks ({tag}): stdout={stdout:?}"
        );
        assert!(
            !stdout.contains(&format!("execargv:nested-error-{tag}")),
            "a worker forwarding its own execArgv to a nested Worker must not be rejected \
             ({tag}): stdout={stdout:?}"
        );
    }
    assert!(
        stdout.contains("execargv:worker-value=42"),
        "filtering the worker's execArgv must NOT disable deferral — V8 parsed the flag at \
         process start: stdout={stdout:?}"
    );
}

/// A `.cjs` entry in `nub.jsonc` `preload` must behave identically on both tiers:
/// it runs exactly ONCE, and only after nub's hooks are live.
///
/// It regressed on the compat tier because a `.cjs` preload was injected as
/// `--require`, and Node (a) runs every `--require` preload before any `--import`
/// preload whatever the token order — and `--import` is how nub's own compat
/// preload arrives — and (b) re-runs `--require` preloads inside the
/// `module.register()` loader worker the compat tier always spawns. So the user's
/// preload beat nub's hooks into the process AND ran a second time in the worker
/// realm. See `user_preload_injection` in nub-core's spawn module.
///
/// The fixture's preload `require()`s a TypeScript sibling, so "hooks not yet
/// installed" surfaces as a hard SyntaxError instead of a silent difference.
#[test]
fn cjs_preload_runs_once_after_hooks_on_both_tiers() {
    // 22.13.0 is the compat-tier representative (the regression), 22.15.0 the
    // first fast-tier version (the control that was always correct).
    for want in [(22, 13, 0), (22, 15, 0)] {
        let (maj, min, pat) = want;
        let Some((stdout, stderr, code)) = run_nub_against_node(want, "cjs-preload", "main.js")
        else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };

        assert_eq!(
            code, 0,
            "Node {maj}.{min}.{pat}: a .cjs preload must run without aborting: stderr={stderr}"
        );
        assert_eq!(
            stdout.matches("preload:").count(),
            1,
            "Node {maj}.{min}.{pat}: a .cjs preload must run exactly once \
             (a second line means the loader worker re-ran it): stdout={stdout:?}"
        );
        assert!(
            stdout.contains("preload:hooked:marked"),
            "Node {maj}.{min}.{pat}: the preload must see nub's hooks and version marker \
             already installed: stdout={stdout:?}"
        );
        assert!(
            stdout.find("preload:") < stdout.find("main:done"),
            "Node {maj}.{min}.{pat}: the preload must run before the entry: stdout={stdout:?}"
        );
    }
}

/// `NODE_OPTIONS` reaches every process below, so a Node older than the one nub runs has to
/// start with what nub puts there: an Electron that embeds one, or a path a tool was given.
/// Node aborts on a flag it does not know (exit 9).
#[test]
fn an_older_node_started_by_path_takes_nubs_node_options() {
    let (outer, inner) = ((24, 4, 0), (20, 11, 0));
    let Some(inner_dir) = find_node_bin_dir(inner) else {
        eprintln!("skipping: Node 20.11.0 is not installed");
        return;
    };
    let node = inner_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    let start = format!(
        "process.exitCode = require('node:child_process')\
         .spawnSync({node:?}, ['-e', 'process.exit(7)'], {{ stdio: 'inherit' }}).status"
    );
    let Some((_, stderr, code)) = run_nub_args_against_node(
        outer,
        "vanilla-ts",
        &["-e", &start],
        Duration::from_secs(30),
    ) else {
        eprintln!("skipping: Node 24.4.0 is not installed");
        return;
    };
    assert_eq!(code, Some(7), "the older Node did not start: {stderr}");
}

/// A process below another tier's Node loads its own Nub preload alone. The outer
/// launch's is still in the inherited `NODE_OPTIONS`, and a process that loaded both
/// died with ERR_REQUIRE_CYCLE_MODULE.
///
/// A nested `nub` normally sheds what its parent added, so two routes get there: a bare
/// `node` that resolves to the other tier (a package with a pin of its own), and a `nub`
/// whose `__NUB_*` markers a task runner filtered out (Turborepo's strict mode).
#[test]
fn a_launch_below_the_other_tier_loads_one_nub_preload() {
    let (compat, fast) = ((22, 13, 0), (22, 15, 0));
    let (Some(compat_dir), Some(fast_dir)) = (find_node_bin_dir(compat), find_node_bin_dir(fast))
    else {
        eprintln!("skipping: Node 22.13.0 and 22.15.0 are not both installed");
        return;
    };
    let node = |dir: &Path| dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    let fixture = fixtures_dir().join("tier-switch");
    let user_preload = format!("--require={}", fixture.join("user-preload.cjs").display());
    for (outer, inner, version) in [
        (&fast_dir, &compat_dir, "v22.13.0"),
        (&compat_dir, &fast_dir, "v22.15.0"),
    ] {
        // A file launch and `nub run` each build the child's NODE_OPTIONS themselves.
        // The outer launch folds the user's preload into its own, so it has to come across
        // the switch, once.
        for inner_command in ["node report.ts", "nub report.ts", "nub run report"] {
            let output = scratch::nub()
                .args(["run", "relay"])
                .current_dir(&fixture)
                .env("NODE_EXECUTABLE", node(outer))
                .env("NODE_OPTIONS", &user_preload)
                .env("INNER_NODE", node(inner))
                .env("INNER_NUB", scratch::nub_binary())
                .env("INNER_COMMAND", inner_command)
                .output()
                .expect("failed to spawn nub");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "`{inner_command}` on {version}: stderr={stderr}"
            );
            let report = stderr.lines().find(|line| line.starts_with("report:"));
            assert_eq!(
                report,
                Some(format!("report:{version} nub-preloads=1 user-preloads=1").as_str()),
                "`{inner_command}`: stdout={stdout} stderr={stderr}"
            );
        }
    }

    // `nub watch` puts its own NODE_OPTIONS together, and never exits by itself, so it
    // gets the outer tier's preload directly.
    let runtime =
        nub_core::node::spawn::find_public_preload(&scratch::nub_binary()).expect("a runtime");
    for (inner, inherited) in [
        (
            compat,
            format!("--require={}", runtime.replace(".mjs", ".cjs")),
        ),
        (
            fast,
            format!(
                "--import={}",
                nub_core::node::spawn::file_url_for_path(&runtime)
            ),
        ),
    ] {
        let (report, stdout) = run_nub_args_until_with_env(
            inner,
            "tier-switch",
            &["watch", "report.ts"],
            &[("NODE_OPTIONS", &inherited)],
            "report:",
            Duration::from_secs(30),
            |line| line.to_string(),
        )
        .expect("both versions were found above");
        assert!(
            report.is_some_and(|line| line.contains("nub-preloads=1 user-preloads=0")),
            "`nub watch` on {inner:?} below {inherited}: stdout={stdout}"
        );
    }
}

/// The preloads of a `NODE_OPTIONS` that Nub folded into its own files still run, once and
/// in order, in a process that got `NODE_OPTIONS` and none of Nub's variables. A task
/// runner that passes on only what it knows leaves that (Turborepo's strict mode), and a
/// monitoring agent loaded by `NODE_OPTIONS=--require` was missing from every task below it.
#[test]
fn folded_preloads_survive_an_environment_without_nubs_variables() {
    let fixture = fixtures_dir().join("filtered-env");
    let require = format!("--require={}", fixture.join("ambient.cjs").display());
    let import = format!(
        "--import={}",
        nub_core::node::spawn::file_url_for_path(&fixture.join("ambient.mjs").to_string_lossy())
    );
    for want in [(22, 13, 0), (22, 15, 0)] {
        let (maj, min, pat) = want;
        let Some(bin_dir) = find_node_bin_dir(want) else {
            eprintln!("skipping: Node {maj}.{min}.{pat} is not installed");
            continue;
        };
        let node = bin_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
        for (node_options, ambient) in [
            (require.clone(), "require"),
            (import.clone(), "import"),
            (format!("{import} {require}"), "require,import"),
        ] {
            let output = scratch::nub()
                .args(["run", "relay"])
                .current_dir(&fixture)
                .env("NODE_EXECUTABLE", &node)
                .env("NODE_OPTIONS", &node_options)
                .env("NUB", scratch::nub_binary())
                .output()
                .expect("failed to spawn nub");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let reports: Vec<&str> = stdout
                .lines()
                .filter(|line| line.starts_with("report "))
                .collect();
            let expected: Vec<String> = [
                ("node", "config,", "single"),
                ("nub", "config,", "single"),
                ("nub-run", "config,", "single"),
                ("execPath", "config,", "single"),
                // A package with a `nub.jsonc` of its own gets that one's preloads.
                ("member", "member,", "single"),
                // `--node` turns off what Nub adds, `nub.jsonc` preloads included.
                ("compat", "", "vanilla"),
                ("compat-run", "", "vanilla"),
            ]
            .iter()
            .map(|(label, config, options)| {
                format!("report {label} v{maj}.{min}.{pat} {config}{ambient} {options}")
            })
            .collect();
            assert_eq!(
                reports,
                expected,
                "NODE_OPTIONS={node_options}: stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

/// A configured ESM preload whose top-level `await` crosses an event-loop turn
/// still finishes before the entry starts, on both tiers.
///
/// The tiers carry it differently, and each is its own way for something armed in
/// nub's preload to slip between the user's `await` and the entry: the compat
/// tier's `--import` preload awaits the chain itself, while the fast tier hands the
/// chain its own `--import` token behind nub's `--require`. The fetch-handler
/// detection pass did exactly that on the compat tier when it was armed ahead of the
/// awaited chain — its `setImmediate` landed in the turn the preload's timer yielded,
/// and its `import()` ran the entry there.
#[test]
fn esm_preload_awaits_a_macrotask_before_the_entry_on_both_tiers() {
    for want in [(22, 13, 0), (22, 15, 0)] {
        let (maj, min, pat) = want;
        let Some((stdout, stderr, code)) =
            run_nub_against_node(want, "esm-preload-await", "main.mjs")
        else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };

        assert_eq!(
            code, 0,
            "Node {maj}.{min}.{pat}: an awaiting .mjs preload must run without aborting: stderr={stderr}"
        );
        assert_eq!(
            stdout, "preload:start\npreload:done\nmain:done\n",
            "Node {maj}.{min}.{pat}: the entry must not start until the preload's await settles"
        );
    }
}

/// A foreign resolve hook that rewrites the entry's URL — a cache-busting query, the
/// shape a hot-reload loader adds — must neither hold the process open nor run the
/// entry twice, on the tiers whose hooks run in a loader worker. Both happened once:
/// the port that worker announces the entry on was referenced while the pass waited
/// for an announcement that never came, so a finished plain script never exited; and
/// the pass then imported the entry by its plain file URL, which the hook — keyed on
/// the entry having no parent — left alone, so the file evaluated a second time as
/// a different module. The exact stdout is what catches the second one. `unread.cjs`
/// stands for the entry that ends before Node delivers the announcement, which Nub then
/// has to read off the port itself.
#[test]
fn a_foreign_hook_rewriting_the_entry_url_does_not_hold_the_process() {
    let rewrite: &[&str] = &["--import", "./rewrite.mjs", "plain.mjs"];
    let unread = [&["--require", "./unread.cjs"], rewrite].concat();
    for want in [(22, 13, 0), (20, 11, 0)] {
        let (maj, min, pat) = want;
        for args in [rewrite, &unread] {
            let Some((stdout, stderr, code)) =
                run_nub_args_against_node(want, "entry-url-rewrite", args, Duration::from_secs(60))
            else {
                eprintln!(
                    "skipping: Node {maj}.{min}.{pat} not installed \
                     (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
                );
                continue;
            };

            assert_eq!(
                code,
                Some(0),
                "Node {maj}.{min}.{pat} {args:?}: a plain script behind a URL-rewriting hook \
                 must exit rather than hang: stdout={stdout:?} stderr={stderr:?}"
            );
            // The rewrite has to have taken, or the run proved nothing about it — and it
            // has to have run the entry exactly once.
            assert_eq!(
                stdout, "plain:?v=1\n",
                "Node {maj}.{min}.{pat} {args:?}: the hook must have rewritten the entry's URL, \
                 and the entry must evaluate once"
            );
        }
    }
}

/// A file Node does not run as the program is never evaluated to look for a handler.
/// Three modes still load nub's preload with the file in `argv[1]`: the test runner,
/// which runs it in a child of its own; a syntax check, which only parses it; and `-e`
/// code, after which it is a plain argument. The detection pass imported it in each,
/// and with no evaluation of Node's own to join, that import ran it: 0.9.5 and 0.9.6
/// ran every `nub --test` file twice on the fast tier, and the compat tier executed a
/// file `--check` only parses and an argument after `-e`. The other cases are Node's
/// own reading of its flags: `--check=<value>` is a syntax check whatever the value,
/// `--no-print` still evaluates its code, and `--no_interactive` (Node reads `_` as
/// `-`) takes back the `-i` that would make the file the program. The plain run is
/// the control: it proves the body's line marks each evaluation.
#[test]
fn a_file_node_does_not_run_as_the_program_is_not_evaluated_on_both_tiers() {
    for want in [(22, 13, 0), (26, 5, 0)] {
        let (maj, min, pat) = want;
        for (args, evaluations) in [
            (&["counts.test.mjs"][..], 1),
            (&["--test", "counts.test.mjs"][..], 1),
            (&["--check", "counts.test.mjs"][..], 0),
            (&["--check=true", "counts.test.mjs"][..], 0),
            (&["--check=false", "counts.test.mjs"][..], 0),
            (&["-e", "0", "counts.test.mjs"][..], 0),
            (&["--no-print", "0", "counts.test.mjs"][..], 0),
            (
                &["-e", "0", "-i", "--no_interactive", "counts.test.mjs"][..],
                0,
            ),
        ] {
            let Some((stdout, stderr, code)) =
                run_nub_args_against_node(want, "non-program-modes", args, Duration::from_secs(60))
            else {
                eprintln!(
                    "skipping: Node {maj}.{min}.{pat} not installed \
                     (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
                );
                break;
            };
            assert_eq!(
                code,
                Some(0),
                "Node {maj}.{min}.{pat} {args:?}: must exit cleanly: stdout={stdout:?} stderr={stderr:?}"
            );
            assert_eq!(
                stdout.matches("BODY-RAN").count(),
                evaluations,
                "Node {maj}.{min}.{pat} {args:?}: the file must evaluate {evaluations} time(s), as under plain Node: stdout={stdout:?}"
            );
        }
    }
}

/// A file whose default export is a handler is served exactly when Node runs it as
/// the program. Under `--test` it runs as a test and exits: on the compat tier the
/// runner never consumes the launch's marker, so the test child inherited it, matched
/// the launch's argv and served the file, and the run never ended; 0.9.5's fast tier
/// served it from the runner itself. A mode the flags cancel (`--test --no-test`,
/// `--check --no_check`) or an eval that `-i` outranks leaves Node running the file as
/// the program, so it is served; a check that read those flags by presence refused it.
/// (`--no-check` itself never reaches Node, because nub takes it as its own
/// dependency-check opt-out; `--no_check` does, and Node reads it as `--no-check`.)
/// The plain run is the control: it proves the export is served.
#[test]
fn a_handler_file_is_served_exactly_when_node_runs_it_as_the_program_on_both_tiers() {
    'tiers: for want in [(22, 13, 0), (26, 5, 0)] {
        let (maj, min, pat) = want;
        for args in [
            &["serves.test.mjs"][..],
            &["--test", "--no-test", "serves.test.mjs"][..],
            &["--check", "--no_check", "serves.test.mjs"][..],
            &["-e", "0", "-i", "serves.test.mjs"][..],
        ] {
            let Some((listening, _)) = run_nub_args_until(
                want,
                "non-program-modes",
                args,
                "Listening on",
                Duration::from_secs(60),
                |_| (),
            ) else {
                eprintln!(
                    "skipping: Node {maj}.{min}.{pat} not installed \
                     (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
                );
                continue 'tiers;
            };
            assert!(
                listening.is_some(),
                "Node {maj}.{min}.{pat} {args:?}: run as the program, the file must be served"
            );
        }
        let (stdout, stderr, code) = run_nub_args_against_node(
            want,
            "non-program-modes",
            &["--test", "serves.test.mjs"],
            Duration::from_secs(60),
        )
        .expect("this Node was found above");
        assert_eq!(
            code,
            Some(0),
            "Node {maj}.{min}.{pat}: under --test the file must run as a test and exit: stdout={stdout:?} stderr={stderr:?}"
        );
        assert!(
            !stdout.contains("Listening on") && !stderr.contains("Listening on"),
            "Node {maj}.{min}.{pat}: under --test nothing may bind a listener: stdout={stdout:?} stderr={stderr:?}"
        );
    }
}

/// `--test=<value>` starts the test runner as `--test` does, but Node keeps only the
/// bare token out of the child that runs each file. With the valued one that child
/// was a runner too: on 20.11 it started another, and so on without end, and on
/// 26.5 it refuses to run the file.
/// nub hands Node the bare token, so the file runs once and the run ends. A
/// regression here recurses until the deadline, which kills the whole process group.
#[test]
fn a_valued_test_flag_runs_the_file_once_instead_of_recursing() {
    for want in [(20, 11, 0), (26, 5, 0)] {
        let (maj, min, pat) = want;
        let Some((stdout, stderr, code)) = run_nub_args_against_node(
            want,
            "non-program-modes",
            &["--test=true", "counts.test.mjs"],
            Duration::from_secs(15),
        ) else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };
        assert_eq!(
            code,
            Some(0),
            "Node {maj}.{min}.{pat}: `nub --test=true` must end on its own: stdout={stdout:?} stderr={stderr:?}"
        );
        assert_eq!(
            stdout.matches("BODY-RAN").count(),
            1,
            "Node {maj}.{min}.{pat}: the test file must run exactly once: stdout={stdout:?} stderr={stderr:?}"
        );
    }
}

/// Watch mode runs the program in a child, so a watch flag that reaches the child makes
/// it a supervisor too, and so on without end, with the program never running. Two
/// routes get past Node's own filter: the `--watch_path` spelling (both releases here
/// recurse on it) and `NODE_OPTIONS`, which every child inherits (26.5 recurses, 20.11
/// refuses the flag). Every path nub starts Node on hands it a flag the filter removes.
/// A regression reaches the deadline without the line, which kills the process group.
#[test]
fn watch_flags_node_would_pass_to_its_child_still_run_the_program() {
    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)]);
    const COMPAT: (&str, &str) = ("NODE_COMPAT", "1");
    let watch = ("NODE_OPTIONS", "--watch");
    let watch_path = ("NODE_OPTIONS", "--watch_path=.");
    let cases: [Case<'_>; 8] = [
        (&["--watch_path=.", "watched.mjs"], &[]),
        (&["--watch_path=.", "watched.mjs"], &[COMPAT]),
        (&["--watch", "--watch_path=.", "watched.mjs"], &[]),
        (&["--watch", "--watch_path=.", "watched.mjs"], &[COMPAT]),
        (&["watched.mjs"], &[watch]),
        (&["watched.mjs"], &[watch, COMPAT]),
        (&["watch", "watched.mjs"], &[watch_path]),
        (&["watch", "watched.mjs"], &[watch_path, COMPAT]),
    ];
    for want in [(20, 11, 0), (26, 5, 0)] {
        let (maj, min, pat) = want;
        for (args, env) in cases {
            let Some((seen, stdout)) = run_nub_args_until_with_env(
                want,
                "non-program-modes",
                args,
                env,
                "BODY-RAN",
                Duration::from_secs(30),
                |_| (),
            ) else {
                eprintln!(
                    "skipping: Node {maj}.{min}.{pat} not installed \
                     (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
                );
                break;
            };
            assert!(
                seen.is_some(),
                "Node {maj}.{min}.{pat}: `nub {args:?}` with {env:?} never ran the program: stdout={stdout:?}"
            );
        }
    }
}

/// The same hook in front of a handler whose module holds the loop: the pass cannot
/// wait for idleness, so it has to recognize the entry's load under the rewritten
/// URL — matched without its query — and then import THAT URL, which is the job
/// Node already made. Matched exactly, the announcement never came and the handler
/// stayed unbound.
#[test]
fn a_rewritten_entry_that_holds_the_loop_is_still_served_once() {
    for want in [(22, 13, 0), (20, 11, 0)] {
        let (maj, min, pat) = want;
        let Some((listening, stdout)) = run_nub_args_until(
            want,
            "entry-url-rewrite",
            &["--import", "./rewrite.mjs", "holds.mjs"],
            "Listening on",
            Duration::from_secs(60),
            |_| (),
        ) else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };
        assert!(
            listening.is_some(),
            "Node {maj}.{min}.{pat}: a handler behind a URL-rewriting hook must still bind: stdout={stdout:?}"
        );
        assert_eq!(
            stdout, "holds:?v=1\n",
            "Node {maj}.{min}.{pat}: the entry must evaluate exactly once, under the rewritten URL"
        );
    }
}

/// A CommonJS entry sees no message port among the process's resources, as under
/// plain Node, at its top level or a turn later. The check for a fetch handler
/// `import()`ed such an entry on the load hook's word, and Node keeps the loader
/// worker's port referenced while a request to it is out, in plain view of the entry.
/// The check now reads a CommonJS entry off the module Node runs, with nothing in
/// flight.
#[test]
fn a_commonjs_entry_sees_no_message_port_on_the_compat_tier() {
    for want in [(22, 13, 0), (20, 11, 0)] {
        let (maj, min, pat) = want;
        // The first one sweeps the caches, which one run a day does, through a port.
        run_nub_against_node(want, "entry-resources", "main.cjs");
        let Some((stdout, stderr, code)) =
            run_nub_against_node(want, "entry-resources", "main.cjs")
        else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };
        assert_eq!(code, 0, "Node {maj}.{min}.{pat}: stderr={stderr}");
        assert_eq!(
            stdout, "top=0 immediate=0\n",
            "Node {maj}.{min}.{pat}: the entry must see the resources plain Node shows it"
        );
    }
}

/// A user's accessor on the entry's `require.cache` key sees Node file the entry and
/// stays in place, as under plain Node with an `--import` in play (which files a
/// CommonJS entry twice before 20.19). Nub's own watch on that key, on the
/// loader-worker tiers, reads through it and puts it back, and leaves alone a key it
/// cannot redefine.
#[test]
fn a_user_accessor_on_the_entrys_cache_key_sees_node_file_it() {
    for want in [(22, 13, 0), (20, 11, 0)] {
        let (maj, min, pat) = want;
        let Some(bin_dir) = find_node_bin_dir(want) else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };
        for preload in ["./pre.cjs", "./sealed.cjs"] {
            let args = ["--require", preload, "main.cjs"];
            let node = bin_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
            let plain = scratch::command(node)
                .args(["--import", "data:text/javascript,"])
                .args(args)
                .current_dir(fixtures_dir().join("entry-cache-accessor"))
                .output()
                .expect("failed to spawn node");
            let plain = String::from_utf8_lossy(&plain.stdout);
            let what = format!("Node {maj}.{min}.{pat}, {preload}");
            let (stdout, stderr, code) = run_nub_args_against_node(
                want,
                "entry-cache-accessor",
                &args,
                Duration::from_secs(60),
            )
            .expect("Node was found above");
            assert_eq!(code, Some(0), "{what}: stderr={stderr}");
            assert!(!stderr.contains("nub:"), "{what}: stderr={stderr}");
            assert!(
                plain.contains("accessor=true"),
                "{what}: plain Node printed {plain:?}"
            );
            assert_eq!(
                stdout, plain,
                "{what}: the accessor must see what it sees under plain Node"
            );
        }
    }
}

/// A preload that imports the entry ahead of the program under a query of its own
/// is a second module, not the entry: the load hooks may only take Node's own load
/// of the entry for it — the one after Node resolved it as the main, with no parent.
/// Matched on pathname alone, the preload's import was taken for the entry and its
/// handler served while Node went on to evaluate the real one.
#[test]
fn a_preload_import_of_the_entry_is_not_served_in_its_place() {
    for want in [(22, 13, 0), (20, 11, 0)] {
        let (maj, min, pat) = want;
        let Some((body, stdout)) = run_nub_args_until(
            want,
            "entry-url-rewrite",
            &[
                "--import",
                "./rewrite.mjs",
                "--import",
                "./warm.mjs",
                "holds.mjs",
            ],
            "Listening on",
            Duration::from_secs(60),
            get_root,
        ) else {
            eprintln!(
                "skipping: Node {maj}.{min}.{pat} not installed \
                 (set TEST_NODE_BIN_{maj}_{min}_{pat} or nvm install)"
            );
            continue;
        };
        assert_eq!(
            body.as_deref(),
            Some("held:?v=1"),
            "Node {maj}.{min}.{pat}: the served handler must be the entry Node loaded, not the preload's copy: stdout={stdout:?}"
        );
        assert_eq!(
            stdout, "holds:?warm\nholds:?v=1\n",
            "Node {maj}.{min}.{pat}: the preload's copy first, the entry once, and nothing more"
        );
    }
}
