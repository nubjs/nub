//! The moments at which the shims of `nub pm shim` and `nub node shim` are linked to a
//! newer nub ([`nub_core::pm::shim_origin`]).

use std::env;
use std::path::Path;

use nub_core::pm::shim_origin;

/// What `npm/nub/postinstall.js`, `install.sh` and `install.ps1` start the nub with that
/// they just installed.
pub const VERB: &str = "__renew-shims";

/// Set by `npm/nub/bin/launch.js` for a global install. npm 12 and pnpm run no install
/// script, so that is the first code of the new version to run.
const ASKED: &str = "__NUB_RENEW_SHIMS";

/// Returns the exit code if this process was a shim of an older nub, and the newer one has
/// done its work instead.
///
/// # Safety
///
/// Changes the environment, so no other thread may exist yet.
pub unsafe fn at_start() -> Option<i32> {
    if env::var_os(ASKED).is_some() {
        // SAFETY: upheld by the caller.
        unsafe { env::remove_var(ASKED) };
        if let Ok(binary) = nub_core::node::spawn::current_nub_binary() {
            shim_origin::renew_all(&binary);
        }
        return None;
    }
    let shim = shim_origin::renewed()?;
    // If it can't be started, the old one still can do the work.
    crate::cli::exec_program(&shim, env::args_os().skip(1), &[]).ok()
}

/// After an install or an update by nub itself, or by one of its installers.
pub fn after_install(binary: &Path) {
    for (dir, result) in shim_origin::renew_all(binary) {
        let dir = dir.display();
        match result {
            Ok(()) => println!("re-linked the shims in {dir}"),
            Err(e) => eprintln!(
                "could not re-link the shims in {dir}: {e:#} — run `nub pm shim` or `nub node shim`."
            ),
        }
    }
}
