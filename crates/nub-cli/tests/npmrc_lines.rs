//! `.npmrc` lines read the way npm and pnpm read them, through `nub config get`.
//!
//! The line grammar is npm's `ini` parser in every project: an inline `#` or
//! `;` starts a comment, `\#` escapes one, a trailing `\` does not continue the
//! line, and a bare key means `true`. An unset `${VAR}` in the user file
//! follows the project's package manager: npm and pnpm 10 keep the placeholder,
//! pnpm 11 and nub identity read it as empty and take a `:-` default.

use std::path::{Path, PathBuf};
use std::process::Command;

const UNSET: &str = "NUB_NPMRC_LINES_UNSET";

/// Env vars that would decide a row if the developer running the suite
/// exported one: each relocates or overrides the files under test.
const SCRUBBED: &[&str] = &[
    UNSET,
    "npm_config_registry",
    "NPM_CONFIG_REGISTRY",
    "pnpm_config_registry",
    "PNPM_CONFIG_REGISTRY",
    "npm_config_strict_ssl",
    "NPM_CONFIG_STRICT_SSL",
    "npm_config_userconfig",
    "NPM_CONFIG_USERCONFIG",
    "npm_config_globalconfig",
    "NPM_CONFIG_GLOBALCONFIG",
    "npm_config_prefix",
    "NPM_CONFIG_PREFIX",
    "PREFIX",
    "CI",
];

/// A project whose `packageManager` is `pm` (none for a fresh project), with
/// `project_rc` as its `.npmrc` and `user_rc` as the user `.npmrc` in a home
/// of its own.
fn fixture(
    pm: Option<&str>,
    project_rc: Option<&str>,
    user_rc: Option<&str>,
) -> (PathBuf, PathBuf) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "nub-npmrc-lines-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("project");
    let home = root.join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let pin = pm
        .map(|pm| format!(r#","packageManager":"{pm}""#))
        .unwrap_or_default();
    std::fs::write(
        project.join("package.json"),
        format!(r#"{{"name":"app","version":"1.0.0"{pin}}}"#),
    )
    .unwrap();
    if let Some(text) = project_rc {
        std::fs::write(project.join(".npmrc"), text).unwrap();
    }
    if let Some(text) = user_rc {
        std::fs::write(home.join(".npmrc"), text).unwrap();
    }
    (project, home)
}

fn config_get(project: &Path, home: &Path, key: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nub"));
    cmd.args(["config", "get", key])
        .current_dir(project)
        .env("NUB_SELF_SHIM", "0")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("XDG_CACHE_HOME", home.join("xdg-cache"))
        .env("XDG_STATE_HOME", home.join("xdg-state"));
    for key in SCRUBBED {
        cmd.env_remove(key);
    }
    let out = cmd.output().expect("failed to spawn nub");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "`nub config get {key}` failed\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout.trim_end_matches(['\r', '\n']).to_string()
}

#[test]
fn lines_decode_as_npms_ini_parser_reads_them() {
    let rows = [
        (
            "registry=http://a.example/ # note\n",
            "registry",
            "http://a.example/",
        ),
        (
            "registry=http://a.example/;x\n",
            "registry",
            "http://a.example/",
        ),
        (
            "registry=http://a.example/a\\#b\n",
            "registry",
            "http://a.example/a#b",
        ),
        (
            "registry=\"http://a.example/#x\"\n",
            "registry",
            "http://a.example/#x",
        ),
        (
            "registry=http://a.example/\\\nb/\n",
            "registry",
            "http://a.example/\\",
        ),
        ("strict-ssl=false\nstrict-ssl\n", "strict-ssl", "true"),
    ];
    for (text, key, want) in rows {
        let (project, home) = fixture(None, Some(text), None);
        assert_eq!(
            config_get(&project, &home, key),
            want,
            "project .npmrc {text:?}"
        );
        let (project, home) = fixture(None, None, Some(text));
        assert_eq!(
            config_get(&project, &home, key),
            want,
            "user .npmrc {text:?}"
        );
    }
}

#[test]
fn an_unset_placeholder_in_the_user_npmrc_follows_the_package_manager() {
    let plain = format!("registry=${{{UNSET}}}\n");
    let fallback = format!("registry=${{{UNSET}:-http://fallback.example/}}\n");
    let literal = |text: &str| text.trim_end().trim_start_matches("registry=").to_string();
    // A fresh project has nub identity and reads the file as pnpm 11 does.
    for (pm, plain_reads, fallback_reads) in [
        (Some("npm@11.19.0"), literal(&plain), literal(&fallback)),
        (Some("pnpm@10.34.9"), literal(&plain), literal(&fallback)),
        (
            Some("pnpm@11.29.1"),
            String::new(),
            "http://fallback.example/".into(),
        ),
        (None, String::new(), "http://fallback.example/".into()),
    ] {
        for (text, want) in [(&plain, plain_reads), (&fallback, fallback_reads)] {
            let (project, home) = fixture(pm, None, Some(text));
            assert_eq!(
                config_get(&project, &home, "registry"),
                want,
                "{pm:?} {text:?}"
            );
        }
    }
}
