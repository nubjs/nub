//! What npm 12 and Bun 1.4.4 record of the `packageExtensions` in a project's
//! `package.json`.
//!
//! Both list a package as the extension leaves it, so an entry alone doesn't tell what the
//! package declares from what the project gave it. The record beside it does, and it is how
//! either tool notices that a rule changed.

use serde_json::{Map, Value};
use sha2::Digest as _;

/// What the project's rules did to one package, by the names of the dependencies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedExtension {
    /// The rule's key. Only npm records it, for the one rule that can match a package.
    pub selector: Option<String>,
    /// Bun lists the optional ones here as well.
    pub dependencies: Vec<String>,
    pub optional_dependencies: Vec<String>,
    pub peer_dependencies: Vec<String>,
    /// For npm the names in the rule's `peerDependenciesMeta`. For Bun the peers the package
    /// declares itself and the rule made optional.
    pub peer_dependencies_meta: Vec<String>,
}

impl AppliedExtension {
    /// Reads npm's `packageExtensionsApplied`.
    pub(crate) fn from_npm(record: &Value) -> Self {
        Self {
            selector: record
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string),
            dependencies: names(record, "dependencies"),
            optional_dependencies: names(record, "optionalDependencies"),
            peer_dependencies: names(record, "peerDependencies"),
            peer_dependencies_meta: names(record, "peerDependenciesMeta"),
        }
    }

    /// `None` for a record of Bun's: in npm's lockfile what it lists is the package's own.
    pub(crate) fn to_npm(&self) -> Option<Value> {
        let mut record = lists([
            ("dependencies", &self.dependencies),
            ("optionalDependencies", &self.optional_dependencies),
            ("peerDependencies", &self.peer_dependencies),
            ("peerDependenciesMeta", &self.peer_dependencies_meta),
        ]);
        record.insert("selector".to_string(), self.selector.clone()?.into());
        Some(Value::Object(record))
    }

    /// Reads a package's line in `packageExtensions` of `bun.lock`. Like Bun, it takes what
    /// it doesn't understand for something the package declares.
    pub(crate) fn from_bun(record: &Value) -> Option<Self> {
        let mut read = Self {
            dependencies: names(record, "dependencies"),
            peer_dependencies: names(record, "peerDependencies"),
            peer_dependencies_meta: names(record, "optionalPeers"),
            ..Self::default()
        };
        for names in [
            &mut read.dependencies,
            &mut read.peer_dependencies,
            &mut read.peer_dependencies_meta,
        ] {
            names.sort();
        }
        (read != Self::default()).then_some(read)
    }

    /// `None` for a record of npm's.
    pub(crate) fn to_bun(&self) -> Option<Value> {
        let record = lists([
            ("dependencies", &self.dependencies),
            ("peerDependencies", &self.peer_dependencies),
            ("optionalPeers", &self.peer_dependencies_meta),
        ]);
        (self.selector.is_none() && !record.is_empty()).then_some(Value::Object(record))
    }
}

fn names(record: &Value, key: &str) -> Vec<String> {
    let names = record.get(key).and_then(Value::as_array);
    let names = names.into_iter().flatten().filter_map(Value::as_str);
    names.map(str::to_string).collect()
}

fn lists<const N: usize>(names: [(&str, &Vec<String>); N]) -> Map<String, Value> {
    let named = names.into_iter().filter(|(_, names)| !names.is_empty());
    named
        .map(|(key, names)| (key.to_string(), names.clone().into()))
        .collect()
}

/// npm's `packageExtensionsHash`: the SHA-512 of the field's JSON without whitespace, the
/// keys of every object in JavaScript's order. An empty object has a hash too.
pub fn npm_package_extensions_hash(field: &Value) -> String {
    use base64::Engine as _;
    let mut json = String::new();
    write_sorted(field, &mut json);
    let digest = sha2::Sha512::digest(json.as_bytes());
    let digest = base64::engine::general_purpose::STANDARD.encode(digest);
    format!("sha512-{digest}")
}

fn write_sorted(value: &Value, json: &mut String) {
    match value {
        Value::Array(items) => {
            json.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    json.push(',');
                }
                write_sorted(item, json);
            }
            json.push(']');
        }
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            json.push('{');
            for (at, (key, value)) in fields.into_iter().enumerate() {
                if at > 0 {
                    json.push(',');
                }
                json.push_str(&Value::from(key.as_str()).to_string());
                json.push(':');
                write_sorted(value, json);
            }
            json.push('}');
        }
        scalar => json.push_str(&scalar.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The hash npm 12.2.3 writes for the first, and the keys in any order.
    #[test]
    fn the_hash_of_the_rules_is_npms() {
        let hash = "sha512-zxPsB3JLxnkFpcVFEfKFPQva/bg7bSDy7pdelRnlwk2ITESMKTWujoLhLb3Cr5yO2VKjRCA0G2jfo81dlZHkUQ==";
        let rules = json!({ "a@^1.0.0": { "dependencies": { "alone": "^1.0.0" } } });
        assert_eq!(npm_package_extensions_hash(&rules), hash);

        let mut json = String::new();
        write_sorted(
            &json!({ "b": { "z": "1", "@s/a": "\"2\"" }, "a": {} }),
            &mut json,
        );
        assert_eq!(json, r#"{"a":{},"b":{"@s/a":"\"2\"","z":"1"}}"#);
    }

    proptest::proptest! {
        /// Each format gives back what it was given, and neither writes the other's record.
        #[test]
        fn a_record_survives_its_own_lockfile_alone(
            selector in proptest::option::of("[a-z]{1,4}(@\\^1)?"),
            dependencies in proptest::collection::btree_set("(@s/)?[a-z]{1,3}", 0..3),
            peers in proptest::collection::btree_set("(@s/)?[a-z]{1,3}", 0..3),
            optional in proptest::collection::btree_set("(@s/)?[a-z]{1,3}", 0..3),
        ) {
            let record = AppliedExtension {
                selector: selector.clone(),
                dependencies: dependencies.into_iter().collect(),
                optional_dependencies: Vec::new(),
                peer_dependencies: peers.into_iter().collect(),
                peer_dependencies_meta: optional.into_iter().collect(),
            };
            let npm = record.to_npm().map(|written| AppliedExtension::from_npm(&written));
            let bun = record.to_bun().and_then(|written| AppliedExtension::from_bun(&written));
            let empty = record == AppliedExtension::default();
            if selector.is_some() {
                proptest::prop_assert_eq!((npm, bun), (Some(record), None));
            } else {
                proptest::prop_assert_eq!((npm, bun), (None, (!empty).then_some(record)));
            }
        }
    }
}
