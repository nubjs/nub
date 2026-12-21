//! Reader and writer for npm's package-lock.json (v2/v3) and npm-shrinkwrap.json.
//!
//! The v2/v3 format uses a flat `packages` map keyed by install path:
//! - `""` is the root project
//! - `"node_modules/foo"` is a top-level dep
//! - `"node_modules/foo/node_modules/bar"` is a nested dep
//!
//! Each entry carries `version`, `integrity`, `dependencies`, `dev`,
//! `optional`, etc. On read, we flatten into one `LockedPackage` per
//! unique `(name, version)` pair, discarding the nesting (aube uses a
//! hoisted virtual store layout). On write, we walk the flat graph and
//! rebuild a hoist + nest layout so consumers (npm, aube's own parser)
//! get a valid v3 package-lock.json back.
//!
//! v1 lockfiles (npm 5-6, uses nested `dependencies` tree) are rejected.

mod bundle;
mod layout;
mod place;
mod raw;
mod read;
mod source;
mod write;

pub use bundle::read_bundle;
pub(crate) use layout::{
    build_hoist_tree, build_hoist_tree_reserving, canonical_key_from_dep_path, child_canonical_key,
    dep_path_tail, dep_value_as_version, segments_to_install_path,
};
pub use read::parse;
pub(crate) use source::local_git_source_from_resolved;
pub use write::{link_slots, write};

/// Whether npm links `child` from the package `pkg`, which it reads off the
/// manifest: a dependency it declares, or a peer it names. The resolver links
/// others npm never sees — a peer a repair added (`debug@2.6.9`'s
/// `supports-color`), the optional edges the compatibility database wires
/// (`@eslint/eslintrc` to `eslint`), pnpm's `*` for a peer named only in
/// `peerDependenciesMeta` — and none may place, flag or list a package.
/// Without declared ranges (a pnpm lockfile records pins) every edge counts.
fn npm_links(pkg: &crate::LockedPackage, child: &str) -> bool {
    !pkg.declared_dependencies_known
        || pkg.declared_dependencies.contains_key(child)
        || pkg.declares_peer(child)
}

#[cfg(test)]
mod tests;
