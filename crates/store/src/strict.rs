//! Strict ordered JSON. RawValue validates syntax before original numeric lexemes are retained.
//! serde_json's arbitrary_precision parser alone normalizes exponent spelling.
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::{Map, Number, Value, value::RawValue};
use std::{collections::HashSet, fmt};
struct Object(Vec<(String, Box<RawValue>)>);
impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Ordered;
        impl<'de> Visitor<'de> for Ordered {
            type Value = Object;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object, A::Error> {
                let mut seen = HashSet::new();
                let mut fields = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("dup_key"));
                    }
                    fields.push((key, map.next_value::<Box<RawValue>>()?));
                }
                Ok(Object(fields))
            }
        }
        deserializer.deserialize_map(Ordered)
    }
}
pub fn parse(bytes: &[u8]) -> Result<Value, &'static str> {
    let raw: Box<RawValue> = serde_json::from_slice(bytes).map_err(|_| "parse")?;
    value(&raw, 0)
}
fn value(raw: &RawValue, depth: usize) -> Result<Value, &'static str> {
    if depth > 128 {
        return Err("parse");
    }
    let text = raw.get().trim();
    match text.as_bytes().first() {
        Some(b'{') => {
            let object: Object = serde_json::from_str(text).map_err(|e| {
                if e.to_string().contains("dup_key") {
                    "dup_key"
                } else {
                    "parse"
                }
            })?;
            let mut map = Map::new();
            for (key, raw) in object.0 {
                map.insert(key, value(&raw, depth + 1)?);
            }
            Ok(Value::Object(map))
        }
        Some(b'[') => {
            let rows: Vec<Box<RawValue>> = serde_json::from_str(text).map_err(|_| "parse")?;
            Ok(Value::Array(
                rows.iter()
                    .map(|r| value(r, depth + 1))
                    .collect::<Result<_, _>>()?,
            ))
        }
        Some(b'-' | b'0'..=b'9') => {
            // The RawValue deserializer has already checked the complete number grammar.
            Ok(Value::Number(Number::from_string_unchecked(
                text.to_owned(),
            )))
        }
        _ => serde_json::from_str(text).map_err(|_| "parse"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_exact_numbers_key_order_and_empty_shapes() {
        let bytes=br#"{"b":18446744073709551616,"a":[1E2,-0,1.0,{},[]],"$serde_json::private::Number":"not a number"}"#;
        assert_eq!(parse(bytes).unwrap().to_string().as_bytes(), bytes);
    }
    #[test]
    fn duplicates_invalid_utf8_and_trailing_values_fail() {
        for bytes in [br#"{"a":{"b":1,"b":2}}"#.as_slice(), br#"{"a":1,"a":2}"#] {
            assert_eq!(parse(bytes), Err("dup_key"));
        }
        for bytes in [
            b"{}{}".as_slice(),
            b"\xef\xbb\xbf{}",
            b"{\"x\":NaN}",
            b"\"\xff\"",
            b"1e",
        ] {
            assert_eq!(parse(bytes), Err("parse"));
        }
    }
}
