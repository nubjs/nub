//! Embeds the names of the most downloaded npm packages, which the
//! similar-name check on `add` compares a new dependency with.
//!
//! `AUBE_POPULAR_NAMES_PATH` names a file made earlier, relative to this crate,
//! and the build fails without it. Otherwise the build downloads the list once
//! with `scripts/generate-popular-names.mjs` and keeps it in `data/`. That needs
//! `node` and the network. A build that has neither works, without the check.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

const COUNT: usize = 100_000;
const COMPRESSION_LEVEL: i32 = 19;

fn main() {
    println!("cargo:rerun-if-env-changed=AUBE_POPULAR_NAMES_PATH");
    let crate_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let given = std::env::var_os("AUBE_POPULAR_NAMES_PATH");
    let source = crate_dir.join(
        given
            .as_deref()
            .unwrap_or(OsStr::new("data/popular-names.json")),
    );
    let found = source.is_file() || (given.is_none() && download(&crate_dir, &source));
    // Watching a missing file would run this script on every build, so watch
    // for one to appear in its directory.
    let watched = if found {
        &source
    } else {
        source.parent().unwrap()
    };
    println!("cargo:rerun-if-changed={}", watched.display());

    let embedded = if found {
        compress(&source)
    } else if given.is_some() {
        panic!(
            "AUBE_POPULAR_NAMES_PATH names no file: {}",
            source.display()
        );
    } else {
        println!(
            "cargo:warning=no list of popular package names, so the similar-name check on `add` \
             is off in this build. It needs `node` and the network, or AUBE_POPULAR_NAMES_PATH."
        );
        Vec::new()
    };
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("popular-names.bin"), embedded).unwrap();
}

/// Download the list to `dest`, which only ever exists complete: an interrupted
/// download is a file of another name. Each build has a name of its own, as Nub's
/// and the engine's can run at once in one checkout.
fn download(crate_dir: &Path, dest: &Path) -> bool {
    let script = crate_dir.join("../../scripts/generate-popular-names.mjs");
    // A published crate has no script.
    if !script.is_file() || std::fs::create_dir_all(dest.parent().unwrap()).is_err() {
        return false;
    }
    let partial = dest.with_extension(format!("partial-{}.json", std::process::id()));
    let done = Command::new("node")
        .arg(&script)
        .arg(&partial)
        .status()
        .is_ok_and(|status| status.success())
        && std::fs::rename(&partial, dest).is_ok();
    if !done {
        let _ = std::fs::remove_file(&partial);
    }
    done
}

fn compress(source: &Path) -> Vec<u8> {
    let json = std::fs::read(source)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", source.display()));
    let names: Vec<String> = serde_json::from_slice(&json)
        .unwrap_or_else(|e| panic!("{} is not a list of names: {e}", source.display()));
    // A name's position is its rank, and they are stored one per line.
    let mut seen = BTreeSet::new();
    for name in &names {
        assert!(
            !name.is_empty() && !name.contains(char::is_whitespace) && seen.insert(name),
            "{} has an invalid or repeated name: {name:?}",
            source.display()
        );
    }
    assert_eq!(names.len(), COUNT, "names in {}", source.display());
    zstd::bulk::compress(names.join("\n").as_bytes(), COMPRESSION_LEVEL).unwrap()
}
