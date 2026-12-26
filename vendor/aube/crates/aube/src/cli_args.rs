//! Shared `usage_rs::Args` groups flattened into per-command argument structs.
//!
//! Flags here used to live as `global` on the top-level `Cli`,
//! which made every command's `--help` display the union of every flag
//! the binary accepted. Bucketing them into per-command groups keeps
//! `--help` focused on what each command actually consumes.
//!
//! Pre-subcommand placement (`aube --frozen-lockfile install`,
//! `aube --registry=URL install`, …) keeps working through the
//! argv-rewriting pass in `main::lift_per_subcommand_flags`, which
//! shifts these flags past the subcommand before usage parses argv.

use crate::commands;

// A group's `hide` twin is for a command that accepts the options, so a script
// passing them everywhere keeps working, but has no use for them. usage has no
// `hide` for a whole flattened group. (Plain `//`: a doc comment on an `Args`
// struct replaces the description of the command that flattens it.)
macro_rules! lockfile_args {
    ($name:ident $(, $hide:ident)?) => {
        #[derive(usage_rs::Args, Debug, Default, Clone, Copy)]
        #[usage(next_help_heading = "Lockfile")]
        pub struct $name {
            /// Fail if the lockfile is out of date.
            #[usage(long, $($hide,)? conflicts("--no-frozen-lockfile", "--prefer-frozen-lockfile"))]
            pub frozen_lockfile: bool,

            /// Resolve again and update the lockfile, keeping the versions it has.
            #[usage(long, $($hide,)? conflicts("--frozen-lockfile", "--prefer-frozen-lockfile"))]
            pub no_frozen_lockfile: bool,

            /// pnpm's `--prefer-frozen-lockfile=false`: re-resolve even when fresh.
            #[usage(
                long,
                hide,
                conflicts = "--frozen-lockfile",
                overrides = "--prefer-frozen-lockfile"
            )]
            pub no_prefer_frozen_lockfile: bool,

            /// Update the lockfile only when it is out of date.
            #[usage(
                long,
                $($hide,)?
                conflicts("--frozen-lockfile", "--no-frozen-lockfile"),
                overrides = "--no-prefer-frozen-lockfile"
            )]
            pub prefer_frozen_lockfile: bool,
        }

        impl $name {
            pub fn frozen_override(&self) -> Option<commands::install::FrozenOverride> {
                if self.frozen_lockfile {
                    Some(commands::install::FrozenOverride::Frozen)
                } else if self.no_frozen_lockfile {
                    Some(commands::install::FrozenOverride::No)
                } else if self.no_prefer_frozen_lockfile {
                    Some(commands::install::FrozenOverride::NoPrefer)
                } else if self.prefer_frozen_lockfile {
                    Some(commands::install::FrozenOverride::Prefer)
                } else {
                    None
                }
            }

            /// Wire the parsed lockfile flags into the process-global slot so
            /// install entry points (direct, chained, or auto-install) honor
            /// them. Call once at the start of run().
            pub fn install_overrides(&self) {
                commands::set_global_frozen_override(self.frozen_override());
            }
        }
    };
}
lockfile_args!(LockfileArgs);
lockfile_args!(HiddenLockfileArgs, hide);

/// What an install, or a command that ends in one, may take from the network.
#[derive(usage_rs::Args, Debug, Default, Clone, Copy)]
#[usage(next_help_heading = "Cache")]
pub struct OfflineArgs {
    /// Use only cached packages, and fail if one is missing.
    #[usage(long, conflicts = "--prefer-offline")]
    pub offline: bool,

    /// Use cached packages when possible, and the network for the rest.
    #[usage(long, conflicts = "--offline")]
    pub prefer_offline: bool,
}

impl OfflineArgs {
    pub fn mode(&self) -> aube_registry::NetworkMode {
        if self.offline {
            aube_registry::NetworkMode::Offline
        } else if self.prefer_offline {
            aube_registry::NetworkMode::PreferOffline
        } else {
            aube_registry::NetworkMode::Online
        }
    }

    /// Wire the mode into the process-global slot, which every registry client
    /// and every install a command starts by itself take it from. Call once at
    /// the start of run().
    pub fn install_overrides(&self) {
        commands::set_global_network_mode(self.mode());
    }
}

macro_rules! network_args {
    ($name:ident, registry: [$($registry:ident)?], fetch: [$($fetch:ident)?]) => {
        #[derive(usage_rs::Args, Debug, Default, Clone)]
        #[usage(next_help_heading = "Network")]
        pub struct $name {
            /// Number of times to retry a failed request.
            ///
            /// Overrides `fetchRetries` / `fetch-retries` from `.npmrc` /
            /// `aube-workspace.yaml` when set. Pair with `--fetch-timeout` to
            /// fail fast in scripted test runs.
            #[usage(long, value_name = "N", global $(, $fetch)?)]
            pub fetch_retries: Option<u64>,

            /// Multiply the wait by this much after each retry.
            ///
            /// Overrides `fetchRetryFactor` / `fetch-retry-factor` from
            /// `.npmrc` / `aube-workspace.yaml` when set. Integer-only;
            /// fractional values like `1.5` are rejected.
            #[usage(long, value_name = "N", global $(, $fetch)?)]
            pub fetch_retry_factor: Option<u64>,

            /// Longest wait between retries, in milliseconds.
            ///
            /// Overrides `fetchRetryMaxtimeout` / `fetch-retry-maxtimeout` from
            /// `.npmrc` / `aube-workspace.yaml` when set.
            #[usage(long, value_name = "MS", global $(, $fetch)?)]
            pub fetch_retry_maxtimeout: Option<u64>,

            /// Shortest wait between retries, in milliseconds.
            ///
            /// Overrides `fetchRetryMintimeout` / `fetch-retry-mintimeout` from
            /// `.npmrc` / `aube-workspace.yaml` when set.
            #[usage(long, value_name = "MS", global $(, $fetch)?)]
            pub fetch_retry_mintimeout: Option<u64>,

            /// How long the registry may stay silent, in milliseconds.
            ///
            /// Overrides `fetchTimeout` / `fetch-timeout` from `.npmrc` /
            /// `aube-workspace.yaml` when set. A download that keeps
            /// moving takes as long as it needs.
            #[usage(long, value_name = "MS", global $(, $fetch)?)]
            pub fetch_timeout: Option<u64>,

            /// Registry to use for this command.
            ///
            /// Use this npm registry URL for package metadata, tarballs,
            /// audit requests, dist-tags, and registry writes.
            #[usage(long, value_name = "URL", global $(, $registry)?)]
            pub registry: Option<String>,
        }

        impl $name {
            /// Extract `--fetch-*` flags into the `(name, value)` shape expected
            /// by `ResolveCtx::cli`. Keys match the `sources.cli` aliases declared
            /// for each setting in `settings.toml` (kebab-case).
            pub fn fetch_cli_flag_bag(&self) -> Vec<(String, String)> {
                let mut out = Vec::new();
                if let Some(v) = self.fetch_timeout {
                    out.push(("fetch-timeout".to_string(), v.to_string()));
                }
                if let Some(v) = self.fetch_retries {
                    out.push(("fetch-retries".to_string(), v.to_string()));
                }
                if let Some(v) = self.fetch_retry_factor {
                    out.push(("fetch-retry-factor".to_string(), v.to_string()));
                }
                if let Some(v) = self.fetch_retry_mintimeout {
                    out.push(("fetch-retry-mintimeout".to_string(), v.to_string()));
                }
                if let Some(v) = self.fetch_retry_maxtimeout {
                    out.push(("fetch-retry-maxtimeout".to_string(), v.to_string()));
                }
                out
            }

            /// Wire registry + fetch overrides into the process-global slots so
            /// downstream registry-client construction picks them up. Call once
            /// at the start of any command's `run()` that hits the network.
            pub fn install_overrides(&self) {
                commands::set_registry_override(self.registry.clone());
                commands::set_fetch_cli_overrides(self.fetch_cli_flag_bag());
            }
        }
    };
}
network_args!(NetworkArgs, registry: [], fetch: []);
network_args!(RegistryArgs, registry: [], fetch: [hide]);
network_args!(HiddenNetworkArgs, registry: [hide], fetch: [hide]);

// Hidden on every command: `install` and `ci` reject these, and among the
// commands that accept them only `dlx` acts on them.
#[derive(usage_rs::Args, Debug, Default, Clone, Copy)]
#[usage(next_help_heading = "Virtual store")]
pub struct VirtualStoreArgs {
    /// Keep packages inside the project instead of the global virtual store.
    ///
    /// Packages are materialized inside the project's virtual store
    /// instead of symlinked from the shared tree under
    /// `<cacheDir>/virtual-store/v1/` (by default
    /// `~/.cache/aube/virtual-store/v1/`).
    #[usage(long, long = "disable-gvs", conflicts = "--enable-gvs", hide)]
    pub disable_global_virtual_store: bool,

    /// Link packages from the global virtual store, even in CI.
    ///
    /// Overrides CI's default per-project materialization and the
    /// `disableGlobalVirtualStoreForPackages` auto-disable heuristic.
    #[usage(long, long = "enable-gvs", conflicts = "--disable-gvs", hide)]
    pub enable_global_virtual_store: bool,
}

impl VirtualStoreArgs {
    pub fn flags(&self) -> commands::install::GlobalVirtualStoreFlags {
        commands::install::GlobalVirtualStoreFlags {
            enable: self.enable_global_virtual_store,
            disable: self.disable_global_virtual_store,
        }
    }

    pub fn install_overrides(&self) {
        commands::set_global_virtual_store_flags(self.flags());
    }
}
