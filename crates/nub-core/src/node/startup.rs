//! Whether a Node can start on this machine.
//!
//! A Linux build of Node links a few libraries of the system, and a small server image
//! can lack one. The system's loader then ends the process before Node runs, with a
//! line that names a file and no way out. Two questions keep a run from ending there:
//!
//! - [`lacked_library`] says before a download which releases this machine can't start.
//!   Only a choice Nub makes itself rests on it, because it knows nodejs.org's own
//!   builds and not what a mirror serves.
//! - [`start_failure`] starts a Node that is on disk and reads the loader's answer. A
//!   release the user named is refused on that evidence alone, and it needs no list, so
//!   it covers any library, C library version and distribution.

use std::path::Path;
use std::process::{Command, Stdio};

use super::version::NodeVersion;

/// The first release whose glibc builds on nodejs.org link `libatomic`, on x64 and arm64
/// alike (read from the binaries, 2026-12-22). Compilers ship that library, base images
/// don't. The musl builds Nub downloads don't link it.
const LINKS_LIBATOMIC_SINCE: NodeVersion = NodeVersion::new(25, 0, 0);
const LIBATOMIC: &str = "libatomic.so.1";
/// The newest line before it.
const LINE_WITHOUT_LIBATOMIC: &str = "24";

/// Records that a downloaded Node has started here, so that only its first run pays for
/// [`start_failure`].
const STARTED_MARKER: &str = ".nub-started";

/// Give this an upper bound once a release carries the library itself
/// (nodejs/node#63270).
fn links_libatomic(version: &NodeVersion) -> bool {
    *version >= LINKS_LIBATOMIC_SINCE
}

/// The system library that nodejs.org's build of `version` needs and this machine
/// doesn't have.
pub(crate) fn lacked_library(version: &NodeVersion) -> Option<&'static str> {
    (links_libatomic(version) && !system_has_libatomic()).then_some(LIBATOMIC)
}

/// What a glibc machine needs before nodejs.org's build of a release starts on it.
pub struct Requirement {
    pub library: &'static str,
    /// The distributions that share a command, and the command.
    pub commands: Vec<(&'static str, String)>,
    /// The Node line that needs nothing installed.
    pub other_line: &'static str,
}

/// For a program built here to run on another machine, where nothing can be asked.
pub fn requirement(version: &NodeVersion) -> Option<Requirement> {
    links_libatomic(version).then(|| Requirement {
        library: LIBATOMIC,
        commands: [Family::Debian, Family::Fedora]
            .into_iter()
            .filter_map(|family| Some((family.name(), family.command(&[LIBATOMIC])?)))
            .collect(),
        other_line: LINE_WITHOUT_LIBATOMIC,
    })
}

/// What to install where nothing is pinned: `latest`, unless this machine can't start it.
pub(crate) fn unpinned_spec() -> &'static str {
    if system_has_libatomic() {
        "latest"
    } else {
        LINE_WITHOUT_LIBATOMIC
    }
}

/// Asks the loader that will start Node, so the search path is the real one:
/// `/etc/ld.so.conf`, `LD_LIBRARY_PATH` and the distribution's defaults.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn system_has_libatomic() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: the name is NUL-terminated, and libatomic runs no code of consequence
        // when it is loaded or unloaded.
        unsafe {
            let library = libc::dlopen(c"libatomic.so.1".as_ptr(), libc::RTLD_LAZY);
            if library.is_null() {
                return false;
            }
            libc::dlclose(library);
            true
        }
    })
}

/// Only nodejs.org's glibc builds link it. Nub's musl binary is static and has no loader
/// to ask, and the Node it downloads is a musl build.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn system_has_libatomic() -> bool {
    true
}

/// Why the Node at `node`, `version` of it, can't start here. `store_dir` is its
/// directory in Nub's store, where a start that worked is remembered; without one only
/// [`lacked_library`] prompts the check, since the tree is not Nub's to write in.
pub(crate) fn start_failure(
    node: &Path,
    version: &NodeVersion,
    store_dir: Option<&Path>,
) -> Option<StartFailure> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let marker = store_dir.map(|dir| dir.join(STARTED_MARKER));
    if marker.as_ref().is_none_or(|marker| marker.exists()) && lacked_library(version).is_none() {
        return None;
    }
    // A `NODE_OPTIONS` this Node refuses would fail the start for a reason of its own.
    let started = Command::new(node)
        .arg("--version")
        .env_remove("NODE_OPTIONS")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if started.status.success() {
        if let Some(marker) = marker {
            let _ = std::fs::write(marker, "");
        }
        return None;
    }
    // Any other failure is Node's own, and the run that follows shows it better.
    StartFailure::read(&String::from_utf8_lossy(&started.stderr))
}

/// What the system's loader said when it could not start a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailure {
    /// The libraries it did not find. glibc names the first, musl all of them.
    libraries: Vec<String>,
    /// Its own words, for a failure that is not a missing library.
    line: String,
}

impl StartFailure {
    /// `None` when `stderr` holds no loader error.
    ///
    ///   glibc: node: error while loading shared libraries: libatomic.so.1: cannot open …
    ///   glibc: node: /lib64/libc.so.6: version `GLIBC_2.28' not found (required by node)
    ///   musl:  Error loading shared library libstdc++.so.6: No such file or directory …
    pub fn read(stderr: &str) -> Option<Self> {
        let mut libraries: Vec<String> = Vec::new();
        for line in stderr.lines() {
            let name = [
                "error while loading shared libraries: ",
                "Error loading shared library ",
            ]
            .iter()
            .find_map(|words| line.split_once(words))
            .and_then(|(_, rest)| rest.split(':').next())
            .map(str::trim)
            .filter(|name| !name.is_empty());
            if let Some(name) = name
                && !libraries.iter().any(|known| known == name)
            {
                libraries.push(name.to_string());
            }
        }
        let is_loader_line =
            |line: &&str| !libraries.is_empty() || line.contains("' not found (required by ");
        let line = stderr.lines().find(is_loader_line)?.trim().to_string();
        Some(Self { libraries, line })
    }

    /// Completes a sentence about the program: `needs libatomic.so.1, which …`.
    pub fn reason(&self) -> String {
        match self.libraries.as_slice() {
            [] => format!("cannot start on this machine: {}", self.line),
            [one] => format!("needs {one}, which is not installed on this machine"),
            many => format!(
                "needs {}, which are not installed on this machine",
                many.join(" and ")
            ),
        }
    }

    /// The command that installs what is missing, on this distribution.
    pub fn remedy(&self) -> Option<String> {
        let os_release = ["/etc/os-release", "/usr/lib/os-release"]
            .iter()
            .find_map(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        self.remedy_on(&os_release)
    }

    fn remedy_on(&self, os_release: &str) -> Option<String> {
        if self.libraries.is_empty() {
            return None;
        }
        let command = Family::of(os_release).and_then(|family| family.command(&self.libraries));
        Some(match command {
            Some(command) => format!("Install it: {command}"),
            None => format!(
                "Install the package that provides {}.",
                self.libraries.join(" and ")
            ),
        })
    }

    /// The Node line to use instead, when an older one doesn't need what is missing.
    pub(crate) fn other_line(&self) -> Option<&'static str> {
        (self.libraries == [LIBATOMIC]).then_some(LINE_WITHOUT_LIBATOMIC)
    }
}

/// Distributions that share a package manager and its package names.
#[derive(Clone, Copy)]
enum Family {
    Debian,
    /// Fedora, RHEL and its rebuilds, Amazon Linux.
    Fedora,
    Alpine,
}

impl Family {
    /// Reads `ID` and then `ID_LIKE`, which a derived distribution names its parents in.
    fn of(os_release: &str) -> Option<Self> {
        let value = |key: &str| {
            os_release
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .map(|value| value.trim().trim_matches(['"', '\'']))
                .unwrap_or_default()
        };
        value("ID")
            .split_whitespace()
            .chain(value("ID_LIKE").split_whitespace())
            .find_map(|id| match id {
                "debian" | "ubuntu" => Some(Self::Debian),
                "fedora" | "rhel" | "centos" | "amzn" => Some(Self::Fedora),
                "alpine" => Some(Self::Alpine),
                _ => None,
            })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Debian => "Debian, Ubuntu",
            Self::Fedora => "Fedora, RHEL, Amazon Linux",
            Self::Alpine => "Alpine",
        }
    }

    /// `None` when a library's package isn't known.
    fn command(self, libraries: &[impl AsRef<str>]) -> Option<String> {
        let packages: Option<Vec<_>> = libraries
            .iter()
            .map(|library| self.package(library.as_ref()))
            .collect();
        Some(format!("{} {}", self.install(), packages?.join(" ")))
    }

    fn install(self) -> &'static str {
        match self {
            // A base image ships without the package lists.
            Self::Debian => "apt-get update && apt-get install -y",
            Self::Fedora => "dnf install -y",
            Self::Alpine => "apk add",
        }
    }

    fn package(self, library: &str) -> Option<&'static str> {
        Some(match (self, library.split('.').next()?) {
            (Self::Debian, "libatomic") => "libatomic1",
            (Self::Debian, "libstdc++") => "libstdc++6",
            (Self::Debian, "libgcc_s") => "libgcc-s1",
            (Self::Fedora | Self::Alpine, "libatomic") => "libatomic",
            (Self::Fedora | Self::Alpine, "libstdc++") => "libstdc++",
            (Self::Fedora | Self::Alpine, "libgcc_s") => "libgcc",
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loader_failure_is_read_and_any_other_is_left_alone() {
        let libraries = |stderr| StartFailure::read(stderr).map(|failure| failure.libraries);
        assert_eq!(
            libraries(
                "node: error while loading shared libraries: libatomic.so.1: \
                 cannot open shared object file: No such file or directory"
            ),
            Some(vec!["libatomic.so.1".to_string()])
        );
        assert_eq!(
            libraries(
                "Error loading shared library libstdc++.so.6: No such file or directory (needed by /n)\n\
                 Error loading shared library libgcc_s.so.1: No such file or directory (needed by /n)\n\
                 Error relocating /n: __cxa_begin_catch: symbol not found"
            ),
            Some(vec![
                "libstdc++.so.6".to_string(),
                "libgcc_s.so.1".to_string()
            ]),
            "musl names every library, and one command should install them all"
        );
        let old_libc = "/n: /lib64/libc.so.6: version `GLIBC_2.28' not found (required by /n)";
        let failure = StartFailure::read(old_libc).unwrap();
        assert!(failure.reason().ends_with(old_libc));
        assert_eq!(failure.remedy_on("ID=debian"), None);

        for unrelated in [
            "",
            "node: bad option: --nope",
            "SyntaxError: Unexpected token",
            "note: for background on shared libraries: see the linker manual",
        ] {
            assert_eq!(StartFailure::read(unrelated), None, "{unrelated:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stored_node_is_asked_until_it_has_started_once() {
        let dir = std::env::temp_dir().join(format!("nub-startup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let node = dir.join("node");
        let becomes = |body: &str| {
            crate::test_support::write_executable(&node, &format!("#!/bin/sh\n{body}\n"));
        };
        let refused = "echo 'node: error while loading shared libraries: libfoo.so.1: no' >&2\n\
                       exit 127";
        let version = NodeVersion::new(24, 0, 0);
        let failure = || start_failure(&node, &version, Some(&dir));

        becomes(refused);
        assert_eq!(failure().unwrap().libraries, ["libfoo.so.1"]);
        becomes("echo v24.0.0");
        assert_eq!(failure(), None, "the library was installed");
        becomes(refused);
        assert_eq!(failure(), None, "a start that worked is not paid for again");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_release_that_links_libatomic_says_so_for_another_machine() {
        assert!(requirement(&NodeVersion::new(24, 24, 0)).is_none());
        let needed = requirement(&NodeVersion::new(25, 0, 0)).unwrap();
        assert_eq!(
            needed.commands,
            [
                (
                    "Debian, Ubuntu",
                    "apt-get update && apt-get install -y libatomic1".to_string()
                ),
                (
                    "Fedora, RHEL, Amazon Linux",
                    "dnf install -y libatomic".to_string()
                ),
            ]
        );
        let other: u32 = needed.other_line.parse().unwrap();
        assert!(requirement(&NodeVersion::new(other, 0, 0)).is_none());
    }

    #[test]
    fn the_remedy_is_the_distributions_own_command() {
        let missing = |library: &str| StartFailure {
            libraries: vec![library.to_string()],
            line: String::new(),
        };
        let remedy =
            |library: &str, os_release: &str| missing(library).remedy_on(os_release).unwrap();
        for (os_release, command) in [
            (
                "PRETTY_NAME=\"Debian GNU/Linux 13\"\nID=debian\n",
                "apt-get update && apt-get install -y libatomic1",
            ),
            (
                "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n",
                "apt-get update && apt-get install -y libatomic1",
            ),
            ("ID=fedora\n", "dnf install -y libatomic"),
            (
                "ID=\"amzn\"\nID_LIKE=\"fedora\"\n",
                "dnf install -y libatomic",
            ),
            (
                "ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n",
                "dnf install -y libatomic",
            ),
            ("ID=alpine\n", "apk add libatomic"),
        ] {
            assert_eq!(
                remedy("libatomic.so.1", os_release),
                format!("Install it: {command}")
            );
        }
        assert_eq!(
            remedy("libgcc_s.so.1", "ID=alpine"),
            "Install it: apk add libgcc"
        );
        for (library, os_release) in [
            ("libatomic.so.1", "ID=nixos"),
            ("libatomic.so.1", ""),
            ("libfoo.so.9", "ID=debian"),
        ] {
            assert_eq!(
                remedy(library, os_release),
                format!("Install the package that provides {library}."),
                "a guessed package name sends the reader the wrong way"
            );
        }
    }
}
