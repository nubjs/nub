//! The look at a package after the first start of the machine since it was written.
//!
//! An install takes a package that is there for a whole one. But a file system may write the
//! name and the size of a new file to the disk well before its content, and a power cut in
//! between leaves the file empty. That always means that the machine is started again. So then
//! an install looks at all files of a package once, those in the store and those of its copy in
//! the shared virtual store. If they are whole, they have outlived the time in which that can
//! happen, and nobody has to look again.

use crate::cas::has_hash;
use crate::{Store, StoredFile};
use aube_util::env::is_ci;
use aube_util::fs::set_date;
use aube_util::uptime::{is_written_out, machine_start};
use rayon::prelude::*;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// What the date of a package says after that look: 1985-10-26, which npm gives to all files that
/// it packs. It needs no clock, and it's kept where a cache is saved and restored.
const LOOKED_AT: Duration = Duration::from_secs(499_162_500);

impl Store {
    /// Whether the `files` of a package are whole, as far as a power cut goes. The date of `kept`,
    /// its index or the folder of its copy, says whether that is known already.
    pub(crate) fn outlived_a_start<'f, P: AsRef<Path> + Send>(
        &self,
        kept: &Path,
        files: impl FnOnce() -> Vec<(P, &'f StoredFile)>,
    ) -> bool {
        let Ok(written) = kept.metadata().and_then(|found| found.modified()) else {
            return true;
        };
        let looked_at = SystemTime::UNIX_EPOCH + LOOKED_AT;
        let is_new =
            machine_start().is_none_or(|start| (start..=SystemTime::now()).contains(&written));
        let look_is_due = written != looked_at
            && !is_new
            && self.prepare_for_write().is_ok()
            // Not in another user's store, say, where every install would look again.
            && set_date(kept, written).is_ok();
        if !look_is_due {
            return true;
        }
        // A file's own date doesn't say it, since Windows gives a copy the date of the original.
        // A CI job has a new machine, and often a cache that an earlier one saved.
        let size_will_do = is_ci() || is_written_out(written);
        // Packages are looked at in parallel too, so a small one isn't divided.
        let is_whole = files()
            .into_par_iter()
            .with_min_len(64)
            .all(|(path, file)| {
                let path = path.as_ref();
                path.metadata()
                    .is_ok_and(|found| file.size.is_none_or(|size| size == found.len()))
                    && (size_will_do || has_hash(path, &file.hex_hash))
            });
        if is_whole {
            let _ = set_date(kept, looked_at);
        }
        is_whole
    }
}
