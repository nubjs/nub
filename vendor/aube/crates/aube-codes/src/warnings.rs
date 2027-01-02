//! Warning codes (`WARN_AUBE_*`).
//!
//! Same shape as `errors`: each constant value matches its
//! identifier; `ALL` carries the [`crate::CodeMeta`] entries the
//! generated docs page and self-tests consume. Warnings never
//! change exit status, so `exit_code` is always `None` here.

use crate::CodeMeta;

// ── pnpmfile / hooks ────────────────────────────────────────────────
pub const WARN_AUBE_PNPMFILE_STDERR_FORWARDER: &str = "WARN_AUBE_PNPMFILE_STDERR_FORWARDER";
pub const WARN_AUBE_PNPMFILE_CHECKSUM_FAILED: &str = "WARN_AUBE_PNPMFILE_CHECKSUM_FAILED";
pub const WARN_AUBE_HOOK_IMPORTER_MUTATED: &str = "WARN_AUBE_HOOK_IMPORTER_MUTATED";
pub const WARN_AUBE_HOOK_IMPORTER_ADDED: &str = "WARN_AUBE_HOOK_IMPORTER_ADDED";
pub const WARN_AUBE_HOOK_IDENTITY_REWRITTEN: &str = "WARN_AUBE_HOOK_IDENTITY_REWRITTEN";
pub const WARN_AUBE_HOOK_PACKAGE_ADDED: &str = "WARN_AUBE_HOOK_PACKAGE_ADDED";
#[rustfmt::skip] pub const WARN_AUBE_HOOK_PRE_RESOLUTION_MUTATED: &str = "WARN_AUBE_HOOK_PRE_RESOLUTION_MUTATED";

// ── install lifecycle ───────────────────────────────────────────────
pub const WARN_AUBE_IGNORED_BUILD_SCRIPTS: &str = "WARN_AUBE_IGNORED_BUILD_SCRIPTS";
pub const WARN_AUBE_DEFAULT_TRUST_BUILDS: &str = "WARN_AUBE_DEFAULT_TRUST_BUILDS";
#[rustfmt::skip] pub const WARN_AUBE_BUILD_NOT_ATTEMPTED: &str = "WARN_AUBE_BUILD_NOT_ATTEMPTED";
#[rustfmt::skip] pub const WARN_AUBE_OPTIONAL_BUILD_FAILED: &str = "WARN_AUBE_OPTIONAL_BUILD_FAILED";
pub const WARN_AUBE_EARLIER_BUILD_KEPT: &str = "WARN_AUBE_EARLIER_BUILD_KEPT";
#[rustfmt::skip] pub const WARN_AUBE_JAIL_LIMITS_ONLY_VARIABLES: &str = "WARN_AUBE_JAIL_LIMITS_ONLY_VARIABLES";
#[rustfmt::skip] pub const WARN_AUBE_NODE_GYP_BOOTSTRAP_FAILED: &str = "WARN_AUBE_NODE_GYP_BOOTSTRAP_FAILED";
pub const WARN_AUBE_DEPRECATED_PACKAGE: &str = "WARN_AUBE_DEPRECATED_PACKAGE";
pub const WARN_AUBE_DEPRECATED_PACKAGE_SUMMARY: &str = "WARN_AUBE_DEPRECATED_PACKAGE_SUMMARY";
#[rustfmt::skip] pub const WARN_AUBE_SUSPICIOUS_LIFECYCLE_SCRIPT: &str = "WARN_AUBE_SUSPICIOUS_LIFECYCLE_SCRIPT";
#[rustfmt::skip] pub const WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE: &str = "WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE";
pub const WARN_AUBE_MISSING_INTEGRITY: &str = "WARN_AUBE_MISSING_INTEGRITY";
pub const WARN_AUBE_ADD_ROLLBACK_FAILED: &str = "WARN_AUBE_ADD_ROLLBACK_FAILED";
pub const WARN_AUBE_CACHE_WRITE_FAILED: &str = "WARN_AUBE_CACHE_WRITE_FAILED";
pub const WARN_AUBE_CLONE_STRATEGY_FALLBACK: &str = "WARN_AUBE_CLONE_STRATEGY_FALLBACK";
pub const WARN_AUBE_LTHASH_MISMATCH: &str = "WARN_AUBE_LTHASH_MISMATCH";
pub const WARN_AUBE_DELTA_INVALIDATE_FAILED: &str = "WARN_AUBE_DELTA_INVALIDATE_FAILED";
pub const WARN_AUBE_GVS_INCOMPATIBLE: &str = "WARN_AUBE_GVS_INCOMPATIBLE";
pub const WARN_AUBE_GVS_MODE_CHANGED: &str = "WARN_AUBE_GVS_MODE_CHANGED";
pub const WARN_AUBE_GVS_CROSS_VOLUME: &str = "WARN_AUBE_GVS_CROSS_VOLUME";
pub const WARN_AUBE_FOLDER_LINKS_UNSUPPORTED: &str = "WARN_AUBE_FOLDER_LINKS_UNSUPPORTED";
#[rustfmt::skip] pub const WARN_AUBE_QUARANTINE_STRIP_FAILED: &str = "WARN_AUBE_QUARANTINE_STRIP_FAILED";
pub const WARN_AUBE_STORE_PRUNE_ENTRY_DISAPPEARED: &str = "WARN_AUBE_STORE_PRUNE_ENTRY_DISAPPEARED";

// ── settings / config validation ────────────────────────────────────
pub const WARN_AUBE_INVALID_CONCURRENCY: &str = "WARN_AUBE_INVALID_CONCURRENCY";
pub const WARN_AUBE_INVALID_TRUST_POLICY: &str = "WARN_AUBE_INVALID_TRUST_POLICY";
pub const WARN_AUBE_INVALID_BUNDLED_PACKAGE_EXTENSION: &str =
    "WARN_AUBE_INVALID_BUNDLED_PACKAGE_EXTENSION";
pub const WARN_AUBE_IGNORED_PACKAGE_EXTENSION: &str = "WARN_AUBE_IGNORED_PACKAGE_EXTENSION";
pub const WARN_AUBE_INVALID_MINIMUM_RELEASE_AGE_EXCLUDE: &str =
    "WARN_AUBE_INVALID_MINIMUM_RELEASE_AGE_EXCLUDE";
pub const WARN_AUBE_RELEASE_AGE_MISSING_TIME: &str = "WARN_AUBE_RELEASE_AGE_MISSING_TIME";
pub const WARN_AUBE_OVERRIDE_MISSING_DEP: &str = "WARN_AUBE_OVERRIDE_MISSING_DEP";
pub const WARN_AUBE_OVERRIDE_DOLLAR_REF_DEPRECATED: &str =
    "WARN_AUBE_OVERRIDE_DOLLAR_REF_DEPRECATED";
pub const WARN_AUBE_UNUSED_PATCH: &str = "WARN_AUBE_UNUSED_PATCH";
pub const WARN_AUBE_PATCH_NOT_APPLIED: &str = "WARN_AUBE_PATCH_NOT_APPLIED";
pub const WARN_AUBE_INVALID_SAVE_PREFIX: &str = "WARN_AUBE_INVALID_SAVE_PREFIX";
pub const WARN_AUBE_CONCURRENCY_ENV_INVALID: &str = "WARN_AUBE_CONCURRENCY_ENV_INVALID";
pub const WARN_AUBE_MANAGED_CONFIG_ENFORCED: &str = "WARN_AUBE_MANAGED_CONFIG_ENFORCED";
pub const WARN_AUBE_INVALID_NAMED_REGISTRY_URL: &str = "WARN_AUBE_INVALID_NAMED_REGISTRY_URL";
pub const WARN_AUBE_CATALOG_IN_YARNRC: &str = "WARN_AUBE_CATALOG_IN_YARNRC";

// ── update / prerelease ─────────────────────────────────────────────
pub const WARN_AUBE_PRERELEASE_CHECK_SKIPPED: &str = "WARN_AUBE_PRERELEASE_CHECK_SKIPPED";
pub const WARN_AUBE_MINIMUM_RELEASE_AGE_BLOCKED_UPDATE: &str =
    "WARN_AUBE_MINIMUM_RELEASE_AGE_BLOCKED_UPDATE";
pub const WARN_AUBE_WORKSPACE_PACKAGE_MISSING_NAME: &str =
    "WARN_AUBE_WORKSPACE_PACKAGE_MISSING_NAME";

// ── audit / npmrc ───────────────────────────────────────────────────
pub const WARN_AUBE_AUDIT_FETCH_FAILED: &str = "WARN_AUBE_AUDIT_FETCH_FAILED";
pub const WARN_AUBE_TOKEN_CHMOD_FAILED: &str = "WARN_AUBE_TOKEN_CHMOD_FAILED";

// ── registry config (trust gates + validation) ──────────────────────
pub const WARN_AUBE_UNTRUSTED_PROXY: &str = "WARN_AUBE_UNTRUSTED_PROXY";
pub const WARN_AUBE_UNTRUSTED_STRICT_SSL_DISABLE: &str = "WARN_AUBE_UNTRUSTED_STRICT_SSL_DISABLE";
pub const WARN_AUBE_INVALID_LOCAL_ADDRESS: &str = "WARN_AUBE_INVALID_LOCAL_ADDRESS";
pub const WARN_AUBE_INVALID_MAXSOCKETS: &str = "WARN_AUBE_INVALID_MAXSOCKETS";
pub const WARN_AUBE_UNSCOPED_AUTH_RESCOPED: &str = "WARN_AUBE_UNSCOPED_AUTH_RESCOPED";
pub const WARN_AUBE_UNTRUSTED_AUTH_ENV: &str = "WARN_AUBE_UNTRUSTED_AUTH_ENV";
pub const WARN_AUBE_UNTRUSTED_TOKEN_HELPER: &str = "WARN_AUBE_UNTRUSTED_TOKEN_HELPER";
pub const WARN_AUBE_INVALID_TOKEN_HELPER: &str = "WARN_AUBE_INVALID_TOKEN_HELPER";
pub const WARN_AUBE_TOKEN_HELPER_SPAWN_FAILED: &str = "WARN_AUBE_TOKEN_HELPER_SPAWN_FAILED";
pub const WARN_AUBE_TOKEN_HELPER_NON_ZERO_EXIT: &str = "WARN_AUBE_TOKEN_HELPER_NON_ZERO_EXIT";

// ── registry HTTP retries ───────────────────────────────────────────
pub const WARN_AUBE_HTTP_RETRY_TRANSIENT: &str = "WARN_AUBE_HTTP_RETRY_TRANSIENT";
pub const WARN_AUBE_HTTP_RETRY_TRANSPORT: &str = "WARN_AUBE_HTTP_RETRY_TRANSPORT";
pub const WARN_AUBE_HTTP_RETRY_BODY_READ: &str = "WARN_AUBE_HTTP_RETRY_BODY_READ";
pub const WARN_AUBE_HTTP_RETRY_BODY_DECODE: &str = "WARN_AUBE_HTTP_RETRY_BODY_DECODE";

// ── store ───────────────────────────────────────────────────────────
pub const WARN_AUBE_STORE_FALLBACK: &str = "WARN_AUBE_STORE_FALLBACK";

// ── registry caching / perf ─────────────────────────────────────────
pub const WARN_AUBE_PACKUMENT_CACHE_WRITE: &str = "WARN_AUBE_PACKUMENT_CACHE_WRITE";
pub const WARN_AUBE_SLOW_METADATA: &str = "WARN_AUBE_SLOW_METADATA";
pub const WARN_AUBE_SLOW_TARBALL: &str = "WARN_AUBE_SLOW_TARBALL";

// ── registry TLS / proxy config ─────────────────────────────────────
pub const WARN_AUBE_INVALID_HTTPS_PROXY: &str = "WARN_AUBE_INVALID_HTTPS_PROXY";
pub const WARN_AUBE_INVALID_HTTP_PROXY: &str = "WARN_AUBE_INVALID_HTTP_PROXY";
pub const WARN_AUBE_INVALID_CA: &str = "WARN_AUBE_INVALID_CA";
pub const WARN_AUBE_INVALID_CAFILE: &str = "WARN_AUBE_INVALID_CAFILE";
pub const WARN_AUBE_UNREADABLE_CAFILE: &str = "WARN_AUBE_UNREADABLE_CAFILE";
pub const WARN_AUBE_INVALID_CLIENT_CERT: &str = "WARN_AUBE_INVALID_CLIENT_CERT";

// ── resolver ────────────────────────────────────────────────────────
pub const WARN_AUBE_UNSUPPORTED_PLATFORM_INSTALL: &str = "WARN_AUBE_UNSUPPORTED_PLATFORM_INSTALL";
#[rustfmt::skip] pub const WARN_AUBE_SKIPPED_OPTIONAL_NO_MATCHING_VERSION: &str = "WARN_AUBE_SKIPPED_OPTIONAL_NO_MATCHING_VERSION";
#[rustfmt::skip] pub const WARN_AUBE_SKIPPED_OPTIONAL_OFFLINE: &str = "WARN_AUBE_SKIPPED_OPTIONAL_OFFLINE";
pub const WARN_AUBE_OPTIONAL_NOT_FETCHED: &str = "WARN_AUBE_OPTIONAL_NOT_FETCHED";
pub const WARN_AUBE_EXOTIC_SUBDEP_SKIPPED: &str = "WARN_AUBE_EXOTIC_SUBDEP_SKIPPED";
#[rustfmt::skip] pub const WARN_AUBE_TRUST_DOWNGRADE_SKIPPED: &str = "WARN_AUBE_TRUST_DOWNGRADE_SKIPPED";

// ── lockfile ────────────────────────────────────────────────────────
pub const WARN_AUBE_LOCKFILE_MERGE_CONFLICT: &str = "WARN_AUBE_LOCKFILE_MERGE_CONFLICT";
pub const WARN_AUBE_LOCKFILE_MERGE_CLEANUP_FAILED: &str = "WARN_AUBE_LOCKFILE_MERGE_CLEANUP_FAILED";
pub const WARN_AUBE_LOCKFILE_CONFLICT_MARKERS: &str = "WARN_AUBE_LOCKFILE_CONFLICT_MARKERS";
pub const WARN_AUBE_LOCKFILE_IGNORED: &str = "WARN_AUBE_LOCKFILE_IGNORED";
pub const WARN_AUBE_PROJECT_NOT_IN_LOCKFILE: &str = "WARN_AUBE_PROJECT_NOT_IN_LOCKFILE";
pub const WARN_AUBE_OPTIONAL_NOT_IN_LOCKFILE: &str = "WARN_AUBE_OPTIONAL_NOT_IN_LOCKFILE";
pub const WARN_AUBE_YARN_BERRY_UNSUPPORTED: &str = "WARN_AUBE_YARN_BERRY_UNSUPPORTED";
#[rustfmt::skip] pub const WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE: &str = "WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE";
pub const WARN_AUBE_GIT_COMMIT_GONE: &str = "WARN_AUBE_GIT_COMMIT_GONE";
#[rustfmt::skip] pub const WARN_AUBE_YARN_ONE_VERSION_PER_RANGE: &str = "WARN_AUBE_YARN_ONE_VERSION_PER_RANGE";
#[rustfmt::skip] pub const WARN_AUBE_LOCKFILE_UNSUPPORTED_SOURCE: &str = "WARN_AUBE_LOCKFILE_UNSUPPORTED_SOURCE";
pub const WARN_AUBE_LOCKFILE_MALFORMED_PEER_SUFFIX: &str =
    "WARN_AUBE_LOCKFILE_MALFORMED_PEER_SUFFIX";
pub const WARN_AUBE_GLOBAL_OUTDATED_NO_LOCKFILE: &str = "WARN_AUBE_GLOBAL_OUTDATED_NO_LOCKFILE";
pub const WARN_AUBE_LOCKFILE_LEGACY_INCOMPLETE_GRAPH: &str =
    "WARN_AUBE_LOCKFILE_LEGACY_INCOMPLETE_GRAPH";
pub const WARN_AUBE_PACKAGE_MANAGER_PIN_NOT_RECORDED: &str =
    "WARN_AUBE_PACKAGE_MANAGER_PIN_NOT_RECORDED";
pub const WARN_AUBE_BUNDLED_PACKAGES_NOT_RECORDED: &str = "WARN_AUBE_BUNDLED_PACKAGES_NOT_RECORDED";

// ── global installs ─────────────────────────────────────────────────
pub const WARN_AUBE_GLOBAL_DIR_LEGACY_LOCATION: &str = "WARN_AUBE_GLOBAL_DIR_LEGACY_LOCATION";
pub const WARN_AUBE_GLOBAL_BIN_DIR_NOT_ON_PATH: &str = "WARN_AUBE_GLOBAL_BIN_DIR_NOT_ON_PATH";
pub const WARN_AUBE_GLOBAL_GROUP_REPLACED: &str = "WARN_AUBE_GLOBAL_GROUP_REPLACED";

// ── progress UI ─────────────────────────────────────────────────────
pub const WARN_AUBE_PROGRESS_OVERFLOW: &str = "WARN_AUBE_PROGRESS_OVERFLOW";

// ── workspace recursion ─────────────────────────────────────────────
pub const WARN_AUBE_WORKSPACE_TOPO_CYCLE: &str = "WARN_AUBE_WORKSPACE_TOPO_CYCLE";

// ── supply chain (add-time) ─────────────────────────────────────────
pub const WARN_AUBE_LOW_DOWNLOAD_PACKAGE: &str = "WARN_AUBE_LOW_DOWNLOAD_PACKAGE";
pub const WARN_AUBE_SIMILAR_PACKAGE_NAME: &str = "WARN_AUBE_SIMILAR_PACKAGE_NAME";
pub const WARN_AUBE_NEW_PACKAGE_NAME: &str = "WARN_AUBE_NEW_PACKAGE_NAME";
pub const WARN_AUBE_ADVISORY_CHECK_FAILED: &str = "WARN_AUBE_ADVISORY_CHECK_FAILED";
pub const WARN_AUBE_OSV_MIRROR_REFRESH_FAILED: &str = "WARN_AUBE_OSV_MIRROR_REFRESH_FAILED";
pub const WARN_AUBE_OSV_BLOOM_REFRESH_FAILED: &str = "WARN_AUBE_OSV_BLOOM_REFRESH_FAILED";
pub const WARN_AUBE_SECURITY_SCANNER_FINDING: &str = "WARN_AUBE_SECURITY_SCANNER_FINDING";
pub const WARN_AUBE_PACKAGE_FROM_WRONG_REGISTRY: &str = "WARN_AUBE_PACKAGE_FROM_WRONG_REGISTRY";
pub const WARN_AUBE_NAMED_REGISTRIES_MERGED: &str = "WARN_AUBE_NAMED_REGISTRIES_MERGED";

// ── linker ──────────────────────────────────────────────────────────
#[rustfmt::skip] pub const WARN_AUBE_BIN_SHIM_NAME_IS_INTERPRETER: &str = "WARN_AUBE_BIN_SHIM_NAME_IS_INTERPRETER";
pub const WARN_AUBE_DEPENDENCY_NOT_LINKED: &str = "WARN_AUBE_DEPENDENCY_NOT_LINKED";

// ── node runtime ────────────────────────────────────────────────────
#[rustfmt::skip] pub const WARN_AUBE_RUNTIME_VERSION_MISMATCH: &str = "WARN_AUBE_RUNTIME_VERSION_MISMATCH";
pub const WARN_AUBE_RUNTIME_MISE_FALLBACK: &str = "WARN_AUBE_RUNTIME_MISE_FALLBACK";
#[rustfmt::skip] pub const WARN_AUBE_RUNTIME_PIN_NOT_RECORDED: &str = "WARN_AUBE_RUNTIME_PIN_NOT_RECORDED";

// ── pack / publish ──────────────────────────────────────────────────
#[rustfmt::skip] pub const WARN_AUBE_BUNDLED_DEPENDENCY_NOT_INSTALLED: &str = "WARN_AUBE_BUNDLED_DEPENDENCY_NOT_INSTALLED";
#[rustfmt::skip] pub const WARN_AUBE_PUBLISH_REGISTRY_OVERRULED: &str = "WARN_AUBE_PUBLISH_REGISTRY_OVERRULED";

/// Stable category labels that group codes in the generated docs.
/// Public so the docs generator can iterate them deterministically.
pub mod category {
    pub const PNPMFILE_HOOKS: &str = "pnpmfile / hooks";
    pub const INSTALL_LIFECYCLE: &str = "Install lifecycle";
    pub const STORE: &str = "Store maintenance";
    pub const SETTINGS_CONFIG: &str = "Settings / config validation";
    pub const UPDATE_PRERELEASE: &str = "Update / prerelease";
    pub const AUDIT_NPMRC: &str = "Audit / npmrc";
    pub const REGISTRY_CONFIG: &str = "Registry config (trust gates)";
    pub const HTTP_RETRIES: &str = "Registry HTTP retries";
    pub const REGISTRY_PERF: &str = "Registry caching / perf";
    pub const REGISTRY_TLS: &str = "Registry TLS / proxy";
    pub const RESOLVER: &str = "Resolver";
    pub const LOCKFILE: &str = "Lockfile";
    pub const PROGRESS_UI: &str = "Progress UI";
    pub const WORKSPACE_RECURSION: &str = "Workspace recursion";
    pub const SUPPLY_CHAIN: &str = "Supply chain (add-time)";
    pub const LINKER: &str = "Linker";
    pub const NODE_RUNTIME: &str = "Node runtime";
    pub const GLOBAL_INSTALLS: &str = "Global installs";
    pub const PACK_PUBLISH: &str = "Pack / publish";
}

/// Registry of every warning code with its category and description.
/// Walked by the `generate-error-codes-docs` binary and by the
/// self-tests in `lib.rs`. New codes must be added here.
pub const ALL: &[CodeMeta] = &[
    // pnpmfile / hooks
    CodeMeta {
        name: WARN_AUBE_PNPMFILE_STDERR_FORWARDER,
        category: category::PNPMFILE_HOOKS,
        description: "The background task forwarding pnpmfile stderr panicked.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_PNPMFILE_CHECKSUM_FAILED,
        category: category::PNPMFILE_HOOKS,
        description: "Reading the local pnpmfile for checksum computation failed; the lockfile's `pnpmfileChecksum` field is omitted so a later install will re-resolve instead of trusting a stale value.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HOOK_IMPORTER_MUTATED,
        category: category::PNPMFILE_HOOKS,
        description: "A pnpmfile `afterAllResolved` hook mutated `importers[...]`; aube ignored the edit.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HOOK_IMPORTER_ADDED,
        category: category::PNPMFILE_HOOKS,
        description: "A pnpmfile `afterAllResolved` hook added a new `importers[...]` entry; aube ignored it.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HOOK_IDENTITY_REWRITTEN,
        category: category::PNPMFILE_HOOKS,
        description: "A pnpmfile hook edited a package field that is fixed by resolution (`resolution`, `engines`, identity); aube applies only `dependencies` and `peerDependencies` and reverted the rest.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HOOK_PACKAGE_ADDED,
        category: category::PNPMFILE_HOOKS,
        description: "A pnpmfile hook added a wholly-new package entry; aube ignored it.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HOOK_PRE_RESOLUTION_MUTATED,
        category: category::PNPMFILE_HOOKS,
        description: "A pnpmfile `preResolution` hook edited the lockfile it was handed. pnpm runs the hook in-process, so such an edit reaches the resolver; aube runs it in a child and the edit is discarded. Move the change to `readPackage` or `afterAllResolved`.",
        exit_code: None,
    },
    // Install lifecycle
    CodeMeta {
        name: WARN_AUBE_IGNORED_BUILD_SCRIPTS,
        category: category::INSTALL_LIFECYCLE,
        description: "Dep had `preinstall`/`install`/`postinstall` scripts but isn't on the build allowlist. Run `aube approve-builds`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_DEFAULT_TRUST_BUILDS,
        category: category::INSTALL_LIFECYCLE,
        description: "The `defaultTrust` floor let listed packages run build scripts without an explicit build-allowlist entry. Disclosure, not an error — set `defaultTrust=false` or an explicit `false` allowlist entry to opt out.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_BUILD_NOT_ATTEMPTED,
        category: category::INSTALL_LIFECYCLE,
        description: "A dependency the build policy allows could not have its build scripts attempted, because its directory in the virtual store was not on disk when the lifecycle phase ran. The install records this so the next one retries instead of reporting the tree up to date; `aube install --force` rebuilds immediately.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OPTIONAL_BUILD_FAILED,
        category: category::INSTALL_LIFECYCLE,
        description: "A package reachable only through `optionalDependencies` failed to build. The install continues without it (npm and pnpm both treat an optional build failure as non-fatal). Anything importing it at runtime will fail — declare it a regular dependency if it is actually required. Emitted by the install that runs the build: a later up-to-date install skips the package and does not repeat this, so run `aube rebuild <pkg>` to attempt the build again.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_EARLIER_BUILD_KEPT,
        category: category::INSTALL_LIFECYCLE,
        description: "A dependency's build scripts failed where a build by an earlier version of aube exists. That version could run them on another Node than the project's, so its builds are made again once. The install keeps the earlier build and goes on, and the next one tries again. The warning goes away once the scripts have run, for example with network access.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_JAIL_LIMITS_ONLY_VARIABLES,
        category: category::INSTALL_LIFECYCLE,
        description: "An install with `jailBuilds` ran a dependency's script on Windows. There the jail only keeps environment variables back and gives the script a temporary home. It limits neither files nor the network, as it does on macOS and Linux. Printed once per install, and only when a script runs.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_NODE_GYP_BOOTSTRAP_FAILED,
        category: category::INSTALL_LIFECYCLE,
        description: "Jailed builds were requested but node-gyp could not be prepared for them (a jailed script cannot bootstrap it itself). The install continues: builds that don't use node-gyp are unaffected, and one that does will fail with node-gyp's own error.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_DEPRECATED_PACKAGE,
        category: category::INSTALL_LIFECYCLE,
        description: "An installed package version is deprecated.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_DEPRECATED_PACKAGE_SUMMARY,
        category: category::INSTALL_LIFECYCLE,
        description: "One or more installed package versions have deprecation warnings.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_SUSPICIOUS_LIFECYCLE_SCRIPT,
        category: category::INSTALL_LIFECYCLE,
        description: "A dependency's lifecycle script matched a dangerous-shape heuristic (curl|sh, eval+atob, credential-file read, secret-env exfil, exfil endpoint, bare-IP HTTP). Advisory only; the build allowlist still gates execution. Inspect the script before approving the build.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE,
        category: category::INSTALL_LIFECYCLE,
        description: "Windows: couldn't create or assign a kill-on-job-close job object for a lifecycle script. The script still runs, but on abort/failure its grandchildren (node-gyp / MSBuild / node) may be orphaned. Usually caused by a restrictive parent job or enterprise policy.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_ADD_ROLLBACK_FAILED,
        category: category::INSTALL_LIFECYCLE,
        description: "An `add` failed and a project file it had changed could not be put back.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_MISSING_INTEGRITY,
        category: category::INSTALL_LIFECYCLE,
        description: "Lockfile entry / registry response had no `dist.integrity`; importing without verification. Set `strict-store-integrity=true` to refuse.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_CACHE_WRITE_FAILED,
        category: category::INSTALL_LIFECYCLE,
        description: "Couldn't write a package index to the on-disk cache. Non-fatal.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_CLONE_STRATEGY_FALLBACK,
        category: category::INSTALL_LIFECYCLE,
        description: "`package-import-method=clone` will silently fall back to copy if the filesystem doesn't support reflinks.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LTHASH_MISMATCH,
        category: category::INSTALL_LIFECYCLE,
        description: "aube's incremental install digest disagreed with a full recomputation. This indicates a bug in aube — please report it at https://github.com/aubepkg/aube/discussions.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_DELTA_INVALIDATE_FAILED,
        category: category::INSTALL_LIFECYCLE,
        description: "Delta install couldn't invalidate a package directory during cleanup.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GVS_INCOMPATIBLE,
        category: category::INSTALL_LIFECYCLE,
        description: "A package isn't compatible with aube's global virtual store; installed per-project instead.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GVS_MODE_CHANGED,
        category: category::INSTALL_LIFECYCLE,
        description: "The global virtual store was switched on or off since the last install, so aube is removing `node_modules` and reinstalling from scratch.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GVS_CROSS_VOLUME,
        category: category::INSTALL_LIFECYCLE,
        description: "The global virtual store (`globalVirtualStoreDir`, by default under `cacheDir`) and `storeDir` are on different volumes, so linking falls back to per-file copy.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_FOLDER_LINKS_UNSUPPORTED,
        category: category::INSTALL_LIFECYCLE,
        description: "Links between folders don't work on this drive, so packages are installed in a layout that needs none: flat, or in the project where only the shared store is out of reach.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_STORE_PRUNE_ENTRY_DISAPPEARED,
        category: category::STORE,
        description: "A global virtual-store entry disappeared while a prune plan was being built; the preview skipped it.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_QUARANTINE_STRIP_FAILED,
        category: category::INSTALL_LIFECYCLE,
        description: "macOS only: `com.apple.quarantine` could not be removed from a materialized native binary, so Gatekeeper may refuse to load or run it.",
        exit_code: None,
    },
    // Settings / config validation
    CodeMeta {
        name: WARN_AUBE_INVALID_CONCURRENCY,
        category: category::SETTINGS_CONFIG,
        description: "`network-concurrency` or `link-concurrency` was 0 (must be ≥ 1).",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_TRUST_POLICY,
        category: category::SETTINGS_CONFIG,
        description: "A `trustPolicyExclude` entry was malformed and skipped.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_BUNDLED_PACKAGE_EXTENSION,
        category: category::SETTINGS_CONFIG,
        description: "A bundled package-extension entry was malformed and skipped.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_IGNORED_PACKAGE_EXTENSION,
        category: category::SETTINGS_CONFIG,
        description: "A `packageExtensions` entry of a Bun project was malformed and skipped, as Bun does.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_MINIMUM_RELEASE_AGE_EXCLUDE,
        category: category::SETTINGS_CONFIG,
        description: "A `minimumReleaseAgeExclude` entry was malformed and skipped.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_RELEASE_AGE_MISSING_TIME,
        category: category::SETTINGS_CONFIG,
        description: "A registry keeps no publish times, so versions from it passed `minimumReleaseAge` or `trustPolicy` unchecked.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OVERRIDE_MISSING_DEP,
        category: category::SETTINGS_CONFIG,
        description: "An `overrides` `$ref` pointed at a package not in any of the importer's dependency lists.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OVERRIDE_DOLLAR_REF_DEPRECATED,
        category: category::SETTINGS_CONFIG,
        description: "An `overrides` entry used pnpm's deprecated `$` version reference syntax.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_UNUSED_PATCH,
        category: category::SETTINGS_CONFIG,
        description: "A declared `patchedDependencies` key matched no installed package, downgraded from an error by `allowUnusedPatches`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_PATCH_NOT_APPLIED,
        category: category::SETTINGS_CONFIG,
        description: "A patch doesn't fit its package, which was installed all the same. That's so in projects of pnpm 9 and 10 whose `patchedDependencies` key names no version, and with pnpm 10's `ignorePatchFailures`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_SAVE_PREFIX,
        category: category::SETTINGS_CONFIG,
        description: "`save-prefix` was something other than `^`, `~`, `=`, or empty. Falling back to `^`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_CONCURRENCY_ENV_INVALID,
        category: category::SETTINGS_CONFIG,
        description: "The `AUBE_CONCURRENCY` env var was outside the `[floor, ceiling]` range or non-numeric.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_MANAGED_CONFIG_ENFORCED,
        category: category::SETTINGS_CONFIG,
        description: "Managed hardening config enforced a stricter value than local config, env, or CLI requested.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_NAMED_REGISTRY_URL,
        category: category::SETTINGS_CONFIG,
        description: "A `namedRegistries` alias mapped to a value that is not a valid http(s) URL. The alias was dropped.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_CATALOG_IN_YARNRC,
        category: category::SETTINGS_CONFIG,
        description: "A project that isn't Yarn's takes a catalog entry from a `.yarnrc.yml`, because no other file has it.",
        exit_code: None,
    },
    // Update / prerelease
    CodeMeta {
        name: WARN_AUBE_PRERELEASE_CHECK_SKIPPED,
        category: category::UPDATE_PRERELEASE,
        description: "`aube update` couldn't fetch the packument or got a non-semver `latest` tag; preserved-prerelease check skipped for that package.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_MINIMUM_RELEASE_AGE_BLOCKED_UPDATE,
        category: category::UPDATE_PRERELEASE,
        description: "One or more newer package versions were hidden because they have not satisfied `minimumReleaseAge` yet.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_WORKSPACE_PACKAGE_MISSING_NAME,
        category: category::UPDATE_PRERELEASE,
        description: "A workspace package has no `name`: `update` can't match a dependency to it, and in a Bun project nothing is installed for it.",
        exit_code: None,
    },
    // Audit / npmrc
    CodeMeta {
        name: WARN_AUBE_AUDIT_FETCH_FAILED,
        category: category::AUDIT_NPMRC,
        description: "`aube audit --ignore-unfixable` couldn't fetch a packument; advisories for that package are kept verbatim.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_TOKEN_CHMOD_FAILED,
        category: category::AUDIT_NPMRC,
        description: "`chmod 0600` on the auth token file failed; the file may be world-readable.",
        exit_code: None,
    },
    // Registry config (trust gates)
    CodeMeta {
        name: WARN_AUBE_UNTRUSTED_PROXY,
        category: category::REGISTRY_CONFIG,
        description: "A `*-proxy` setting came from a source aube doesn't trust (committed `.npmrc` can't set proxies).",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_UNTRUSTED_STRICT_SSL_DISABLE,
        category: category::REGISTRY_CONFIG,
        description: "`strict-ssl=false` came from a source aube doesn't trust. TLS validation stays on.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_LOCAL_ADDRESS,
        category: category::REGISTRY_CONFIG,
        description: "`local-address` setting wasn't a valid IP.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_MAXSOCKETS,
        category: category::REGISTRY_CONFIG,
        description: "`maxsockets` was 0 or non-numeric.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_UNSCOPED_AUTH_RESCOPED,
        category: category::REGISTRY_CONFIG,
        description: "An unscoped registry credential was pinned to the registry declared by the same config source.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_UNTRUSTED_AUTH_ENV,
        category: category::REGISTRY_CONFIG,
        description: "An auth setting from project-controlled `.npmrc` contained an environment variable reference and was ignored.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_UNTRUSTED_TOKEN_HELPER,
        category: category::REGISTRY_CONFIG,
        description: "`tokenHelper` came from an untrusted source (CVE-2025-69262 class).",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_TOKEN_HELPER,
        category: category::REGISTRY_CONFIG,
        description: "`tokenHelper` value wasn't a sanitized absolute path.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_TOKEN_HELPER_SPAWN_FAILED,
        category: category::REGISTRY_CONFIG,
        description: "`tokenHelper` couldn't be spawned.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_TOKEN_HELPER_NON_ZERO_EXIT,
        category: category::REGISTRY_CONFIG,
        description: "`tokenHelper` exited non-zero.",
        exit_code: None,
    },
    // Registry HTTP retries
    CodeMeta {
        name: WARN_AUBE_HTTP_RETRY_TRANSIENT,
        category: category::HTTP_RETRIES,
        description: "Retrying after a transient HTTP status (429, 5xx).",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HTTP_RETRY_TRANSPORT,
        category: category::HTTP_RETRIES,
        description: "Retrying after a transport / connection error.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_STORE_FALLBACK,
        category: category::LINKER,
        description: "The default store is not writable; using a project-local store under node_modules for this run.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HTTP_RETRY_BODY_READ,
        category: category::HTTP_RETRIES,
        description: "Retrying after a response-body read error (timeout, partial body).",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_HTTP_RETRY_BODY_DECODE,
        category: category::HTTP_RETRIES,
        description: "Retrying after a JSON decode error on the response body.",
        exit_code: None,
    },
    // Registry caching / perf
    CodeMeta {
        name: WARN_AUBE_PACKUMENT_CACHE_WRITE,
        category: category::REGISTRY_PERF,
        description: "Couldn't write a packument to the on-disk cache after a successful fetch. Non-fatal; next install will refetch.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_SLOW_METADATA,
        category: category::REGISTRY_PERF,
        description: "One or more packument fetches exceeded `fetchWarnTimeoutMs`. Emitted as a grouped summary so a burst of slow fetches produces one warning, not one per fetch.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_SLOW_TARBALL,
        category: category::REGISTRY_PERF,
        description: "A tarball download fell below `fetchMinSpeedKiBps`.",
        exit_code: None,
    },
    // Registry TLS / proxy
    CodeMeta {
        name: WARN_AUBE_INVALID_HTTPS_PROXY,
        category: category::REGISTRY_TLS,
        description: "`https-proxy` URL didn't parse.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_HTTP_PROXY,
        category: category::REGISTRY_TLS,
        description: "`http-proxy` URL didn't parse.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_CA,
        category: category::REGISTRY_TLS,
        description: "Per-registry CA PEM didn't parse.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_CAFILE,
        category: category::REGISTRY_TLS,
        description: "`cafile` couldn't be parsed as a PEM bundle.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_UNREADABLE_CAFILE,
        category: category::REGISTRY_TLS,
        description: "`cafile` couldn't be read from disk.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_INVALID_CLIENT_CERT,
        category: category::REGISTRY_TLS,
        description: "Per-registry client `cert`/`key` PEM pair didn't parse, or its file couldn't be read.",
        exit_code: None,
    },
    // Resolver
    CodeMeta {
        name: WARN_AUBE_UNSUPPORTED_PLATFORM_INSTALL,
        category: category::RESOLVER,
        description: "A required (non-optional) dep declared a platform aube doesn't satisfy; installing anyway.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_SKIPPED_OPTIONAL_NO_MATCHING_VERSION,
        category: category::RESOLVER,
        description: "No version of an optional dep matched its range, or none of something that it requires, so the dep was skipped instead of failing the install.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_SKIPPED_OPTIONAL_OFFLINE,
        category: category::RESOLVER,
        description: "An offline install skipped an optional dep from a yarn v1 lockfile whose files are not in the store, instead of failing the install.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OPTIONAL_NOT_FETCHED,
        category: category::RESOLVER,
        description: "The registry could not be reached, or it answered with an error, when aube asked for an optional dependency or for something that it requires, so the install went without it. An archive that can't be fetched has the same result, and the lockfile keeps such a package. An optional dependency that the registry doesn't have is left out without this warning if the lockfile has no version of it. The install stops instead where the project's package manager does. That is the case if `pnpm-lock.yaml` or aube's lockfile already has a version, except in projects of a pnpm before 11.11, and if a project declares it and uses pnpm 12.30 or later.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
        category: category::RESOLVER,
        description: "An optional or peer dep used an exotic specifier and was skipped under `blockExoticSubdeps=true`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_TRUST_DOWNGRADE_SKIPPED,
        category: category::RESOLVER,
        description: "`trustPolicy=no-downgrade` refused the version the range would otherwise resolve to, so an older satisfying version that keeps its trust evidence was installed instead. Where there is none, pnpm 12 leaves an optional dependency out.",
        exit_code: None,
    },
    // Lockfile
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_MERGE_CONFLICT,
        category: category::LOCKFILE,
        description: "Branch-lockfile merge had conflicting entries for the same dep_path; one was chosen.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_MERGE_CLEANUP_FAILED,
        category: category::LOCKFILE,
        description: "After a successful merge, removing one of the merged branch lockfiles failed.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_CONFLICT_MARKERS,
        category: category::LOCKFILE,
        description: "The active lockfile contains Git conflict markers. aube merges its two sides and keeps the versions they lock, or regenerates it from package.json when a side doesn't parse.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_IGNORED,
        category: category::LOCKFILE,
        description: "The active lockfile can't be read, and `--no-frozen-lockfile`, `--force` or `preferFrozenLockfile: false` asked for a new one, so aube resolved without it.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_PROJECT_NOT_IN_LOCKFILE,
        category: category::LOCKFILE,
        description: "Bun before 1.4.4 left a workspace project out of `bun.lock`, because the root project has a registry package of the same name. As in Bun, a frozen install takes the lockfile and installs nothing for that project.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OPTIONAL_NOT_IN_LOCKFILE,
        category: category::LOCKFILE,
        description: "npm's lockfile has no entry for an optional dependency of a package, such as the binary of a tool for another platform, although the registry has it. npm can write such a lockfile where `node_modules` has the packages for one platform only. A frozen install goes without the package, as npm before 11.6.2 does. An install without `--frozen-lockfile` adds it.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_YARN_BERRY_UNSUPPORTED,
        category: category::LOCKFILE,
        description: "A Yarn Berry `patch:` / `portal:` / `exec:` protocol — or any unrecognized protocol — was found in `yarn.lock`. Entry was skipped.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
        category: category::LOCKFILE,
        description: "Converting a lockfile needed what the source one doesn't record (declared ranges, integrity), and neither the store nor the registry had it for some packages.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GIT_COMMIT_GONE,
        category: category::LOCKFILE,
        description: "A git dependency's repository no longer has the commit the lockfile holds, as after a force-push. The dependency was resolved again from its declared branch, tag or range.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_YARN_ONE_VERSION_PER_RANGE,
        category: category::LOCKFILE,
        description: "Converting to a Yarn v1 `yarn.lock` met one range locked to two versions. Yarn v1 locks a range once, so every dependent gets the first.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_UNSUPPORTED_SOURCE,
        category: category::LOCKFILE,
        description: "An OPTIONAL dependency's source (protocol) can't be resolved from the lockfile (e.g. a git or jsr source). It was skipped; the install continues. A non-optional such dependency is a hard error (ERR_AUBE_LOCKFILE_UNSUPPORTED_SOURCE) instead.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_MALFORMED_PEER_SUFFIX,
        category: category::LOCKFILE,
        description: "A pnpm dep_path peer suffix had unbalanced parentheses (a truncated or hand-corrupted lockfile entry). The key is preserved verbatim instead of silently dropping everything after the `(`, so a later install surfaces the bad entry rather than mis-resolving it.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GLOBAL_OUTDATED_NO_LOCKFILE,
        category: category::LOCKFILE,
        description: "`aube outdated -g` found a global install without a lockfile and skipped that install.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOCKFILE_LEGACY_INCOMPLETE_GRAPH,
        category: category::LOCKFILE,
        description: "A legacy npm lockfile (lockfileVersion 1 / pre-2017 npm-shrinkwrap.json) hoists a package to the top level with no recorded dependency edge — pre-npm-5 shrinkwraps omit the `requires` links that record which package depends on it. The package is unreachable from the project's dependencies and will not be installed. Re-lock with npm 7+ (or `nub install` then commit the regenerated lockfile) for a complete graph.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_PACKAGE_MANAGER_PIN_NOT_RECORDED,
        category: category::LOCKFILE,
        description: "The project pins pnpm 11 or later (`devEngines.packageManager`, or a v12+ `packageManager` field) but the pinned pnpm could not be resolved, so `pnpm-lock.yaml` does not record it in `packageManagerDependencies`. pnpm's `--frozen-lockfile` refuses such a lockfile; the next install retries.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_BUNDLED_PACKAGES_NOT_RECORDED,
        category: category::LOCKFILE,
        description: "A lockfile-only install could not fetch the packages that bundle dependencies, so the npm lockfile it wrote has no `inBundle` entries for what they bundle.",
        exit_code: None,
    },
    // Global installs
    CodeMeta {
        name: WARN_AUBE_GLOBAL_DIR_LEGACY_LOCATION,
        category: category::GLOBAL_INSTALLS,
        description: "Global packages were found under the pnpm-named directory aube used before it owned its own global layout (`$PNPM_HOME`, `$XDG_DATA_HOME/pnpm`, `~/Library/pnpm`, `%LOCALAPPDATA%\\pnpm`), while the current global directory holds none. Those installs are no longer visible to `aube list -g` / `remove -g`; reinstall them with `aube add -g`, or point `AUBE_HOME` at the old directory.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GLOBAL_BIN_DIR_NOT_ON_PATH,
        category: category::GLOBAL_INSTALLS,
        description: "`aube add -g` linked a bin into a directory that is not on `$PATH`, so the command it installed won't be found. Add the directory to `PATH`, or point `globalBinDir` / `AUBE_HOME` at one that already is.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_GLOBAL_GROUP_REPLACED,
        category: category::GLOBAL_INSTALLS,
        description: "`aube add -g` installed one package of a group (`aube add -g a,b`) again without the others. A group is replaced as a whole, so the others were removed. The message has the command that installs them again.",
        exit_code: None,
    },
    // Progress UI
    CodeMeta {
        name: WARN_AUBE_PROGRESS_OVERFLOW,
        category: category::PROGRESS_UI,
        description: "Install progress numerator exceeded the resolved-package denominator. Display clamps to total; the warning surfaces the bookkeeping mismatch so the underlying race can be diagnosed.",
        exit_code: None,
    },
    // Workspace recursion
    CodeMeta {
        name: WARN_AUBE_WORKSPACE_TOPO_CYCLE,
        category: category::WORKSPACE_RECURSION,
        description: "Topological sort of `aube run -r` / `aube exec -r` selected packages found a dependency cycle. Cycle members run in workspace-listing order after the rest of the topo-sorted set.",
        exit_code: None,
    },
    // Supply chain (add-time)
    CodeMeta {
        name: WARN_AUBE_SIMILAR_PACKAGE_NAME,
        category: category::SUPPLY_CHAIN,
        description: "`aube add` flagged a package whose name closely resembles a top-100,000 npm package. Interactive sessions prompt for confirmation; non-interactive contexts fail with `ERR_AUBE_SIMILAR_PACKAGE_NAME` unless explicitly allowed.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_LOW_DOWNLOAD_PACKAGE,
        category: category::SUPPLY_CHAIN,
        description: "`aube add` flagged a package whose weekly downloads fall below `lowDownloadThreshold`. Interactive sessions prompt for confirmation; non-interactive contexts fail with `ERR_AUBE_LOW_DOWNLOAD_PACKAGE` unless `--allow-low-downloads` is passed.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_NEW_PACKAGE_NAME,
        category: category::SUPPLY_CHAIN,
        description: "`aube add` flagged a package name first published within `minimumPackageAge`. Interactive sessions prompt for confirmation; non-interactive contexts fail with `ERR_AUBE_NEW_PACKAGE_NAME` unless explicitly allowed.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_ADVISORY_CHECK_FAILED,
        category: category::SUPPLY_CHAIN,
        description: "OSV `MAL-*` advisory check couldn't reach the API. With `advisoryCheck=on` (default) install continues; with `advisoryCheck=required` install fails closed.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
        category: category::SUPPLY_CHAIN,
        description: "OSV advisory mirror used by `advisoryCheckOnInstall` failed to refresh (download, ETag, or zip parse error). With `advisoryCheckOnInstall=on` install proceeds against the previously cached index if any; with `advisoryCheckOnInstall=required` install fails closed with `ERR_AUBE_ADVISORY_CHECK_FAILED`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
        category: category::SUPPLY_CHAIN,
        description: "OSV bloom-filter prefilter used by `advisoryBloomCheck` failed to refresh (download or format-decode error). With `advisoryBloomCheck=on` install proceeds against the previously cached filter if any; with `advisoryBloomCheck=required` install fails closed with `ERR_AUBE_ADVISORY_CHECK_FAILED`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_SECURITY_SCANNER_FINDING,
        category: category::SUPPLY_CHAIN,
        description: "User-configured `securityScanner` returned a `warn`-level advisory. Install continues — only `fatal`-level advisories block.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_PACKAGE_FROM_WRONG_REGISTRY,
        category: category::SUPPLY_CHAIN,
        description: "The lockfile held a package from the configured registry for a dependency that asks one of the `namedRegistries` for it. It was resolved again from the registry that the dependency names. Or an npm workspace had a registry's package, in the lockfile or in `node_modules`, for one of its members, which was linked instead. An install that ran before may have put the wrong package into `node_modules`.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_NAMED_REGISTRIES_MERGED,
        category: category::SUPPLY_CHAIN,
        description: "Two packages of one name and version were wanted, one from an entry of `namedRegistries` and one from another registry. The lockfile of pnpm before 11.20 can't tell them apart, so every dependent gets the one from the named registry. pnpm 11.20 and later keep both.",
        exit_code: None,
    },
    // Linker
    CodeMeta {
        name: WARN_AUBE_DEPENDENCY_NOT_LINKED,
        category: category::LINKER,
        description: "After an install, `node_modules` has nothing for a dependency that a project declares, so the project can't load it. What the install leaves out on purpose isn't named, such as an optional dependency for another platform or what `--prod` skips. This is a bug in aube: please report it with the lockfile.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_BIN_SHIM_NAME_IS_INTERPRETER,
        category: category::LINKER,
        description: "A package declares a bin whose name is also the interpreter that bin needs, so no wrapper can be written for it. The bin is skipped; the rest of the package installs normally.",
        exit_code: None,
    },
    // Node runtime
    CodeMeta {
        name: WARN_AUBE_RUNTIME_VERSION_MISMATCH,
        category: category::NODE_RUNTIME,
        description: "The active Node.js doesn't satisfy the project's runtime requirement and `onFail: \"warn\"` keeps execution on the unsatisfying version.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_RUNTIME_MISE_FALLBACK,
        category: category::NODE_RUNTIME,
        description: "`runtimeInstaller=auto` tried delegating a Node.js install to mise but mise failed; aube fell back to its own nodejs.org download.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_RUNTIME_PIN_NOT_RECORDED,
        category: category::NODE_RUNTIME,
        description: "`devEngines.runtime` resolved to an exact Node.js version but the project's lockfile format (npm/yarn/bun) has no runtime entry shape, so the pin wasn't recorded. Subsequent runs re-resolve the range. Also printed when a runtime recorded in the lockfile is dropped, because the project now asks for a range that excludes it.",
        exit_code: None,
    },
    // Pack / publish
    CodeMeta {
        name: WARN_AUBE_BUNDLED_DEPENDENCY_NOT_INSTALLED,
        category: category::PACK_PUBLISH,
        description: "`bundleDependencies` names packages that are not installed. The tarball is written without them.",
        exit_code: None,
    },
    CodeMeta {
        name: WARN_AUBE_PUBLISH_REGISTRY_OVERRULED,
        category: category::PACK_PUBLISH,
        description: "`publishConfig` or the configuration sets a registry for the package's scope, so `aube publish` sends the package there and not to the one in `--registry`.",
        exit_code: None,
    },
];
