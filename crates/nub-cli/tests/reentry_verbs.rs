//! Nub re-invokes ITSELF for internal handoffs, the engine's lazy node-gyp shims and
//! the install of a git dependency's checkout, via `current_exe()`. That path carries
//! whatever NAME nub is running under, and nub answers to four argv0 identities (`nub`,
//! `node`, `nubx`, a PM shim), so a hidden re-entry verb dispatched off the `nub` arm
//! alone silently misroutes under the other three.
//!
//! That is not hypothetical: it broke the first of them, and one for a process watcher that no
//! longer re-invokes nub. That one ran as a SCRIPT under the `node` shim, spawning a
//! workload plus another watcher per level until the process table was exhausted
//! (#517). This file covers the general invariant on every platform: a hidden re-entry
//! verb resolves to its handler under EVERY argv0 identity.

mod scratch;

/// Every name nub dispatches on in `Argv0::detect`.
const ARGV0_IDENTITIES: &[&str] = &["nub", "node", "nubx", "npm", "pnpm", "yarn"];

/// Each verb, and what its handler says when it is given nothing. That is the
/// cheapest proof the verb REACHED its handler: it bails before any work, so
/// the check needs no network, no cache, and no fixture. Every misroute
/// produces visibly different output — the PM engine's
/// `ERR_PNPM_*`, a Node `cjs/loader` throw, or nubx's
/// "refusing to download" registry fetch.
const VERBS: &[(&str, &str)] = &[
    ("__node-gyp-bootstrap", "usage: nub __node-gyp-bootstrap"),
    (
        "__git-checkout",
        "`__git-checkout` is for an install to start",
    ),
];

#[test]
fn a_reentry_verb_is_honored_under_every_argv0() {
    let nub = scratch::nub_binary();
    let dir = nub
        .parent()
        .unwrap()
        .join(format!("nub-reentry-argv0-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    for name in ARGV0_IDENTITIES {
        let aliased = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        // Hardlink, not copy: same filesystem, no multi-MB duplication per
        // name, and the same shape as nub's real PATH shims.
        std::fs::hard_link(&nub, &aliased).unwrap();
        for (verb, answer) in VERBS {
            let out = scratch::command(&aliased)
                .arg(verb)
                .current_dir(&dir)
                .stdin(std::process::Stdio::null())
                .output()
                .expect("spawn aliased nub");
            let merged = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                merged.contains(answer),
                "nub invoked as `{name}` did not route {verb} to its \
             handler — got: {merged}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without an answer the key has no number, and a job that restores an earlier Nub's
/// builds makes them again every time, with nothing to say why.
#[test]
fn setup_node_asks_nub_for_the_number_in_its_cache_key() {
    let out = scratch::nub().arg("__cache-revision").output().unwrap();
    let revision = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && revision.trim().parse::<u32>().is_ok(),
        "{out:?}"
    );
    assert!(include_str!("../../../setup-node/action.yml").contains("$(nub __cache-revision "));
}
