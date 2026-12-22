//! Workspace members by name, and what a `workspace:` specifier becomes
//! outside the workspace. `pack` and `publish` export a member's manifest
//! with this, and the resolver reads a member of a git repository with it.

use crate::{
    Error, WorkspaceBoundary, WorkspaceDiscoveryOptions, find_workspace_packages_with_options,
};
use aube_util::pkg::WorkspaceSpec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The members of a workspace by name, its root included (install lets
/// members depend on the root with `workspace:*` too). The default has no
/// workspace at all.
#[derive(Debug, Default)]
pub struct WorkspaceMembers {
    root: Option<PathBuf>,
    boundary: WorkspaceBoundary,
    members: BTreeMap<String, Member>,
}

#[derive(Debug)]
struct Member {
    directory: PathBuf,
    version: Option<String>,
}

impl WorkspaceMembers {
    pub fn discover(root: &Path, options: WorkspaceDiscoveryOptions) -> Result<Self, Error> {
        let directories = find_workspace_packages_with_options(root, options)?;
        let mut members: BTreeMap<String, Member> = BTreeMap::new();
        for directory in std::iter::once(root.to_path_buf()).chain(directories) {
            let manifest_path = directory.join("package.json");
            if !manifest_path.is_file() {
                continue;
            }
            let manifest = aube_manifest::PackageJson::from_path(&manifest_path)?;
            let Some(name) = manifest.name else {
                continue;
            };
            // Same tie-break as pnpm's workspace lookup: a later duplicate
            // only replaces an earlier one that had no version.
            if members.get(&name).is_none_or(|held| held.version.is_none()) {
                let version = manifest.version;
                members.insert(name, Member { directory, version });
            }
        }
        Ok(Self {
            root: Some(root.to_path_buf()),
            boundary: options.boundary,
            members,
        })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.members.keys().map(String::as_str)
    }

    /// The directory of the member called `name`.
    pub fn directory(&self, name: &str) -> Option<&Path> {
        self.members
            .get(name)
            .map(|member| member.directory.as_path())
    }

    /// Whether the member called `name` is at `directory` of the workspace. A
    /// confined workspace has canonical member directories, the root as given.
    fn is_at(&self, name: &str, directory: &str) -> bool {
        let (Some(root), Some(member)) = (&self.root, self.directory(name)) else {
            return false;
        };
        root.join(directory)
            .canonicalize()
            .is_ok_and(|at| member.canonicalize().is_ok_and(|member| member == at))
    }

    fn version(&self, name: &str) -> Result<&str, String> {
        match self.members.get(name) {
            Some(member) => member
                .version
                .as_deref()
                .ok_or_else(|| format!("workspace package `{name}` has no `version` field")),
            None => match &self.root {
                Some(root) => Err(format!(
                    "`{name}` is not a package in the workspace at {}",
                    root.display()
                )),
                None => Err(format!("`{name}` cannot be resolved outside a workspace")),
            },
        }
    }

    /// The range a registry consumer installs for `spec`, the `workspace:`
    /// specifier that the package at `package_dir` declares for `key`.
    /// `peer` is whether it is a peer dependency, whose range can hold the
    /// protocol anywhere (`^1.0.0 || workspace:>`).
    pub fn export_spec(
        &self,
        package_dir: &Path,
        key: &str,
        spec: &str,
        peer: bool,
    ) -> Result<String, String> {
        let Some(parsed) = aube_util::pkg::parse_workspace_spec(spec) else {
            // Only a peer range reaches here: the protocol sits mid-range.
            return self.export_peer_range(key, spec);
        };
        match parsed {
            // Yarn names a member by its directory from the workspace's root,
            // whichever package declares it.
            WorkspaceSpec::Range(at) if self.is_at(key, at) => Ok(self.version(key)?.to_string()),
            // pnpm counts an explicit `./` from the declaring package, so a
            // package there comes before Yarn's reading.
            WorkspaceSpec::Path(at)
                if self.is_at(key, at) && !package_dir.join(at).join("package.json").is_file() =>
            {
                Ok(self.version(key)?.to_string())
            }
            WorkspaceSpec::Path(rel) => {
                let (name, version) = self.read_path_member(&package_dir.join(rel))?;
                Ok(if name == key {
                    version
                } else {
                    format!("npm:{name}@{version}")
                })
            }
            // pnpm resolves an aliased sentinel inside `peerDependencies`
            // differently from every other field: 10.x through 11.24 publish
            // `workspace:a@~` as `1.2.3a@~` (not a valid range), later 11.x as
            // `npm:a@*`, which drops the operator the author wrote. Peers take
            // the same path as dependencies here, giving `npm:a@~1.2.3`.
            WorkspaceSpec::Alias { name, range } => {
                let version = self.version(name)?;
                Ok(match sentinel_operator(range) {
                    Some(op) if name == key => format!("{op}{version}"),
                    Some(op) => format!("npm:{name}@{op}{version}"),
                    None => format!("npm:{name}@{range}"),
                })
            }
            WorkspaceSpec::Range(_) if peer => self.export_peer_range(key, spec),
            WorkspaceSpec::Range(range) => {
                let version = self.version(key)?;
                Ok(match sentinel_operator(range) {
                    Some(op) => format!("{op}{version}"),
                    None => range.to_string(),
                })
            }
        }
    }

    /// The name and version of the package at `directory`. A workspace confined
    /// to its root can be someone else's repository, so a path out of it isn't
    /// read.
    fn read_path_member(&self, directory: &Path) -> Result<(String, String), String> {
        let manifest_path = directory.join("package.json");
        if !manifest_path.is_file() {
            return Err(format!("no package.json at {}", directory.display()));
        }
        if self.boundary == WorkspaceBoundary::ConfinedToRoot
            && let Some(root) = &self.root
        {
            let canonical = |path: &Path| {
                path.canonicalize()
                    .map_err(|e| format!("{}: {e}", path.display()))
            };
            if !canonical(&manifest_path)?.starts_with(canonical(root)?) {
                return Err(format!(
                    "{} is outside the workspace at {}",
                    directory.display(),
                    root.display()
                ));
            }
        }
        let manifest =
            aube_manifest::PackageJson::from_path(&manifest_path).map_err(|e| e.to_string())?;
        let name = manifest
            .name
            .ok_or_else(|| format!("{} has no `name` field", manifest_path.display()))?;
        let version = manifest
            .version
            .ok_or_else(|| format!("{} has no `version` field", manifest_path.display()))?;
        Ok((name, version))
    }

    /// pnpm's peer rewrite (`resolvePeerWorkspaceSemver`): the first
    /// `workspace:` in the range, with an optional comparator and no version
    /// after it, becomes that comparator plus the member's version
    /// (`workspace:>= || ^3` → `>=4.5.6 || ^3`); with a version after it, the
    /// protocol is just dropped.
    fn export_peer_range(&self, key: &str, spec: &str) -> Result<String, String> {
        let version = self.version(key)?;
        let Some(at) = spec.find("workspace:") else {
            return Ok(spec.to_string());
        };
        let tail = &spec[at + "workspace:".len()..];
        let op_len = [">=", "<=", "^", "~", "*", ">", "<"]
            .iter()
            .find(|op| tail.starts_with(**op))
            .map_or(0, |op| op.len());
        let (op, rest) = tail.split_at(op_len);
        let has_version = rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || matches!(c, 'x' | 'X' | '*'));
        if has_version {
            return Ok(format!("{}{tail}", &spec[..at]));
        }
        let op = if op == "*" { "" } else { op };
        Ok(format!("{}{op}{version}{rest}", &spec[..at]))
    }
}

/// Whether `spec` carries the `workspace:` protocol. pnpm finds it anywhere
/// in a peer range but only as a prefix elsewhere.
pub fn carries_workspace_protocol(spec: &str, peer: bool) -> bool {
    if peer {
        spec.contains("workspace:")
    } else {
        aube_util::pkg::is_workspace_spec(spec)
    }
}

/// The `^` / `~` a sentinel range keeps, or `None` when `range` is an
/// explicit range that publishes as written.
fn sentinel_operator(range: &str) -> Option<&'static str> {
    match range {
        "" | "*" => Some(""),
        "^" => Some("^"),
        "~" => Some("~"),
        _ => None,
    }
}
