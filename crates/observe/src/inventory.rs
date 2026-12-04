//! Encoded-byte-safe names for bounded inventory readers.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn literal(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('~')
        && !value.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\')
}

pub(crate) fn handle(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "~".into();
    };
    if literal(value) {
        return value.into();
    }
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::with_capacity(44);
    out.push('~');
    for chunk in digest.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(URL[((word >> 18) & 63) as usize] as char);
        out.push(URL[((word >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(URL[((word >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(URL[(word & 63) as usize] as char);
        }
    }
    out
}

pub(crate) fn valid_handle(value: &str) -> bool {
    if value == "~" {
        return true;
    }
    if value.starts_with('~') {
        return value.len() == 44
            && value.as_bytes()[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(b));
    }
    literal(value)
}

/// Longest UTF-8 prefix, measured after JSON string escaping, including quotes.
pub(crate) fn prefix(value: &str, encoded_limit: usize) -> String {
    let mut low = 0;
    let mut high = value.len().min(encoded_limit.saturating_sub(2));
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        let mut end = middle;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        if serde_json::to_string(&value[..end])
            .expect("JSON string")
            .len()
            <= encoded_limit
        {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    while !value.is_char_boundary(low) {
        low -= 1;
    }
    value[..low].into()
}

pub(crate) fn label(value: Option<&str>) -> (Value, bool) {
    match value {
        None => (Value::Null, false),
        Some(value) => {
            let label = prefix(value, 130);
            let shortened = label.len() != value.len();
            (Value::String(label), shortened)
        }
    }
}

/// Source names share a handle only when their normalized source value is equal.
/// Missing and non-string optional names deliberately normalize to one None group.
#[derive(Default)]
pub(crate) struct HandleIndex {
    values: BTreeMap<String, Option<String>>,
}
impl HandleIndex {
    pub fn insert(&mut self, value: Option<&str>) -> Result<String, String> {
        let key = handle(value);
        self.insert_key(&key, value)?;
        Ok(key)
    }
    fn insert_key(&mut self, key: &str, value: Option<&str>) -> Result<(), String> {
        if let Some(old) = self.values.get(key) {
            if old.as_deref() != value {
                return Err("ledger name handle collision".into());
            }
        } else {
            self.values.insert(key.into(), value.map(str::to_owned));
        }
        Ok(())
    }
    pub fn get(&self, key: &str) -> Option<&Option<String>> {
        self.values.get(key)
    }
}

/// A bounded display projection. Arrays retain a contiguous prefix and the first
/// clipped element; the original complete value remains in the item reader.
pub(crate) fn preview(value: &Value, limit: usize) -> (Value, bool) {
    assert!(limit >= 2);
    let wire = value.to_string();
    if wire.len() <= limit {
        return (value.clone(), false);
    }
    let clipped = match value {
        Value::String(text) => Value::String(prefix(text, limit)),
        Value::Array(values) => {
            let mut kept = Vec::new();
            let mut size = 2;
            for value in values {
                let comma = usize::from(!kept.is_empty());
                if size + comma + 2 > limit {
                    break;
                }
                let (item, cut) = preview(value, limit - size - comma);
                size += comma + item.to_string().len();
                kept.push(item);
                if cut {
                    break;
                }
            }
            Value::Array(kept)
        }
        _ => Value::String(prefix(&wire, limit)),
    };
    (clipped, true)
}

/// Metadata carries its own truncation marker, inside the stated encoded budget.
pub(crate) fn marked(value: &Value, limit: usize) -> Value {
    let wire = value.to_string();
    if wire.len() <= limit {
        return value.clone();
    }
    let mut result = serde_json::json!({"text":"","bytes":wire.len(),"truncated":true});
    let available = limit - result.to_string().len() + 2;
    result["text"] = prefix(value.as_str().unwrap_or(&wire), available).into();
    result
}

/// Row display strings include their suffix on the wire. Owner facet labels
/// remain bare prefixes because their entries already carry the handle.
pub(crate) fn display_name(value: Option<&str>) -> (Value, bool) {
    let (label, shortened) = label(value);
    let display = match (label, shortened) {
        (Value::String(text), true) => {
            let key = handle(value);
            Value::String(format!("{text}… #{}", &key[1..7]))
        }
        (label, _) => label,
    };
    (display, shortened)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_cannot_replace_another_value() {
        let mut index = HandleIndex::default();
        index.insert_key("forced", Some("first")).unwrap();
        assert!(index.insert_key("forced", Some("second")).is_err());
        assert_eq!(index.get("forced").unwrap().as_deref(), Some("first"));
        assert!(index.insert_key("forced", None).is_err());
    }

    #[test]
    fn reserved_prefix_cannot_impersonate_a_digest() {
        let long = "x".repeat(17000);
        let digest = handle(Some(&long));
        let literal_digest = handle(Some(&digest));
        assert_eq!(digest.len(), 44);
        assert_ne!(digest, literal_digest);
        assert!(valid_handle(&digest));
        assert!(valid_handle(&literal_digest));
        assert_ne!(handle(Some("")), handle(None));
    }

    #[test]
    fn label_boundary_accounts_for_escaping_and_utf8() {
        let value = "\"\\\n日本語".repeat(100);
        let chosen = prefix(&value, 130);
        assert!(serde_json::to_string(&chosen).unwrap().len() <= 130);
        let next = value[chosen.len()..].chars().next().unwrap();
        assert!(
            serde_json::to_string(&(chosen.clone() + &next.to_string()))
                .unwrap()
                .len()
                > 130
        );
        assert!(value.starts_with(&chosen));
    }
}
