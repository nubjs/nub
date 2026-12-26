//! Which nub binary the links in a shim dir come from, so that they follow it.
//!
//! A shim is a hard link to nub: it takes no space, keeps the binary's signature, and
//! nothing runs in front of it. The price is that an update, which puts a new file in the
//! binary's place, leaves the shim with the old one. Whoever updates nub can't be relied
//! on to link the shims again, as npm 12 skips install scripts and Homebrew knows nothing
//! about them. So a shim dir names its binary in [`RECORD`], and a shim that starts looks
//! whether that has changed ([`renewed`]).
//!
//! A symlink would need no record, and breaks in three places. npm 12 leaves the binary
//! without its executable bit until the first `nub`. Homebrew and mise keep every version
//! in a dir of its own, which goes away. And on Linux a process started through a symlink
//! can't tell from which dir, which is how the `node` shim knows to add nothing.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;

use super::shim::{self, ShimLock};
use crate::node::shim::{NODE, NODE_SHIM_LEAF};

/// The binary's path, and below it its size and its time.
const RECORD: &str = ".nub-binary";

/// How old a binary has to be. npm writes it right where it stays, and a shim that comes by
/// in the meantime must not take half a program for an update.
const AT_REST: Duration = Duration::from_secs(2);

pub(super) struct Origin {
    binary: PathBuf,
    state: String,
    written: SystemTime,
}

impl Origin {
    /// `None` for a binary that can't be read, or a path that isn't UTF-8.
    pub(super) fn of(binary: &Path) -> Option<Self> {
        let binary = lasting_path(binary);
        let meta = binary.metadata().ok()?;
        // Whole seconds, which is what a Docker layer keeps. No inode or device number,
        // as those can differ in the next container.
        let written = meta.modified().ok()?;
        let seconds = written.duration_since(UNIX_EPOCH).ok()?.as_secs();
        let state = format!("{} {seconds}", meta.len());
        binary.to_str()?;
        Some(Self {
            binary,
            state,
            written,
        })
    }

    fn is_recorded(&self, dir: &Path) -> bool {
        recorded(dir).is_some_and(|(binary, state)| binary == self.binary && state == self.state)
    }

    /// Note that the links in `dir` come from here. The shims work without the note, and
    /// are then as old as whoever links them next leaves them.
    pub(super) fn record(&self, dir: &Path) {
        let staged = dir.join(format!("{RECORD}.{}.tmp", std::process::id()));
        let text = format!("{}\n{}\n", self.binary.display(), self.state);
        let written =
            std::fs::write(&staged, text).and_then(|()| std::fs::rename(&staged, dir.join(RECORD)));
        if written.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
    }
}

/// The binary that `dir` names, and its state at that time.
fn recorded(dir: &Path) -> Option<(PathBuf, String)> {
    let text = std::fs::read_to_string(dir.join(RECORD)).ok()?;
    let (binary, state) = text.trim_end().rsplit_once('\n')?;
    Some((binary.into(), state.into()))
}

/// Homebrew keeps each version in `Cellar/nub/<version>`, and `opt/nub` leads to the
/// current one.
pub fn lasting_path(binary: &Path) -> PathBuf {
    let in_opt = || {
        let version = binary.parent()?.parent()?;
        let formula = version.parent()?;
        let cellar = formula.parent().filter(|dir| dir.ends_with("Cellar"))?;
        let opt = cellar.with_file_name("opt").join(formula.file_name()?);
        let lasting = opt.join(binary.strip_prefix(version).ok()?);
        shim::same_file(&lasting, binary).then_some(lasting)
    };
    in_opt().unwrap_or_else(|| binary.to_path_buf())
}

/// The shim this process was started through, if that has just been linked to a newer
/// binary. The caller starts it again, so that an update counts from the first command on.
///
/// Every start of nub comes through here, so one that is no shim is done after a look at
/// its own path, and a current shim after reading the record and the binary's metadata.
pub fn renewed() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    if !dir.ends_with(shim::SHIMS_LEAF) && !dir.ends_with(NODE_SHIM_LEAF) {
        return None;
    }
    follow(dir).then_some(exe)
}

/// Link the shims in `dir` to their binary again if that is another one by now.
fn follow(dir: &Path) -> bool {
    let Some((binary, state)) = recorded(dir) else {
        return false;
    };
    let Some(now) = Origin::of(&binary) else {
        return false;
    };
    let at_rest = || now.written.elapsed().is_ok_and(|age| age >= AT_REST);
    // Without a new record, the shim would start itself again forever.
    now.state != state && at_rest() && renew(dir, &binary).is_ok() && now.is_recorded(dir)
}

/// Link every shim there is to `binary`, a nub that was just installed, and return the
/// dirs in which something changed.
pub fn renew_all(binary: &Path) -> Vec<(PathBuf, Result<()>)> {
    let Some(home) = crate::home::account_home() else {
        return Vec::new();
    };
    let (xdg, local) = (shim::xdg_data_home(), shim::local_app_data());
    [shim::SHIMS_LEAF, NODE_SHIM_LEAF]
        .iter()
        .flat_map(|leaf| shim::shim_dirs_for_removal(&home, xdg.as_deref(), local.as_deref(), leaf))
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| match renew(&dir, binary) {
            Ok(false) => None,
            Ok(true) => Some((dir, Ok(()))),
            Err(e) => Some((dir, Err(e))),
        })
        .collect()
}

/// Link the shims in `dir` to `binary`, if they aren't yet, and return whether that was
/// needed. Only those that are there, as somebody may have taken one out, and no symlink,
/// as nub makes none.
fn renew(dir: &Path, binary: &Path) -> Result<bool> {
    let current = || Origin::of(binary).is_some_and(|origin| origin.is_recorded(dir));
    if current() {
        return Ok(false);
    }
    nub_host_guard::check_persistent_write(dir, "shim directory")?;
    let _lock = ShimLock::acquire(dir);
    // Many shims can start at once after an update. The first one did it for all.
    if current() {
        return Ok(false);
    }
    let names: Vec<_> = shim::SHIM_NAMES
        .into_iter()
        .chain([NODE])
        .filter(|name| {
            dir.join(shim::shim_file_name(name))
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file())
        })
        .collect();
    shim::link_shims(dir, &names, binary)?;
    Ok(!names.is_empty())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;
    use crate::pm::shim::tests::tmpdir;

    /// A nub that prints `says`, installed `seconds` ago.
    fn install(binary: &Path, says: &str, mode: u32, seconds: u64) {
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(binary, format!("#!/bin/sh\necho {says}\n")).unwrap();
        fs::set_permissions(binary, Permissions::from_mode(mode)).unwrap();
        let written = SystemTime::now() - Duration::from_secs(seconds);
        File::options()
            .write(true)
            .open(binary)
            .and_then(|file| file.set_modified(written))
            .unwrap();
    }

    fn says(shim: &Path) -> String {
        let out = std::process::Command::new(shim).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn a_homebrew_update_is_followed_into_its_new_dir() {
        let prefix = tmpdir("homebrew").canonicalize().unwrap();
        let in_cellar = |version: &str| prefix.join("Cellar/nub").join(version).join("bin/nub");
        let opt = prefix.join("opt/nub");
        let shims = prefix.join("shims");

        install(&in_cellar("1"), "one", 0o755, 500);
        fs::create_dir(prefix.join("opt")).unwrap();
        symlink("../Cellar/nub/1", &opt).unwrap();
        shim::install_shims_into(&shims, &in_cellar("1")).unwrap();
        assert!(!follow(&shims), "nothing has changed yet");

        install(&in_cellar("2"), "two", 0o755, 400);
        fs::remove_file(&opt).unwrap();
        symlink("../Cellar/nub/2", &opt).unwrap();
        fs::remove_dir_all(prefix.join("Cellar/nub/1")).unwrap();
        assert!(follow(&shims));
        assert_eq!(says(&shims.join("pnpm")), "two");
        assert!(!follow(&shims), "once is enough");
    }

    /// npm leaves the platform package's binary at 0644, and since npm 12 no install
    /// script changes that.
    #[test]
    fn a_binary_without_its_executable_bit_makes_a_shim_that_runs() {
        let temp = tmpdir("mode");
        let (binary, shims) = (temp.join("nub"), temp.join("shims"));
        install(&binary, "one", 0o755, 500);
        shim::install_shims_into(&shims, &binary).unwrap();

        fs::remove_file(&binary).unwrap();
        install(&binary, "two", 0o644, 400);
        assert!(follow(&shims));
        assert_eq!(says(&shims.join("pnpm")), "two");
    }
}
