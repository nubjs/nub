//! Which of the installer's open files a lifecycle script gets.
#![cfg(target_os = "macos")]

use aube_scripts::{LifecycleHook, run_dep_hook};

/// macOS opens a pipe first and marks it closed-on-exec second. A script that starts in
/// between must not get it: an install would wait on that pipe for as long as a daemon the
/// script left behind runs. The pipe here is never marked.
#[tokio::test]
async fn a_script_does_not_get_a_pipe_that_another_thread_is_opening() {
    nub_given_files::remember();
    let mut ends = [0; 2];
    // SAFETY: a plain call, given room for two.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);

    let root = std::env::temp_dir().join(format!("given-files-{}", std::process::id()));
    let package = root.join("node_modules/pkg");
    std::fs::create_dir_all(&package).unwrap();
    let manifest = serde_json::json!({
        "name": "pkg",
        "version": "1.0.0",
        "scripts": { "postinstall": format!("[ ! -e /dev/fd/{} ]", ends[1]) },
    });
    let manifest = serde_json::from_value(manifest).unwrap();
    let hook = LifecycleHook::PostInstall;
    let ran = run_dep_hook(&package, &root, "node_modules", &manifest, hook, &[], None).await;
    std::fs::remove_dir_all(&root).unwrap();
    assert!(
        matches!(ran, Ok(true)),
        "the script got the installer's pipe: {ran:?}"
    );
}
