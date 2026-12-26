mod checksum;
mod dep_path;
mod env;
mod excluded_links;
mod format;
pub mod hook_view;
mod project_fields;
mod raw;
mod read;
mod subset;
mod write;

#[cfg(test)]
mod tests;

pub use checksum::{
    RecordedHash, has_pnpm_9_checksums, package_extensions_checksum, patch_hash, pnpmfile_checksum,
};
pub(crate) use dep_path::{dep_path_tail, respell_reference};
pub use env::{
    EnvDependency, EnvLockfile, compose_with_env_document, has_main_document,
    preserved_env_document, read_env_document, render_package_manager_env, split_env_document,
};
pub(crate) use project_fields::PROJECT_FIELDS;
pub use project_fields::linked_dir;
pub(crate) use read::parse_str;
pub use read::{check_version, parse, parse_with_options};
use std::collections::BTreeMap;
pub(crate) use write::render;
pub use write::write;

/// Whether the text of a pnpm lockfile has a package that depends on another version of itself,
/// as `react_ujs@3.3.0` does on `react_ujs@^2.7.1`.
pub fn has_dependent_on_itself(lockfile: &str) -> bool {
    let mut package = "";
    lockfile.lines().any(|line| {
        let text = line.trim_start_matches(' ');
        let entry = text.trim_start_matches(['\'', '"']);
        match line.len() - text.len() {
            // A key, which older lockfiles begin with a slash: `lib@1.0.0`, `/lib/1.0.0`.
            2 => {
                package = entry.trim_start_matches('/');
                false
            }
            6 => {
                let name = entry.split(['\'', '"', ':']).next().unwrap_or_default();
                let version = package.strip_prefix(name).filter(|_| !name.is_empty());
                version.is_some_and(|version| version.starts_with(['@', '/']))
            }
            _ => false,
        }
    })
}

/// Whether the text of a pnpm lockfile has an alias and another package of its name and
/// version: `inner: alt@1.1.0` and `inner@1.1.0`, or `inner: beta@1.1.0`.
pub fn has_alias_of_a_taken_name(lockfile: &str) -> bool {
    let mut packages = BTreeMap::new();
    let mut dependency = "";
    lockfile.lines().any(|line| {
        let text = line.trim_start_matches(' ');
        let (key, value) = text.split_once(": ").unwrap_or((text, ""));
        let key = key.trim_end_matches(':').trim_matches(['\'', '"']);
        let (name, spelled) = match line.len() - text.len() {
            2 => (None, key),
            6 => {
                dependency = key;
                (Some(key), value.trim_matches(['\'', '"']))
            }
            8 if key == "version" => (Some(dependency), value.trim_matches(['\'', '"'])),
            _ => return false,
        };
        let head = spelled.split('(').next().unwrap_or_default();
        let Some((package, version)) = head.rsplit_once('@').filter(|(it, _)| !it.is_empty())
        else {
            return false;
        };
        let installed_as = (name.unwrap_or(package), version);
        let other = packages.insert(installed_as, package);
        other.is_some_and(|other| other != package)
    })
}

/// Benchmark-only shims comparing the byte-cursor subset parser against
/// the general `yaml_serde` parser on raw `pnpm-lock.yaml` content.
/// Returns `(packages, snapshots, importers)` counts so the bench's
/// black-box can't be optimized away. Gated behind the `bench` feature
/// so they are not part of the crate's default public surface.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub fn __bench_parse_subset(content: &str) -> Option<(usize, usize, usize)> {
    subset::try_parse(content).map(|r| raw::__bench_counts(&r))
}

/// Benchmark-only: parse via the original serde path.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub fn __bench_parse_serde(content: &str) -> Option<(usize, usize, usize)> {
    raw::parse_raw_lockfile_serde(content)
        .ok()
        .map(|r| raw::__bench_counts(&r))
}

/// Benchmark-only: the full serialize + reformat + atomic-write path —
/// exactly the work the lockfile-write-overlap optimization moves onto a
/// background thread. Measured against `LockfileGraph::clone()` (the
/// offsetting cost the spawned task pays) to decide whether overlapping
/// the write with the link tail is a net win.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub fn __bench_write_to(
    path: &std::path::Path,
    graph: &crate::LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) {
    write::write(path, graph, manifest).expect("bench write");
}

pub(super) fn tarball_url_is_hosted_git(url: &str) -> bool {
    let Some((host, path)) = http_url_host_and_path(url) else {
        return false;
    };
    match host.as_str() {
        "codeload.github.com" | "npm.pkg.github.com" => true,
        "gitlab.com" => {
            path.contains("/-/archive/") || crate::parse_hosted_git_tarball(url).is_some()
        }
        "bitbucket.org" => path.contains("/get/"),
        _ => false,
    }
}

fn http_url_host_and_path(url: &str) -> Option<(String, &str)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let before_query = rest.split_once('?').map_or(rest, |(before, _)| before);
    let before_fragment = before_query
        .split_once('#')
        .map_or(before_query, |(before, _)| before);
    let (authority, path) = before_fragment
        .split_once('/')
        .unwrap_or((before_fragment, ""));
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(host, _)| host)
        .to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some((host, path))
    }
}
