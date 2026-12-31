//! A stack of its own for an install that another install waits for.
//!
//! A git dependency that builds itself is installed as a project first, and a jailed build
//! can need node-gyp installed. An install takes a large part of a stack. Polled inside the
//! other one, it would take as much again from a caller that can be on a thread with the
//! 2 MB that Tokio gives.

use crate::commands::settings_context::{
    embedder_install_overrides, scope_embedder_install_overrides,
};
use crate::diagnostic::IntoDiagnostic;
use miette::{WrapErr, miette};
use std::future::Future;

/// What the main thread has on Linux and macOS.
const STACK_SIZE: usize = 8 * 1024 * 1024;

/// Wait for the install that `start` makes, on a thread of its own.
///
/// It stays on the caller's runtime, whose connections it shares, and has the caller's
/// script settings, embedder runtime, and storage paths. If nobody waits for it any more,
/// it stops where a future that is dropped would.
pub(super) async fn run<T, F>(start: impl FnOnce() -> F + Send + 'static) -> miette::Result<T>
where
    T: Send + 'static,
    F: Future<Output = miette::Result<T>>,
{
    let scripts = aube_scripts::CurrentScope::capture();
    let embedder_runtime = crate::runtime::per_call_runtime();
    let storage = embedder_install_overrides();
    let runtime = tokio::runtime::Handle::current();
    let (mut done, result) = tokio::sync::oneshot::channel();
    let install = move || {
        runtime.block_on(async {
            // On the heap: a build without optimizations keeps a copy of the whole future in
            // the frame of each function that hands it on.
            let install = Box::pin(start());
            let install = scope_embedder_install_overrides(
                storage,
                crate::runtime::with_per_call(embedder_runtime, scripts.run(install)),
            );
            tokio::select! {
                result = install => {
                    let _ = done.send(result);
                }
                () = done.closed() => {}
            }
        });
    };
    std::thread::Builder::new()
        .name("install".to_string())
        .stack_size(STACK_SIZE)
        .spawn(install)
        .into_diagnostic()
        .wrap_err("could not start a thread for an install")?;
    result
        .await
        .unwrap_or_else(|_| Err(miette!("an install that this one waits for has crashed")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::install::EmbedderInstallOverrides;
    use std::time::Duration;

    #[tokio::test]
    async fn the_install_has_the_callers_storage_paths() {
        let paths = EmbedderInstallOverrides {
            store_dir: Some("/store".into()),
            ..Default::default()
        };
        let install = run(|| async { Ok(embedder_install_overrides().store_dir) });
        let store = scope_embedder_install_overrides(paths, install).await;
        assert_eq!(store.unwrap(), Some("/store".into()));
    }

    #[tokio::test]
    async fn the_install_stops_if_nobody_waits_for_it() {
        let (running, stopped) = tokio::sync::oneshot::channel::<()>();
        let install = run(|| async {
            let _running = running;
            std::future::pending::<miette::Result<()>>().await
        });
        let waited = tokio::time::timeout(Duration::from_millis(20), install).await;
        assert!(waited.is_err());
        let stopped = tokio::time::timeout(Duration::from_secs(30), stopped).await;
        assert!(stopped.expect("the install still runs").is_err());
    }
}
