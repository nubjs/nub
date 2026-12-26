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
//! get a valid package-lock.json back, in version 2 where the file it
//! replaces is.
//!
//! v1 lockfiles (npm 5-6, uses nested `dependencies` tree) are rejected.

mod bundle;
mod copies;
mod existing;
mod install_tree;
mod layout;
mod legacy;
mod linked_peers;
mod place;
mod raw;
mod read;
mod source;
mod write;

pub use bundle::read_bundle;
pub use copies::{JudgedFinds, NpmCopy, NpmPackage, NpmTree};
pub(crate) use install_tree::reached;
pub use install_tree::{InstallSlot, install_tree};
use layout::is_folder;
pub(crate) use layout::{
    canonical_child, canonical_key_from_dep_path, check_edges, dep_path_tail, dep_value_as_version,
};
pub use linked_peers::link_peers;
pub use place::location;
pub(crate) use read::parse_str;
pub use read::{
    is_from_npm_12, links_folder, marks_peers, parse, parse_for_projects, unlinked_members,
};
pub(crate) use source::local_git_source_from_resolved;
#[cfg(test)]
pub(crate) use write::project_fields;
pub(crate) use write::{changed_fields, render, with_fields};
pub use write::{folder_name, misplaced_peer, tree, write};

#[cfg(test)]
mod tests;
