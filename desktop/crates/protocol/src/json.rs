//! Conversions between `serde_json::Value` and `prost_types::Struct`/`Value`.

use prost_types::{ListValue, NullValue, Struct, Value, value::Kind};
use serde_json::{Map, Number, Value as JsonValue};
use std::collections::BTreeMap;

/// Maximum integer magnitude guaranteed to round-trip exactly through IEEE 754 `f64` (`2^53`).
const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;

/// Converts a `serde_json::Value` object into a `prost_types::Struct`.
///
/// Non-object JSON values yield an empty `Struct`.
pub fn json_to_struct(value: &JsonValue) -> Struct {
    match value {
        JsonValue::Object(map) => json_map_to_struct(map),
        _ => Struct::default(),
    }
}

/// Converts a `prost_types::Struct` into a `serde_json::Value::Object`.
///
/// Finite `f64` numbers that represent exact integers within `[-2^53, 2^53]` (excluding `-0.0`)
/// are emitted as JSON integers so downstream `serde` deserialization into integer fields
/// succeeds seamlessly. Non-finite floats (`NaN`, `±Infinity`) become `null`.
pub fn struct_to_json(value: &Struct) -> JsonValue {
    let mut map = Map::with_capacity(value.fields.len());
    for (key, val) in &value.fields {
        map.insert(key.clone(), value_to_json(val));
    }
    JsonValue::Object(map)
}

/// Converts any `serde_json::Value` into a `prost_types::Value`.
pub fn json_to_value(value: &JsonValue) -> Value {
    let kind = match value {
        JsonValue::Null => Kind::NullValue(NullValue::NullValue as i32),
        JsonValue::Bool(b) => Kind::BoolValue(*b),
        JsonValue::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
        JsonValue::String(s) => Kind::StringValue(s.clone()),
        JsonValue::Array(items) => Kind::ListValue(ListValue {
            values: items.iter().map(json_to_value).collect(),
        }),
        JsonValue::Object(map) => Kind::StructValue(json_map_to_struct(map)),
    };
    Value { kind: Some(kind) }
}

/// Converts a `prost_types::Value` into a `serde_json::Value`.
pub fn value_to_json(value: &Value) -> JsonValue {
    match &value.kind {
        None | Some(Kind::NullValue(_)) => JsonValue::Null,
        Some(Kind::BoolValue(b)) => JsonValue::Bool(*b),
        Some(Kind::NumberValue(n)) => number_to_json(*n),
        Some(Kind::StringValue(s)) => JsonValue::String(s.clone()),
        Some(Kind::ListValue(list)) => {
            JsonValue::Array(list.values.iter().map(value_to_json).collect())
        }
        Some(Kind::StructValue(s)) => struct_to_json(s),
    }
}

fn json_map_to_struct(map: &Map<String, JsonValue>) -> Struct {
    let mut fields = BTreeMap::new();
    for (key, val) in map {
        fields.insert(key.clone(), json_to_value(val));
    }
    Struct { fields }
}

fn number_to_json(n: f64) -> JsonValue {
    if !n.is_finite() {
        return JsonValue::Null;
    }

    if n.fract() == 0.0
        && (-MAX_EXACT_F64_INT..=MAX_EXACT_F64_INT).contains(&n)
        && !(n == 0.0 && n.is_sign_negative())
    {
        return JsonValue::Number(Number::from(n as i64));
    }

    Number::from_f64(n)
        .map(JsonValue::Number)
        .unwrap_or(JsonValue::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_nested_json_objects() {
        let input = json!({
            "null": null,
            "bool": true,
            "int": 42,
            "neg_int": -7,
            "zero": 0,
            "float": 3.25,
            "string": "hello",
            "array": [1, "two", false, null, { "nested": 99 }],
            "object": {
                "enabled": false,
                "label": "mode"
            }
        });

        let proto_struct = json_to_struct(&input);
        assert_eq!(struct_to_json(&proto_struct), input);
    }

    #[test]
    fn non_object_json_produces_empty_struct() {
        for value in [json!(null), json!(true), json!(12), json!("x"), json!([1])] {
            assert!(json_to_struct(&value).fields.is_empty());
        }
    }

    #[test]
    fn non_finite_and_empty_value_become_null() {
        assert_eq!(value_to_json(&Value { kind: None }), JsonValue::Null);
        assert_eq!(
            value_to_json(&Value {
                kind: Some(Kind::NumberValue(f64::NAN))
            }),
            JsonValue::Null
        );
        assert_eq!(
            value_to_json(&Value {
                kind: Some(Kind::NumberValue(f64::INFINITY))
            }),
            JsonValue::Null
        );
    }
}
