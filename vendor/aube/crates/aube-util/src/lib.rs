// `println!` and its siblings wait for a slow reader. Unit tests keep std's, whose text the
// harness captures.
#[cfg_attr(not(test), macro_use)]
extern crate nub_output;

pub mod adaptive;
pub mod age_gate;
pub mod agent_sandbox;
pub mod buf;
pub mod cache;
pub mod collate;
pub mod collections;
pub mod concurrency;
pub mod diag;
pub mod diag_kernel;
pub mod engine_context;
pub mod env;
/// Where a home folder is, one name per question; shared with nub-core.
pub use nub_home as home;
/// The host guard every persistent-environment write and third-party download
/// in the engine passes through; shared with nub-core so both enforce one rule.
pub use nub_host_guard as host_guard;
/// The one reader of every `package.json`; shared with nub-core.
pub use nub_package_json as package_json;

// Convenience re-exports of the diagnostics public API so binaries can
// reference `aube_util::DiagConfig` instead of `aube_util::diag::DiagConfig`.
pub use diag::{DiagConfig, Slot, Span, jstr};

// Convenience re-exports for the age-gate sinks (the embedder seam the resolver
// records immature loose-mode picks, and gate-steered `latest` downgrades, into).
pub use age_gate::{
    AgeGateDowngrade, age_gated_fallback_picks, arm_age_gate_downgrade_collection,
    arm_age_gated_fallback_pick_collection, record_age_gate_downgrade,
    record_age_gated_fallback_pick, take_age_gate_downgrades, take_age_gated_fallback_picks,
};
pub mod fs;
pub mod fs_atomic;
pub mod hash;
pub mod http;
pub mod identity;
pub mod io;

// Convenience re-exports so consumers can reference `aube_util::Embedder`
// / `aube_util::embedder()` without naming the module.
pub use identity::{
    AUBE, Embedder, cmd, embedder, lockfile_basename, prog, set_embedder, workspace_markers,
};

// Convenience re-exports for the runtime embedder seam (the per-invocation
// counterpart to `Embedder`).
pub use engine_context::{
    AddConvention, Allow, AllowedSources, BundledPackageExtensions, CandidatePeers,
    CheckoutSettings, CliSupportedArchitectures, EngineContext, ExtensionDialect, LockfilePlace,
    ManifestExtensions, NamelessMembers, OverridesHome, PNPM_MANIFEST_SETTINGS, PackJson,
    PeerHoisting, PendingNode, PnpmRelease, PnpmYamlWriter, RebuildHooks, RootPathPeers,
    ScriptShell, TagStandIn, WorkspaceMembership, WorkspaceNpmrc, engine_context, pnpm_yaml_since,
    set_engine_context, update_engine_context,
};
pub use named_registry::{NamedRegistries, NamedRegistry};
pub mod name_match;
pub mod named_registry;
mod network;
pub mod overrides;
pub mod path;
pub mod path_glob;
pub mod pkg;
pub mod snapshot;
pub mod terminal;
pub mod tree_lock;
pub mod uptime;
pub mod url;
mod version_weights;

pub use network::NetworkMode;
pub use version_weights::{
    ChosenVersions, FreesOverridden, KeepsPeers, KeptProviders, LockedPeers, LockedProviders,
    LockfileEdits, NarrowsPeers, PeersFrom, PeersWithoutInstall, RaisesLocked, RecordedCatalogs,
    VersionWeights, WholeSubtrees,
};

use serde::{Deserialize, Deserializer};

/// Deserialize npm platform fields (`os`, `cpu`, `libc`) from either a
/// string or an array of strings. Missing fields, nulls, and non-string
/// array entries mean "no constraint" and are dropped.
pub fn string_or_seq<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::String(s)) => vec![s],
        Some(serde_json::Value::Array(values)) => values
            .into_iter()
            .filter_map(|value| match value {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        Some(_) => Vec::new(),
    })
}
