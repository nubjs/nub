//! Manifest fields as a package declares them: `engines`, `funding`, `os`,
//! `cpu`, `libc`, `license`, `bin`, and the ones only npm reads
//! ([`NpmOnly`]).
//!
//! npm copies each into every `package-lock.json` entry verbatim
//! (`@npmcli/arborist` `metaFieldFromPkg`), so the legacy array
//! `"engines": ["node >= 0.8.0"]`, a `funding` array of several sponsors,
//! `"os": "darwin"` and a list of licenses are lockfile content, not noise
//! to normalize away. One parse keeps the declared value for the npm
//! lockfile and offers the narrower view everything else reads: an engine
//! check or the pnpm writer wants only the string entries of the object
//! form, a platform check only the string entries of a list, a license
//! report one license.

use crate::dev_engines::{DevEngineDependency, one_or_many_tolerant};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use smallvec::SmallVec;
use std::borrow::Cow;

/// `engines` as declared. The string entries of the object form are the
/// engine ranges ([`Engines::get`], [`Engines::iter`]); any other shape is
/// kept for the npm lockfile and constrains nothing, as in npm.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Engines(Option<Value>);

impl Engines {
    /// The declared value, `None` where npm records nothing.
    pub fn declared(&self) -> Option<&Value> {
        self.0.as_ref()
    }

    pub fn is_unset(&self) -> bool {
        self.0.is_none()
    }

    pub fn get(&self, engine: &str) -> Option<&str> {
        self.0.as_ref()?.as_object()?.get(engine)?.as_str()
    }

    /// The string-valued entries of the object form, in declared order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .as_ref()
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(engine, range)| Some((engine.as_str(), range.as_str()?)))
    }

    /// The `runtime` entries. pnpm reads them here as in `devEngines`, for a
    /// project that needs the runtime in production too.
    pub fn runtime(&self) -> Vec<DevEngineDependency> {
        let entries = self.0.as_ref().and_then(|engines| engines.get("runtime"));
        one_or_many_tolerant(entries.cloned().unwrap_or_default()).unwrap_or_default()
    }

    /// Set one engine range, replacing a declared value that is not an
    /// object.
    pub fn insert(&mut self, engine: impl Into<String>, range: impl Into<String>) {
        if !self.0.as_ref().is_some_and(Value::is_object) {
            self.0 = Some(Value::Object(Default::default()));
        }
        if let Some(Value::Object(map)) = &mut self.0 {
            map.insert(engine.into(), Value::String(range.into()));
        }
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Engines {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(entries: I) -> Self {
        let map: serde_json::Map<String, Value> = entries
            .into_iter()
            .map(|(engine, range)| (engine.into(), Value::String(range.into())))
            .collect();
        Self(recorded(Value::Object(map)))
    }
}

impl<'de> Deserialize<'de> for Engines {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Ok(Self(Option::<Value>::deserialize(de)?.and_then(recorded)))
    }
}

impl Serialize for Engines {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// `funding` as npm records it: the declared value, except that a bare URL
/// string becomes `{"url": …}` (`@npmcli/package-json` normalizes every
/// manifest it reads that way). An object keeps every key and an array
/// every element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Funding(Option<Value>);

impl Funding {
    /// npm's record of a manifest's `funding` field.
    pub fn from_declared(value: Option<&Value>) -> Self {
        Self(value.cloned().and_then(funding_record))
    }

    /// The value npm writes, `None` where it writes nothing.
    pub fn declared(&self) -> Option<&Value> {
        self.0.as_ref()
    }

    pub fn is_unset(&self) -> bool {
        self.0.is_none()
    }
}

impl<'de> Deserialize<'de> for Funding {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Ok(Self(
            Option::<Value>::deserialize(de)?.and_then(funding_record),
        ))
    }
}

impl Serialize for Funding {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// `os`, `cpu` or `libc` as declared. A platform check reads the string
/// entries (a bare string is a list of one, and anything that is not a
/// string constrains nothing); the npm lockfile copies the declared value.
///
/// Most packages declare zero or one entry, so two inline slots keep the
/// list off the heap, and the declared value is stored only where it is
/// not simply that list as an array.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Platform {
    entries: SmallVec<[String; 2]>,
    /// A bare string, or an array holding something besides strings.
    other: Option<Box<Value>>,
}

impl Platform {
    /// The value npm writes, `None` where it writes nothing.
    pub fn declared(&self) -> Option<Cow<'_, Value>> {
        match &self.other {
            Some(value) => Some(Cow::Borrowed(value)),
            None if self.entries.is_empty() => None,
            None => Some(Cow::Owned(self.entries.to_vec().into())),
        }
    }

    pub fn is_unset(&self) -> bool {
        self.other.is_none() && self.entries.is_empty()
    }

    pub fn as_slice(&self) -> &[String] {
        &self.entries
    }

    /// Append an entry; the value is a list from then on.
    pub fn push(&mut self, entry: String) {
        self.other = None;
        self.entries.push(entry);
    }

    fn from_declared(value: Value) -> Self {
        let Some(value) = recorded(value) else {
            return Self::default();
        };
        match value {
            Value::Array(items) if items.iter().all(Value::is_string) => items
                .into_iter()
                .filter_map(|item| match item {
                    Value::String(entry) => Some(entry),
                    _ => None,
                })
                .collect(),
            other => Self {
                entries: match &other {
                    Value::String(entry) => [entry.clone()].into_iter().collect(),
                    Value::Array(items) => items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect(),
                    _ => SmallVec::new(),
                },
                other: Some(Box::new(other)),
            },
        }
    }
}

/// The entries, as a platform warning names them.
impl std::fmt::Debug for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(&self.entries).finish()
    }
}

impl std::ops::Deref for Platform {
    type Target = [String];

    fn deref(&self) -> &[String] {
        &self.entries
    }
}

impl<'a> IntoIterator for &'a Platform {
    type Item = &'a String;
    type IntoIter = std::slice::Iter<'a, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

impl FromIterator<String> for Platform {
    fn from_iter<I: IntoIterator<Item = String>>(entries: I) -> Self {
        Self {
            entries: entries.into_iter().collect(),
            other: None,
        }
    }
}

impl From<Vec<String>> for Platform {
    fn from(entries: Vec<String>) -> Self {
        entries.into_iter().collect()
    }
}

impl<'de> Deserialize<'de> for Platform {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Ok(Option::<Value>::deserialize(de)?
            .map(Self::from_declared)
            .unwrap_or_default())
    }
}

impl Serialize for Platform {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.declared().serialize(serializer)
    }
}

/// `bin` as declared: one path, named after the package, or command names
/// mapped to paths in the order the manifest lists them. bun's lockfile
/// copies the declared value; npm's sorts the commands and everything else
/// reads them by name ([`Bin::commands`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Bin {
    #[default]
    Unset,
    Path(String),
    Commands(Vec<(String, String)>),
}

impl Bin {
    /// The value bun writes, `None` where it writes nothing.
    pub fn declared(&self) -> Option<Value> {
        match self {
            Self::Unset => None,
            Self::Path(path) => Some(Value::String(path.clone())),
            Self::Commands(commands) => Some(Value::Object(
                commands
                    .iter()
                    .map(|(name, path)| (name.clone(), Value::String(path.clone())))
                    .collect(),
            )),
        }
    }

    pub fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }

    /// Each command and its path, in declared order. A bare path is the
    /// command named after `package` less its scope, as npm names it.
    pub fn commands(&self, package: &str) -> Vec<(String, String)> {
        match self {
            Self::Unset => Vec::new(),
            Self::Path(path) => {
                let name = package.rsplit('/').next().unwrap_or(package);
                vec![(name.to_string(), path.clone())]
            }
            Self::Commands(commands) => commands.clone(),
        }
    }

    /// A manifest's `bin` value. A command whose path is not a string is
    /// dropped; nothing else is checked here, so a linker still validates
    /// each name and path.
    pub fn from_declared(value: Value) -> Self {
        match value {
            Value::String(path) if !path.is_empty() => Self::Path(path),
            Value::Object(entries) => {
                let commands: Vec<(String, String)> = entries
                    .into_iter()
                    .filter_map(|(name, path)| match path {
                        Value::String(path) => Some((name, path)),
                        _ => None,
                    })
                    .collect();
                if commands.is_empty() {
                    Self::Unset
                } else {
                    Self::Commands(commands)
                }
            }
            _ => Self::Unset,
        }
    }
}

impl<'de> Deserialize<'de> for Bin {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Ok(Option::<Value>::deserialize(de)?
            .map(Self::from_declared)
            .unwrap_or_default())
    }
}

impl Serialize for Bin {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.declared().serialize(serializer)
    }
}

/// `license` as npm records it: the `type` of a `{"type": …, "url": …}`
/// object, anything else as declared, so a list of licenses stays a list.
/// [`License::summary`] is the one license a report names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct License(Option<Value>);

impl License {
    /// npm's record of a manifest's `license` field.
    pub fn from_declared(value: Option<&Value>) -> Self {
        Self(value.cloned().and_then(license_record))
    }

    /// The value npm writes, `None` where it writes nothing.
    pub fn declared(&self) -> Option<&Value> {
        self.0.as_ref()
    }

    pub fn is_unset(&self) -> bool {
        self.0.is_none()
    }

    /// The license a report names: the record when it is a string, else
    /// the first entry of a list that is a string or a `{"type": …}`
    /// object.
    pub fn summary(&self) -> Option<&str> {
        fn named(value: &Value) -> Option<&str> {
            match value {
                Value::String(name) => Some(name.as_str()),
                Value::Object(map) => map.get("type")?.as_str(),
                _ => None,
            }
            .filter(|name| !name.is_empty())
        }
        match self.0.as_ref()? {
            Value::Array(items) => items.iter().find_map(named),
            other => named(other),
        }
    }
}

impl From<&str> for License {
    fn from(name: &str) -> Self {
        Self::from_declared(Some(&Value::String(name.to_string())))
    }
}

impl From<String> for License {
    fn from(name: String) -> Self {
        Self(recorded(Value::String(name)))
    }
}

impl<'de> Deserialize<'de> for License {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Ok(Self(
            Option::<Value>::deserialize(de)?.and_then(license_record),
        ))
    }
}

impl Serialize for License {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

fn license_record(value: Value) -> Option<Value> {
    if let Value::Object(map) = &value
        && let Some(kind) = map.get("type").cloned().and_then(recorded)
    {
        return Some(kind);
    }
    recorded(value)
}

/// What npm's lockfile copies from a manifest that nothing else here reads
/// (`workspaces`, `acceptDependencies`), as declared. A key added to
/// [`NpmOnly::KEYS`] reaches every lockfile entry npm writes it in; the
/// parsers that fill it test that they read every key.
///
/// Almost no published package declares one, so they sit behind one
/// pointer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NpmOnly(Option<Box<[Option<Value>; NPM_ONLY_KEYS.len()]>>);

const NPM_ONLY_KEYS: [&str; 2] = ["acceptDependencies", "workspaces"];

impl NpmOnly {
    /// The keys, as npm names them, in the order of Arborist's
    /// `pkgMetaKeys`.
    pub const KEYS: [&'static str; NPM_ONLY_KEYS.len()] = NPM_ONLY_KEYS;

    /// npm's record of a manifest whose fields `field` reads.
    pub fn from_manifest<'v>(field: impl Fn(&str) -> Option<&'v Value>) -> Self {
        let values = Self::KEYS.map(|key| field(key).cloned().and_then(recorded));
        Self(values.iter().any(Option::is_some).then(|| Box::new(values)))
    }

    /// The value npm writes for `key`, `None` where it writes nothing.
    pub fn get(&self, key: &str) -> Option<&Value> {
        let index = Self::KEYS.iter().position(|known| *known == key)?;
        self.0.as_ref()?[index].as_ref()
    }

    /// The keys npm writes, each with its value.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &Value)> {
        self.0.iter().flat_map(|values| {
            Self::KEYS
                .iter()
                .zip(values.iter())
                .filter_map(|(key, value)| Some((*key, value.as_ref()?)))
        })
    }

    pub fn is_unset(&self) -> bool {
        self.0.is_none()
    }
}

/// A map of the keys npm writes, so `#[serde(flatten)]` puts them beside a
/// manifest's other fields.
impl Serialize for NpmOnly {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

/// Reads [`NpmOnly::KEYS`] from a map and ignores every other key.
impl<'de> Deserialize<'de> for NpmOnly {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let map = Option::<serde_json::Map<String, Value>>::deserialize(de)?.unwrap_or_default();
        Ok(Self::from_manifest(|key| map.get(key)))
    }
}

fn funding_record(value: Value) -> Option<Value> {
    recorded(match value {
        Value::String(url) if !url.is_empty() => Value::Object(
            [("url".to_string(), Value::String(url))]
                .into_iter()
                .collect(),
        ),
        other => other,
    })
}

/// What npm keeps of a manifest field: nothing for a falsy value or an
/// empty object or array, the value itself otherwise.
pub fn recorded(value: Value) -> Option<Value> {
    let empty = match &value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    };
    (!empty).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bin_keeps_the_declared_shape_and_order() {
        let bin = |value: Value| serde_json::from_value::<Bin>(value).unwrap();
        let path = bin(json!("./cli.js"));
        assert_eq!(path.declared(), Some(json!("./cli.js")));
        assert_eq!(
            path.commands("@scope/tool"),
            [("tool".to_string(), "./cli.js".to_string())]
        );
        let commands = bin(json!({"zz": "z.js", "aa": "a.js", "bad": 1}));
        assert_eq!(
            serde_json::to_string(&commands).unwrap(),
            r#"{"zz":"z.js","aa":"a.js"}"#,
            "declared order, string paths only"
        );
        let names = commands.commands("x").into_iter().map(|(name, _)| name);
        assert_eq!(names.collect::<Vec<_>>(), ["zz", "aa"]);
        for unset in [json!(""), json!({}), json!(null), json!(["cli.js"])] {
            assert!(bin(unset.clone()).is_unset(), "{unset}");
        }
    }

    fn engines(value: Value) -> Engines {
        serde_json::from_value(value).unwrap()
    }

    fn funding(value: Value) -> Funding {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn engines_keep_the_declared_shape_and_read_only_string_ranges() {
        let legacy = engines(json!(["node >= 0.8.0"]));
        assert_eq!(legacy.declared(), Some(&json!(["node >= 0.8.0"])));
        assert_eq!(legacy.iter().count(), 0);

        let mixed = engines(json!({"node": ">=4", "npm": 3}));
        assert_eq!(mixed.declared(), Some(&json!({"node": ">=4", "npm": 3})));
        assert_eq!(mixed.get("node"), Some(">=4"));
        assert_eq!(mixed.get("npm"), None);

        assert_eq!(engines(json!("node >= 0.4")).get("node"), None);
        assert!(engines(json!(5)).declared().is_some());
    }

    #[test]
    fn values_npm_drops_are_unset() {
        for empty in [
            json!(null),
            json!({}),
            json!([]),
            json!(""),
            json!(false),
            json!(0),
        ] {
            assert!(engines(empty.clone()).is_unset(), "engines {empty}");
            assert!(funding(empty.clone()).is_unset(), "funding {empty}");
        }
    }

    #[test]
    fn funding_turns_only_a_bare_url_into_an_object() {
        assert_eq!(
            funding(json!("https://example.com/a")).declared(),
            Some(&json!({"url": "https://example.com/a"}))
        );
        let declared = json!([
            "https://example.com/a",
            {"type": "github", "url": "https://example.com/b", "extra": 1}
        ]);
        assert_eq!(funding(declared.clone()).declared(), Some(&declared));
        let object = json!({"type": "github", "url": "https://example.com/c"});
        assert_eq!(funding(object.clone()).declared(), Some(&object));
    }

    #[test]
    fn platform_keeps_the_declared_shape_and_checks_read_string_entries() {
        let platform = |value: Value| -> Platform { serde_json::from_value(value).unwrap() };
        for (declared, entries) in [
            (json!("darwin"), vec!["darwin"]),
            (json!(["linux", "darwin"]), vec!["linux", "darwin"]),
            (json!([null]), vec![]),
            (json!(["glibc", null]), vec!["glibc"]),
        ] {
            let parsed = platform(declared.clone());
            assert_eq!(parsed.as_slice(), entries, "entries of {declared}");
            assert_eq!(
                parsed.declared().as_deref(),
                Some(&declared),
                "record of {declared}"
            );
            assert_eq!(serde_json::to_value(&parsed).unwrap(), declared);
        }
        for empty in [json!(null), json!([]), json!("")] {
            assert!(platform(empty.clone()).is_unset(), "{empty}");
        }
        let mut pushed = platform(json!("darwin"));
        pushed.push("linux".to_string());
        assert_eq!(
            pushed.declared().as_deref(),
            Some(&json!(["darwin", "linux"]))
        );
    }

    #[test]
    fn license_keeps_a_list_and_reads_a_type() {
        let license = |value: Value| -> License { serde_json::from_value(value).unwrap() };
        let list = json!([
            {"type": "BSD", "url": "https://example.com/BSD"},
            {"type": "MIT"}
        ]);
        for (declared, record, summary) in [
            (json!("MIT"), Some(json!("MIT")), Some("MIT")),
            (
                json!({"type": "ISC", "url": "https://example.com/ISC"}),
                Some(json!("ISC")),
                Some("ISC"),
            ),
            (list.clone(), Some(list), Some("BSD")),
            (
                json!([null, "Apache-2.0"]),
                Some(json!([null, "Apache-2.0"])),
                Some("Apache-2.0"),
            ),
            (
                json!({"url": "https://example.com/L"}),
                Some(json!({"url": "https://example.com/L"})),
                None,
            ),
            (json!({"type": ""}), Some(json!({"type": ""})), None),
            (json!(""), None, None),
            (json!(null), None, None),
        ] {
            let parsed = license(declared.clone());
            assert_eq!(parsed.declared(), record.as_ref(), "record of {declared}");
            assert_eq!(parsed.summary(), summary, "summary of {declared}");
        }
    }

    #[test]
    fn npm_only_keeps_what_npm_records_of_its_keys() {
        let declared = json!({
            "workspaces": ["packages/*"],
            "acceptDependencies": {"a": "^2"},
            "license": "MIT",
            "dependencies": {"a": "^1"}
        });
        let parsed: NpmOnly = serde_json::from_value(declared).unwrap();
        assert_eq!(parsed.get("workspaces"), Some(&json!(["packages/*"])));
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            json!({"acceptDependencies": {"a": "^2"}, "workspaces": ["packages/*"]})
        );
        let empty: NpmOnly = serde_json::from_value(json!({"workspaces": []})).unwrap();
        assert!(empty.is_unset());
        assert_eq!(serde_json::to_value(&empty).unwrap(), json!({}));
    }

    #[test]
    fn engines_keep_their_runtime_beside_the_ranges() {
        let declared = json!({"node": ">=22", "runtime": {"name": "node", "version": "24.4.1"}});
        let read = engines(declared.clone());
        assert_eq!(read.iter().collect::<Vec<_>>(), [("node", ">=22")]);
        assert_eq!(read.runtime()[0].version.as_deref(), Some("24.4.1"));
        assert_eq!(serde_json::to_value(&read).unwrap(), declared);
        assert!(engines(json!(["node >= 0.8.0"])).runtime().is_empty());
    }

    #[test]
    fn inserting_a_range_replaces_a_legacy_shape() {
        let mut legacy = engines(json!(["node >= 0.8.0"]));
        legacy.insert("node", ">=12");
        assert_eq!(legacy.declared(), Some(&json!({"node": ">=12"})));
        assert_eq!([("node", ">=12")].into_iter().collect::<Engines>(), legacy);
    }
}
