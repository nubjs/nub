//! `engines` and `funding` as a package declares them.
//!
//! npm copies both into every `package-lock.json` entry verbatim
//! (`@npmcli/arborist` `metaFieldFromPkg`), so the legacy array
//! `"engines": ["node >= 0.8.0"]` and a `funding` array of several
//! sponsors are lockfile content, not noise to normalize away. One parse
//! keeps the declared value for the npm lockfile and offers the narrower
//! view everything else reads: an engine check or the pnpm writer wants
//! only the string entries of the object form.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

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
    fn inserting_a_range_replaces_a_legacy_shape() {
        let mut legacy = engines(json!(["node >= 0.8.0"]));
        legacy.insert("node", ">=12");
        assert_eq!(legacy.declared(), Some(&json!({"node": ">=12"})));
        assert_eq!([("node", ">=12")].into_iter().collect::<Engines>(), legacy);
    }
}
