//! The Node that goes into an executable, kept from one build to the next.
//!
//! Checking an installed Node, stripping it and checking the result takes more than a
//! second, and gives the same for every build with the same Node, target and tools.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use nub_core::node::version::NodeVersion;
use nub_core::unpacked;
use serde::{Deserialize, Serialize};

use super::libatomic::Libatomic;

const NODE: &str = "node";
const LICENSE: &str = "LICENSE";
const RECORD: &str = "node.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub sha256: String,
    pub blake3: String,
    pub size: u64,
    pub license_blake3: String,
    pub libatomic: Libatomic,
    /// What the build said while it made this Node, for the later ones to say too.
    pub notes: Vec<String>,
}

/// Where the Node made from `installed` with `tool` is kept. The name covers whatever can
/// change the result, so what is there is never out of date.
pub fn dir(
    cache_root: &Path,
    version: &NodeVersion,
    triple: &str,
    icu: Option<&[String]>,
    may_unpack: bool,
    installed: &Path,
    tool: Option<&Path>,
) -> Option<PathBuf> {
    let identity = |path: &Path| {
        let found = fs::metadata(path).ok()?;
        let date = found
            .modified()
            .ok()?
            .duration_since(SystemTime::UNIX_EPOCH);
        Some(format!("{path:?} {} {:?}", found.len(), date.ok()?))
    };
    let made_from = format!(
        "{} {triple} {icu:?} {may_unpack} {} {:?}",
        env!("CARGO_PKG_VERSION"),
        identity(installed)?,
        tool.map(identity),
    );
    let key = blake3::hash(made_from.as_bytes()).to_hex();
    let name = format!("{version}-{}", &key[..16]);
    Some(cache_root.join(unpacked::KEPT_NODES).join(name))
}

pub struct KeptNode {
    dir: PathBuf,
    pub record: Record,
    pub license: Vec<u8>,
    _held: Option<File>,
}

impl KeptNode {
    pub fn bytes(&self) -> Result<Vec<u8>> {
        let path = self.dir.join(NODE);
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        if !is_whole(&bytes, &self.record.blake3) {
            bail!("{} is damaged", path.display());
        }
        Ok(bytes)
    }
}

fn is_whole(bytes: &[u8], hash: &str) -> bool {
    blake3::hash(bytes).to_hex().as_str() == hash
}

pub fn read(dir: &Path) -> Option<KeptNode> {
    let held = unpacked::hold(dir);
    let record: Record = serde_json::from_slice(&fs::read(dir.join(RECORD)).ok()?).ok()?;
    let license = fs::read(dir.join(LICENSE)).ok()?;
    is_whole(&license, &record.license_blake3).then(|| KeptNode {
        dir: dir.to_path_buf(),
        record,
        license,
        _held: held,
    })
}

/// Keep a Node at `dir` if possible. This doesn't wait for the disk, because what a power cut
/// leaves of it doesn't fit its record.
pub fn keep(dir: &Path, record: &Record, license: &[u8], bytes: &[u8]) {
    let staging = unpacked::staging_name(unpacked::KEPT_NODES);
    let tmp = dir.with_file_name(staging);
    let write = || -> io::Result<()> {
        fs::create_dir_all(&tmp)?;
        fs::write(tmp.join(NODE), bytes)?;
        fs::write(tmp.join(LICENSE), license)?;
        fs::write(tmp.join(RECORD), serde_json::to_vec(record)?)?;
        let _ = fs::remove_dir_all(dir);
        fs::rename(&tmp, dir)
    };
    if write().is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_is_kept_for_the_builds_that_would_make_the_same() {
        let cache = tempfile::tempdir().unwrap();
        let installed = cache.path().join("installed");
        fs::write(&installed, "node").unwrap();
        let version = "26.0.0".parse::<NodeVersion>().unwrap();
        let place = |triple, icu: Option<&[String]>, tool| {
            dir(cache.path(), &version, triple, icu, true, &installed, tool).unwrap()
        };
        let kept = place("linux-x64", None, None);
        assert_eq!(kept, place("linux-x64", None, None));
        for other in [
            place("linux-arm64", None, None),
            place("linux-x64", Some(&["en".to_string()]), None),
            place("linux-x64", None, Some(&installed)),
        ] {
            assert_ne!(kept, other);
        }
        let file = File::options().write(true).open(&installed).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        assert_ne!(kept, place("linux-x64", None, None), "installed again");

        let hash = |bytes: &[u8]| blake3::hash(bytes).to_hex().to_string();
        let record = Record {
            sha256: "its sha256".to_string(),
            blake3: hash(b"stripped"),
            size: 8,
            license_blake3: hash(b"license"),
            libatomic: Libatomic::Brought,
            notes: vec!["Trimmed".to_string()],
        };
        assert!(read(&kept).is_none(), "nothing is there yet");
        for damaged in [RECORD, LICENSE, NODE] {
            keep(&kept, &record, b"license", b"stripped");
            let found = read(&kept).unwrap();
            assert_eq!(found.record, record);
            assert_eq!(found.license, b"license");
            assert_eq!(found.bytes().unwrap(), b"stripped");
            let length = fs::metadata(kept.join(damaged)).unwrap().len() as usize;
            fs::write(kept.join(damaged), vec![0; length]).unwrap();
            match read(&kept) {
                Some(found) => assert!(damaged == NODE && found.bytes().is_err()),
                None => assert_ne!(damaged, NODE),
            }
        }
    }
}
