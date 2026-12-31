//! The install of a git dependency's checkout, which its `prepare` needs, runs
//! in a Nub process of its own.
//!
//! The engine learns a project's identity, overrides, config files, registries
//! and setting defaults once per process ([`super::engine_session`]). A checkout
//! installed in the process of the project that depends on it was read with that
//! project's: its overrides replaced the checkout's dependencies, and a pnpm
//! repository lost its catalogs inside an npm project. npm and pnpm run an install
//! there as a process too.
//!
//! What the project still decides about it: which builds are approved and whether
//! scripts run ([`GitCheckout`]), the Node that runs them, since what they build
//! is loaded by the project's, the release age its `nub.jsonc` asks for
//! ([`Requester`]), and in the project of a package manager that exports its settings
//! to that process, some of those ([`aube_util::CheckoutSettings`]).

use std::future::Future;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use aube::commands::install::GitCheckout;
use aube::diagnostic::IntoDiagnostic;
use miette::WrapErr;

/// The hidden verb the process is started with. The request is on its stdin, so
/// no approval key, which may be a URL with credentials, is on a command line.
pub(crate) const VERB: &str = "__git-checkout";

#[derive(serde::Serialize, serde::Deserialize)]
struct Request {
    checkout: GitCheckout,
    requester: Requester,
    lifecycle: super::RoutedLifecycle,
}

/// What a checkout takes from the project whose dependency it is, or from the
/// one that leads there through other checkouts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Requester {
    /// The directory whose Node runs the scripts.
    pub(crate) node_from: PathBuf,
    /// The project's `minimumReleaseAge` settings of `nub.jsonc`. They cover
    /// everything its install downloads, and outrank the checkout's own.
    release_age: Vec<(String, String)>,
}

static REQUESTER: OnceLock<Requester> = OnceLock::new();

/// Set by the first session of the process. It can't be read off the process
/// later: `nubx` and a global install move to a directory of their own once
/// their session is open.
pub(crate) fn requester() -> Option<&'static Requester> {
    REQUESTER.get()
}

pub(crate) fn set_requester(node_from: &Path, project_config: &[(String, String)]) {
    let release_age = |(key, _): &&(String, String)| key.starts_with("minimumReleaseAge");
    let _ = REQUESTER.set(Requester {
        node_from: node_from.to_path_buf(),
        release_age: project_config.iter().filter(release_age).cloned().collect(),
    });
}

impl Requester {
    pub(crate) fn apply_release_age(&self, project_config: &mut Vec<(String, String)>) {
        if !self.release_age.is_empty() {
            project_config.retain(|(key, _)| !key.starts_with("minimumReleaseAge"));
            project_config.extend(self.release_age.iter().cloned());
        }
    }
}

/// Have the engine prepare checkouts here. Set once, so a session may call it
/// again.
pub(crate) fn register() {
    aube::commands::install::set_checkout_preparer(prepare);
}

fn prepare(checkout: GitCheckout) -> Pin<Box<dyn Future<Output = miette::Result<()>> + Send>> {
    Box::pin(async move {
        let requester = requester().cloned();
        let request = Request {
            requester: requester.expect("a session is open while its install runs"),
            checkout,
            lifecycle: super::RoutedLifecycle::current(),
        };
        let command = command(&request)
            .into_diagnostic()
            .wrap_err("could not start the install of the checkout")?;
        let status = aube_scripts::run_part_of_install(command, VERB)
            .await
            .map_err(miette::Report::new)?;
        if status.success() {
            return Ok(());
        }
        // The process has printed why. Its exit code becomes this one's.
        Err(miette::Report::new(aube_scripts::Error::NonZeroExit {
            script: "nub install".to_string(),
            code: aube_scripts::exit_code_from_status(status),
        }))
    })
}

fn command(request: &Request) -> std::io::Result<tokio::process::Command> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(&serde_json::to_vec(request)?)?;
    stdin.rewind()?;
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    let requester = super::lifecycle_node_anchor(&request.requester.node_from);
    command
        .envs(super::installed_for(&requester))
        .env(
            nub_core::node::discovery::GIT_CHECKOUT_ENV,
            &request.checkout.dir,
        )
        .arg(VERB)
        .args(super::output::in_effect())
        .stdin(std::process::Stdio::from(stdin));
    Ok(command)
}

pub(crate) fn run(output: &[String]) -> Result<i32> {
    if let Err(code) = super::output::set_ahead(false, output) {
        return Ok(code);
    }
    let request: Request = serde_json::from_reader(std::io::stdin().lock())
        .map_err(|error| anyhow!("`{VERB}` is for an install to start: {error}"))?;
    request.lifecycle.apply();
    let _ = REQUESTER.set(request.requester);
    let session = super::engine_session_git_checkout(&request.checkout.dir)?;
    // The install that waits for this one has the progress display.
    clx::progress::set_output(clx::progress::ProgressOutput::Text);
    let result = {
        let _output = super::output::OutputFlags::default().apply();
        let checkout = aube::commands::install::prepare_checkout(request.checkout);
        session.runtime.block_on(checkout)
    };
    Ok(match result {
        Ok(()) => 0,
        Err(report) => super::present::emit_report(&report),
    })
}
