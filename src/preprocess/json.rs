use std::collections::HashSet;
use std::path::Path;

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

pub fn preprocess_json(path: &Path) -> anyhow::Result<Vec<u8>> {
    preprocess_json_from_bytes(&std::fs::read(path)?)
}

/// Same as `preprocess_json` but operates on already-loaded bytes.
pub fn preprocess_json_from_bytes(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    // `serde_json::Value` silently keeps only the last of several equal keys, so
    // minifying such a file would change its content. Reject it up front; the
    // caller then stores the file verbatim (RAW group).
    reject_duplicate_keys(bytes)?;
    let v: serde_json::Value = serde_json::from_slice(bytes)?;
    let minified = serde_json::to_vec(&v)?;
    // `serde_json` still normalizes some number spellings (`-0` becomes `0`,
    // `1E5` becomes `1e+5`). Readers may interpret those differently, so a file
    // whose numbers would change is stored verbatim (RAW group) instead.
    if !number_literals(bytes).eq(number_literals(&minified)) {
        anyhow::bail!("minifying would rewrite the text of a numeric literal");
    }
    Ok(minified)
}

/// Yields the text of every numeric literal outside string values, in document order.
///
/// Only meant for input that already parsed as JSON: outside strings, a number
/// is the only token that starts with `-` or a digit, and it ends at the first
/// byte that cannot be part of a JSON number (RFC 8259, section 6).
fn number_literals(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        while pos < bytes.len() {
            match bytes[pos] {
                b'"' => {
                    pos += 1;
                    while pos < bytes.len() && bytes[pos] != b'"' {
                        // An escape consumes the next byte, so `\"` never ends the string.
                        pos += if bytes[pos] == b'\\' { 2 } else { 1 };
                    }
                    pos += 1;
                }
                b'-' | b'0'..=b'9' => {
                    let start = pos;
                    while pos < bytes.len()
                        && matches!(bytes[pos], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                    {
                        pos += 1;
                    }
                    return Some(&bytes[start..pos]);
                }
                _ => pos += 1,
            }
        }
        None
    })
}

/// Walk the JSON document once and fail if any object contains the same key twice.
/// Keys are compared after unescaping, so `"a"` and `"\u0061"` count as equal.
fn reject_duplicate_keys(bytes: &[u8]) -> anyhow::Result<()> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    NoDuplicateKeys.deserialize(&mut de)?;
    de.end()?;
    Ok(())
}

/// Visitor that validates a document and discards it, erroring on duplicate object keys.
struct NoDuplicateKeys;

impl<'de> DeserializeSeed<'de> for NoDuplicateKeys {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NoDuplicateKeys {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(NoDuplicateKeys)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom(format!("duplicate object key {key:?}")));
            }
            map.next_value_seed(NoDuplicateKeys)?;
        }
        Ok(())
    }
}

pub fn reconstruct_json(raw: &[u8], out_path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, raw)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn strips_whitespace() {
        let result = preprocess_json_from_bytes(b"{  \"key\":  \"value\"  }").unwrap();
        assert_eq!(result, b"{\"key\":\"value\"}");
    }

    #[test]
    fn preserves_structure() {
        let input = b"{\"a\": 1, \"b\": [1, 2, 3]}";
        let result = preprocess_json_from_bytes(input).unwrap();
        let orig: serde_json::Value = serde_json::from_slice(input).unwrap();
        let processed: serde_json::Value = serde_json::from_slice(&result).unwrap();
        assert_eq!(orig, processed);
        // No spurious spaces in output
        assert!(!result.contains(&b' '));
    }

    #[test]
    fn preserves_key_order() {
        let result = preprocess_json_from_bytes(b"{\"zebra\": 1, \"alpha\": 2}").unwrap();
        assert_eq!(result, b"{\"zebra\":1,\"alpha\":2}");
    }

    #[test]
    fn preserves_number_text() {
        // Digits must survive exactly, including values beyond f64 precision.
        let input = b"{\"a\": 0.30000000000000004, \"b\": 3.141592653589793238462643383279, \"c\": 123456789012345678901234567890}";
        let result = preprocess_json_from_bytes(input).unwrap();
        assert_eq!(
            result,
            b"{\"a\":0.30000000000000004,\"b\":3.141592653589793238462643383279,\"c\":123456789012345678901234567890}"
        );
    }

    #[test]
    fn negative_zero_is_rejected_so_the_sign_survives() {
        assert!(preprocess_json_from_bytes(b"[-0]").is_err());
        assert!(preprocess_json_from_bytes(b"{\"a\": -0}").is_err());
    }

    #[test]
    fn rewritten_exponents_are_rejected() {
        assert!(preprocess_json_from_bytes(b"[1E5]").is_err());
        assert!(preprocess_json_from_bytes(b"[1e5]").is_err());
        assert!(preprocess_json_from_bytes(b"[-3e2]").is_err());
        assert!(preprocess_json_from_bytes(b"[2.5E-3]").is_err());
    }

    #[test]
    fn number_forms_kept_verbatim_by_serde_json_are_accepted() {
        let result = preprocess_json_from_bytes(
            b"[ -0.0, 1.50, 4.9e-325, 1e+5, 0.0, -12, 123456789012345678901234567890 ]",
        )
        .unwrap();
        assert_eq!(
            result,
            b"[-0.0,1.50,4.9e-325,1e+5,0.0,-12,123456789012345678901234567890]"
        );
    }

    #[test]
    fn number_like_text_in_strings_is_not_checked() {
        let result = preprocess_json_from_bytes(b"{\"k-0\": \"1E5 \\\" -0\", \"n\": 1}").unwrap();
        assert_eq!(result, b"{\"k-0\":\"1E5 \\\" -0\",\"n\":1}");
    }

    #[test]
    fn invalid_json_errors() {
        assert!(preprocess_json_from_bytes(b"not json {{{").is_err());
        assert!(preprocess_json_from_bytes(b"").is_err());
    }

    #[test]
    fn duplicate_keys_error() {
        // serde_json's `Value` keeps only the last duplicate, so minifying would
        // silently drop data. Preprocessing must refuse so the caller stores the
        // file verbatim (RAW group).
        assert!(preprocess_json_from_bytes(b"{\"a\":1,\"a\":2}").is_err());
    }

    #[test]
    fn nested_duplicate_keys_error() {
        assert!(preprocess_json_from_bytes(b"{\"x\":[{\"k\":1,\"k\":2}]}").is_err());
        assert!(preprocess_json_from_bytes(b"{\"x\":{\"y\":{\"k\":true,\"k\":false}}}").is_err());
    }

    #[test]
    fn duplicate_keys_via_escapes_error() {
        // "a" and "\u0061" are the same key once unescaped.
        assert!(preprocess_json_from_bytes(b"{\"a\":1,\"\\u0061\":2}").is_err());
    }

    #[test]
    fn same_key_in_different_objects_is_fine() {
        // Repeating a key across *different* objects is not a duplicate.
        let result = preprocess_json_from_bytes(
            b"{\"a\": {\"k\": 1}, \"b\": {\"k\": 2}, \"c\": [{\"k\": 3}, {\"k\": 4}]}",
        )
        .unwrap();
        assert_eq!(
            result,
            b"{\"a\":{\"k\":1},\"b\":{\"k\":2},\"c\":[{\"k\":3},{\"k\":4}]}"
        );
    }

    #[test]
    fn keys_differing_only_in_case_are_fine() {
        let result = preprocess_json_from_bytes(b"{\"a\": 1, \"A\": 2}").unwrap();
        assert_eq!(result, b"{\"a\":1,\"A\":2}");
    }

    #[test]
    fn reconstruct_writes_bytes_verbatim() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("data.json");
        let data = b"{\"key\":\"value\"}";
        reconstruct_json(data, &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), data);
    }
}
