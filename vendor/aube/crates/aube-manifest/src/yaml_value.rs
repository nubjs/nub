use serde::Serialize;
use yaml_serde::{Number, Value};

/// What a `serde_json::Number` serializes as under `serde_json/arbitrary_precision`.
const JSON_NUMBER_TOKEN: &str = "$serde_json::private::Number";

/// `value` as a YAML tree, with every `serde_json::Number` in it a YAML number.
///
/// Hand a `serde_json::Value` to `yaml_serde` only through this. With
/// `serde_json/arbitrary_precision` in the build, `Number` serializes as a
/// one-entry map holding its text, which only serde_json's own serializers
/// read back as a number: `yaml_serde` would write `{node: 18}` as
/// `{node: {$serde_json::private::Number: '18'}}`. Cargo unifies the feature
/// into every crate of a build that asks for it, and `nub compile`'s bundler
/// asks, so release builds have it and default debug builds do not.
pub fn to_yaml_value<T: Serialize + ?Sized>(value: &T) -> Result<Value, yaml_serde::Error> {
    let mut value = yaml_serde::to_value(value)?;
    restore_json_numbers(&mut value);
    Ok(value)
}

fn restore_json_numbers(value: &mut Value) {
    match value {
        Value::Mapping(map) => {
            let number = match map.iter().next() {
                Some((Value::String(key), Value::String(text)))
                    if map.len() == 1 && key == JSON_NUMBER_TOKEN =>
                {
                    json_number(text)
                }
                _ => None,
            };
            match number {
                Some(number) => *value = Value::Number(number),
                None => map.values_mut().for_each(restore_json_numbers),
            }
        }
        Value::Sequence(items) => items.iter_mut().for_each(restore_json_numbers),
        Value::Tagged(tagged) => restore_json_numbers(&mut tagged.value),
        _ => {}
    }
}

/// The number `text` spells, held as serde_json holds it without
/// `arbitrary_precision`: an integer a `u64` or `i64` holds, else an `f64`.
fn json_number(text: &str) -> Option<Number> {
    if !text.contains(['.', 'e', 'E']) {
        if let Ok(n) = text.parse::<u64>() {
            return Some(n.into());
        }
        if let Ok(n) = text.parse::<i64>() {
            return Some(n.into());
        }
    }
    text.parse::<f64>().ok().map(Number::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This crate's tests build serde_json with `arbitrary_precision`, as a
    /// release build does (see the dev-dependency), so a JSON number reaches
    /// `yaml_serde` as the map this function exists to undo.
    #[test]
    fn a_json_number_reaches_yaml_as_the_number_it_spells() {
        let raw = yaml_serde::to_value(serde_json::Number::from(18u8)).unwrap();
        assert!(
            raw.as_mapping()
                .is_some_and(|map| map.contains_key(JSON_NUMBER_TOKEN)),
            "this test build must have serde_json's arbitrary_precision on and the \
             token named {JSON_NUMBER_TOKEN}, or it checks nothing; got {raw:?}"
        );

        let json: serde_json::Value = serde_json::from_str(
            r#"{"engines": {"node": 18, "npm": -3, "yarn": 1.5, "bun": 1e3, "list": [7]},
                "big": 18446744073709551615, "nested": {"a": {"b": 2}}}"#,
        )
        .unwrap();
        assert_eq!(
            yaml_serde::to_string(&to_yaml_value(&json).unwrap()).unwrap(),
            "engines:\n  node: 18\n  npm: -3\n  yarn: 1.5\n  bun: 1000.0\n  list:\n  - 7\n\
             big: 18446744073709551615\nnested:\n  a:\n    b: 2\n",
            "every number in a serde_json value becomes the YAML number serde_json reads it as"
        );
    }
}
