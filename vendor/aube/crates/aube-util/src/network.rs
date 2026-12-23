use serde::{Deserialize, Serialize};

/// Whether a command may use the network.
///
/// Mirrors pnpm's `--offline` / `--prefer-offline`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkMode {
    /// Normal behavior: honor the packument TTL, revalidate with the
    /// registry when the cache is stale, fetch tarballs over the network.
    #[default]
    Online,
    /// Use the packument cache regardless of age; only hit the network when the
    /// package or a version in the wanted range isn't in it. Tarballs fall back
    /// to the network when the store doesn't already have them.
    PreferOffline,
    /// Never hit the network. A fetch, a git one included, fails with its
    /// crate's `Error::Offline` if the requested data isn't already on disk.
    Offline,
}
