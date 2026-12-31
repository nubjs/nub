//! The `dependencies` that a version 2 lockfile has beside `packages`, for npm 6: the same
//! tree, with each package inside the one whose `node_modules` it is in. npm derives it
//! from the tree at every write (Arborist `Shrinkwrap.#buildLegacyLockfile`), and so does
//! this from the entries.

use super::existing::{Entry, Existing, is_set, text};
use super::layout::resolve_nested;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// The section for `packages`, or `None` if nothing is installed. `existing` is the
/// lockfile that is replaced.
pub(super) fn dependencies(
    packages: &BTreeMap<String, Entry>,
    existing: &Existing,
) -> Option<Entry> {
    let mut children: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for at in packages.keys() {
        let within = at.rsplit_once("/node_modules/");
        let within = within.or_else(|| Some(("", at.strip_prefix("node_modules/")?)));
        if let Some((folder, name)) = within {
            children.entry(folder).or_default().push((name, at));
        }
    }
    let tree = Tree {
        packages,
        existing,
        children,
        asked: asked(packages),
    };
    tree.below("", &[], Some(&existing.dependencies))
}

/// The dependency that npm says a package is installed for.
struct Asked<'p> {
    /// Where the package is that lists it.
    from: &'p str,
    range: &'p str,
}

impl Asked<'_> {
    /// The one in the fewest `node_modules`, then by the name of the package.
    fn order(&self, other: &Self) -> Ordering {
        let depth = |it: &Self| it.from.matches("node_modules").count();
        let last = |it: &Self| {
            it.from
                .rsplit("node_modules")
                .next()
                .unwrap_or("")
                .to_string()
        };
        let by_name = || aube_util::pkg::locale_compare(&last(self), &last(other));
        depth(self).cmp(&depth(other)).then_with(by_name)
    }
}

/// By install path.
fn asked(packages: &BTreeMap<String, Entry>) -> BTreeMap<String, Asked<'_>> {
    let mut asked: BTreeMap<String, Asked<'_>> = BTreeMap::new();
    for (from, entry) in packages {
        for (name, range) in ranges(entry, &["peerDependencies"]) {
            let Some(at) = resolve_nested(from, name, packages) else {
                continue;
            };
            let edge = Asked { from, range };
            match asked.entry(at) {
                std::collections::btree_map::Entry::Vacant(first) => {
                    first.insert(edge);
                }
                std::collections::btree_map::Entry::Occupied(mut other) => {
                    if edge.order(other.get()).is_lt() {
                        other.insert(edge);
                    }
                }
            }
        }
    }
    asked
}

/// What `entry` lists, in the sections of what it installs and in `others`.
fn ranges<'e>(entry: &'e Entry, others: &[&str]) -> BTreeMap<&'e str, &'e str> {
    let own = ["devDependencies", "dependencies", "optionalDependencies"];
    (others.iter().chain(&own))
        .filter_map(|section| entry.get(*section)?.as_object())
        .flatten()
        .filter_map(|(name, range)| Some((name.as_str(), range.as_str()?)))
        .collect()
}

struct Tree<'p> {
    packages: &'p BTreeMap<String, Entry>,
    existing: &'p Existing,
    /// What is in the `node_modules` of each folder: a name and an install path.
    children: BTreeMap<&'p str, Vec<(&'p str, &'p str)>>,
    asked: BTreeMap<String, Asked<'p>>,
}

impl<'p> Tree<'p> {
    /// What is in the `node_modules` of `folder`, whose folders above are `above`.
    /// `recorded` is the same section in the replaced lockfile.
    fn below(&self, folder: &'p str, above: &[&'p str], recorded: Option<&Entry>) -> Option<Entry> {
        let path: Vec<&str> = above.iter().copied().chain([folder]).collect();
        let section: Entry = (self.children.get(folder)?.iter())
            // Projects that link each other go round in circles.
            .filter(|(_, at)| !above.contains(&self.folder_of(at)))
            .map(|(name, at)| {
                let recorded = recorded.and_then(|section| section.get(*name)?.as_object());
                let node = self.node(name, at, &path, recorded);
                (name.to_string(), Value::Object(node))
            })
            .collect();
        (!section.is_empty()).then_some(section)
    }

    /// Where the package at `at` really is, which for a link is elsewhere.
    fn folder_of(&self, at: &'p str) -> &'p str {
        let entry = &self.packages[at];
        let target = is_set(entry, "link").then(|| text(entry, "resolved"));
        target.flatten().unwrap_or(at)
    }

    fn node(&self, name: &str, at: &'p str, path: &[&'p str], recorded: Option<&Entry>) -> Entry {
        let entry = &self.packages[at];
        let folder = self.folder_of(at);
        let mut node = Entry::new();
        let mut set = |key: &str, value: Value| node.insert(key.to_string(), value);
        let version = text(entry, "version").unwrap_or_default();
        let resolved = text(entry, "resolved");
        let asked = self.asked.get(at);
        let is_address =
            |range: &str| range.starts_with("https://") || range.starts_with("http://");
        if is_set(entry, "link") {
            set("version", format!("file:{folder}").into());
        } else if let Some(file) = resolved.filter(|it| it.starts_with("file:")) {
            let is_archive = aube_util::pkg::is_tarball_name(file);
            set("version", if is_archive { file } else { version }.into());
        } else if let Some(commit) = resolved.filter(|it| it.starts_with("git")) {
            set("version", commit.into());
            let from = asked.map(|asked| format!("{name}@{}", asked.range));
            set("from", from.unwrap_or_else(|| commit.to_string()).into());
        } else if let Some(address) = asked.map(|asked| asked.range).filter(|it| is_address(it)) {
            set("version", address.into());
        } else {
            let alias = text(entry, "name").filter(|own| *own != name);
            let version =
                alias.map_or_else(|| version.to_string(), |own| format!("npm:{own}@{version}"));
            set("version", version.into());
            if let Some(resolved) = resolved {
                set("resolved", resolved.into());
            }
        }
        let in_bundle = |at: &str| {
            self.packages
                .get(at)
                .is_some_and(|it| is_set(it, "inBundle"))
        };
        if in_bundle(at) && super::bundle::shipping_bundler(at, in_bundle).is_some() {
            set("bundled", true.into());
        }
        for key in [
            "integrity",
            "extraneous",
            "peer",
            "devOptional",
            "dev",
            "optional",
        ] {
            if let Some(value) = entry.get(key) {
                set(key, value.clone());
            }
        }
        if let Some(requires) = self.packages.get(folder).and_then(requires) {
            set("requires", requires.into());
        }
        // An override changes what a package requires, and the entries don't say so.
        if let Some(recorded) = recorded
            && recorded.get("version") == node.get("version")
            && self.is_unchanged(at)
            && self.is_unchanged(folder)
        {
            for key in ["from", "requires"] {
                if let Some(value) = recorded.get(key) {
                    node.insert(key.to_string(), value.clone());
                }
            }
        }
        let nested = recorded.and_then(|node| node.get("dependencies")?.as_object());
        if let Some(below) = self.below(folder, path, nested) {
            node.insert("dependencies".to_string(), below.into());
        }
        node
    }

    /// Whether the replaced lockfile says the same of what the package at `at` installs.
    fn is_unchanged(&self, at: &str) -> bool {
        let sections = |packages: &'p BTreeMap<String, Entry>| {
            packages
                .get(at)
                .map(|entry| ranges(entry, &["peerDependencies"]))
        };
        sections(self.packages) == sections(&self.existing.packages)
    }
}

/// What `entry`'s package installs, without its peers, which npm 6 leaves alone. `None` for
/// one that lists nothing at all.
fn requires(entry: &Entry) -> Option<Entry> {
    if ranges(entry, &["peerDependencies"]).is_empty() {
        return None;
    }
    let requires = ranges(entry, &[]).into_iter().map(|(name, range)| {
        let range = match range.strip_prefix("file:") {
            Some(path) => format!("file:{}", aube_util::path::normalize_dep_path(path)),
            None => range.to_string(),
        };
        (name.to_string(), range.into())
    });
    Some(requires.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn section(packages: Value, existing: Value) -> Value {
        let packages = serde_json::from_value(packages).unwrap();
        let existing = serde_json::from_value(existing).unwrap();
        dependencies(&packages, &existing).unwrap().into()
    }

    #[test]
    fn an_archive_and_a_bundled_package_say_so() {
        let packages = json!({
            "": { "dependencies": { "a": "1.0.0", "file": "file:file-1.0.0.tgz" } },
            "node_modules/a": { "version": "1.0.0", "dependencies": { "z": "^1.0.0" } },
            "node_modules/a/node_modules/z": { "version": "1.2.0", "inBundle": true },
            "node_modules/file": { "version": "1.0.0", "resolved": "file:file-1.0.0.tgz" },
        });
        let want = json!({
            "a": {
                "version": "1.0.0",
                "requires": { "z": "^1.0.0" },
                "dependencies": { "z": { "version": "1.2.0", "bundled": true } },
            },
            "file": { "version": "file:file-1.0.0.tgz" },
        });
        assert_eq!(section(packages, json!({})), want);
    }

    /// An override put the repository in place of `^1.0.0`, which the entries still have.
    #[test]
    fn what_an_override_made_of_a_range_stays_until_the_package_changes() {
        let commit = "git+ssh://git@github.com/acme/g.git#0123456789abcdef0123456789abcdef01234567";
        let packages = |range: &str| {
            json!({
                "": { "dependencies": { "a": "1.0.0" } },
                "node_modules/a": { "version": "1.0.0", "dependencies": { "g": range } },
                "node_modules/g": { "version": "1.0.0", "resolved": commit },
            })
        };
        let older = |requires: &str, from: &str| {
            json!({
                "a": { "version": "1.0.0", "requires": { "g": requires } },
                "g": { "version": commit, "from": from },
            })
        };
        let recorded = older("github:acme/g", "g@github:acme/g");
        let existing = json!({ "packages": packages("^1.0.0"), "dependencies": recorded });
        assert_eq!(section(packages("^1.0.0"), existing.clone()), recorded);
        let changed = section(packages("^1.2.0"), existing);
        assert_eq!(changed["a"], older("^1.2.0", "")["a"]);
    }

    #[test]
    fn projects_that_link_each_other_end() {
        let link = |to: &str| json!({ "resolved": to, "link": true });
        let packages = json!({
            "node_modules/one": link("packages/one"),
            "packages/one": {},
            "packages/one/node_modules/two": link("packages/two"),
            "packages/two": {},
            "packages/two/node_modules/one": link("packages/one"),
        });
        let two = json!({ "two": { "version": "file:packages/two" } });
        let want = json!({ "one": { "version": "file:packages/one", "dependencies": two } });
        assert_eq!(section(packages, json!({})), want);
    }
}
