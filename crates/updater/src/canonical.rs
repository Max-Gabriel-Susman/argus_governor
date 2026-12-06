//! The canonical form signatures are made over: the JSON value with every
//! object's keys in order, no whitespace, and whole numbers only.
//!
//! TUF leaves the encoding to the implementation; the reference uses OLPC's
//! canonical JSON. This is the same idea for the subset our metadata uses:
//! strings, whole numbers, booleans, arrays and objects. Floating-point
//! numbers have more than one spelling, so they're refused rather than
//! signed. The signer and the checker both re-encode the parsed value, so
//! the whitespace and key order of the file on the wire never matter.

use serde_json::Value;

/// The canonical bytes of `value`, or `None` if it holds a number that isn't
/// a whole number.
pub fn encode(value: &Value) -> Option<Vec<u8>> {
    if !whole(value) {
        return None;
    }
    // serde_json keeps objects in a BTreeMap (the workspace doesn't turn on
    // preserve_order), so its compact writer puts every key in order.
    serde_json::to_vec(value).ok()
}

fn whole(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_u64() || n.is_i64(),
        Value::Array(items) => items.iter().all(whole),
        Value::Object(map) => map.values().all(whole),
        Value::Null | Value::Bool(_) | Value::String(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_are_ordered_and_whitespace_dropped() {
        let a: Value =
            serde_json::from_str(r#"{ "b": 1, "a": [true, {"z": "x", "y": null}] }"#).unwrap();
        assert_eq!(
            encode(&a).unwrap(),
            br#"{"a":[true,{"y":null,"z":"x"}],"b":1}"#.to_vec()
        );
    }

    #[test]
    fn the_same_value_spelled_differently_encodes_the_same() {
        let a: Value = serde_json::from_str("{\"k\":\"v\",\"n\":3}").unwrap();
        let b: Value = serde_json::from_str("{\n  \"n\" : 3,\n  \"k\" : \"v\"\n}").unwrap();
        assert_eq!(encode(&a), encode(&b));
    }

    #[test]
    fn a_float_is_refused() {
        assert_eq!(encode(&json!({"x": 1.5})), None);
        assert_eq!(encode(&json!([1, [2.0]])), None);
        assert!(encode(&json!({"x": -3})).is_some());
    }
}
