//! The projects of a workspace by their names.

use aube_manifest::PackageJson;
use std::collections::BTreeMap;

/// A project that a dependency can lead to by its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    /// Its importer path, seen from the project that a resolve runs in.
    pub importer: String,
    /// `0.0.0` for a project without one, as pnpm takes those too.
    pub version: String,
    pub is_root: bool,
    /// Whether npm links it at the top, which it does with the root where `workspaces` lists
    /// it as `.`.
    pub at_npm_root: bool,
}

/// Which project a name leads to, with its version and its directory. The root often has the
/// name of the package that the workspace is for, so it counts only where no other project has
/// its name. Built from the whole list at once, in whatever order that is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Members(BTreeMap<String, Member>);

impl Members {
    /// `projects` are those of the whole workspace by importer path, and `root` is the path
    /// that the workspace's root has among them.
    pub fn new<'a>(
        projects: impl IntoIterator<Item = &'a (String, PackageJson)>,
        root: &str,
    ) -> Self {
        let mut members: BTreeMap<String, Member> = BTreeMap::new();
        for (importer, manifest) in projects {
            let is_root = importer == root;
            let Some(name) = &manifest.name else {
                continue;
            };
            if is_root && members.contains_key(name) {
                continue;
            }
            let version = manifest.version.as_deref().unwrap_or("0.0.0");
            let member = Member {
                importer: importer.clone(),
                version: version.to_string(),
                is_root,
                at_npm_root: !is_root
                    || manifest
                        .workspaces
                        .as_ref()
                        .is_some_and(|it| it.lists_root()),
            };
            members.insert(name.clone(), member);
        }
        Members(members)
    }

    pub fn get(&self, name: &str) -> Option<&Member> {
        self.0.get(name)
    }

    /// The project of that name, unless it is the root.
    pub fn beside_root(&self, name: &str) -> Option<&Member> {
        self.get(name).filter(|member| !member.is_root)
    }

    /// The project of that name, if npm links it at the top.
    pub fn at_npm_root(&self, name: &str) -> Option<&Member> {
        self.get(name).filter(|member| member.at_npm_root)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Member)> {
        self.0.iter().map(|(name, member)| (name.as_str(), member))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_counts_where_no_member_has_its_name() {
        let project = |importer: &str, name: Option<&str>, version: Option<&str>| {
            let manifest = PackageJson {
                name: name.map(String::from),
                version: version.map(String::from),
                ..Default::default()
            };
            (importer.to_string(), manifest)
        };
        // As seen from `packages/app`, whose lockfile is its own.
        let mut projects = [
            project("../..", Some("lib"), Some("9.0.0")),
            project("../lib", Some("lib"), None),
            project(".", Some("app"), Some("1.0.0")),
            project("../nameless", None, Some("1.0.0")),
        ];
        let expected = [("app", ".", "1.0.0"), ("lib", "../lib", "0.0.0")];
        for _ in 0..projects.len() {
            projects.rotate_left(1);
            let members = Members::new(&projects, "../..");
            let found = members.iter();
            let found = found.map(|(name, it)| (name, it.importer.as_str(), it.version.as_str()));
            assert_eq!(found.collect::<Vec<_>>(), expected);
        }
        let members = Members::new(&projects[..], "../lib");
        assert_eq!(members.get("lib").unwrap().importer, "../..");
        assert!(members.beside_root("lib").is_some());
        let alone = Members::new([&project(".", Some("top"), None)], ".");
        assert!(alone.get("top").is_some_and(|it| it.is_root));
        assert!(alone.beside_root("top").is_none());
        assert!(alone.at_npm_root("top").is_none());
        let (path, mut root) = project(".", Some("top"), None);
        root.workspaces = Some(aube_manifest::Workspaces::Array(vec![".".into()]));
        assert!(
            Members::new([&(path, root)], ".")
                .at_npm_root("top")
                .is_some()
        );
    }
}
