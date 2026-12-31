//! A Node that starts from memory, for a machine where no folder can hold one: a container
//! whose files are read-only and whose `/tmp` is too, or is mounted `noexec`.
//!
//! This is the last resort. Every start unpacks Node again, and that copy takes up memory
//! until the program and all its forks have ended.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};

use anyhow::{Error, Result, anyhow};
use nub_core::compile::PayloadView;
use nub_core::node::startup;
use nub_core::resource_limits::memory_limit;

use crate::cache::{self, CacheError, Resolution};
use crate::libatomic;

const NOT_ALLOWED: &str = "this system starts no program from there";

pub struct NodeInMemory {
    file: File,
    no_folder: CacheError,
}

/// Also finds a folder for the program's own files, which Node only reads. Where one of the
/// two isn't possible, `no_folder` says why.
pub fn unpack<T>(
    view: &PayloadView<'_>,
    no_folder: CacheError,
    warm: &dyn Fn(&Path) -> Option<T>,
) -> Result<(Resolution<T>, NodeInMemory)> {
    let try_it = || -> Result<_, String> {
        let is_addon = |name: &str| name.ends_with(".node");
        if view.has_executable_file() || view.app_files.iter().any(|file| is_addon(&file.name)) {
            return Err("the program has files that only run from a folder".into());
        }
        if libatomic::for_node(&view.manifest).is_some() {
            return Err(format!("the system has no {}", libatomic::NAME));
        }
        // Once for this copy and once for what the program does.
        let needed = 2 * view.manifest.node_size;
        if let Some(limit) = memory_limit().filter(|limit| *limit < needed) {
            let (needed, limit) = (needed >> 20, limit >> 20);
            return Err(format!(
                "that takes {needed} MiB, and the memory limit is {limit} MiB"
            ));
        }
        let resolved = cache::resolve_for_data(crate::unpacked_app_size(view), warm)
            .map_err(|_| "no folder can hold the program's files".to_string())?;
        let file = create().map_err(|error| reason(&error))?;
        let frames = crate::node_frames(view).map_err(|error| format!("{error:#}"))?;
        crate::unpack_frames(&frames, &path(&file)).map_err(|error| format!("{error:#}"))?;
        Ok((resolved, file))
    };
    match try_it() {
        Ok((resolved, file)) => Ok((resolved, NodeInMemory { file, no_folder })),
        Err(why) => Err(explain(view, no_folder, why)),
    }
}

impl NodeInMemory {
    pub fn path(&self) -> PathBuf {
        path(&self.file)
    }

    pub fn did_not_start(self, view: &PayloadView<'_>, error: &io::Error) -> Error {
        explain(view, self.no_folder, reason(error))
    }
}

fn explain(view: &PayloadView<'_>, mut no_folder: CacheError, why: String) -> Error {
    no_folder.not_from_memory = Some(why);
    if !view.manifest.unpacks_for_node {
        return no_folder.into();
    }
    let line = startup::libatomic_requirement().other_line;
    anyhow!("{no_folder}\n\x20   - build with --target {line}, which leaves nothing to unpack")
}

fn reason(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => NOT_ALLOWED.into(),
        _ => error.to_string(),
    }
}

fn path(file: &File) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

/// A file without a name. The start of Node closes it, so the program inherits nothing.
fn create() -> io::Result<File> {
    // A number, because the C library of an old system has no function for it.
    // SAFETY: a NUL-terminated name and flags.
    let create = |flags: libc::c_uint| unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            c"node".as_ptr(),
            libc::MFD_CLOEXEC | flags,
        )
    };
    // Says that it will be started, which a system can demand. Linux knows it since 6.3.
    const MFD_EXEC: libc::c_uint = 0x10;
    let mut file = create(MFD_EXEC);
    if file < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        file = create(0);
    }
    if file < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the system just opened it, and nothing else has it.
    Ok(unsafe { File::from_raw_fd(file as i32) })
}
