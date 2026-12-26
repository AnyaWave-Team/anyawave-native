//! JSON answers of which only a few fields are read. A search result of SoundCloud is 300 KB with 60 fields per track;
//! building all of it in memory costs more CPU time than everything else that is done with it.
use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

/// Like `serde_json::from_str`, but objects keep only the fields named in `keys`, at every depth.
pub fn parse(text: &str, keys: &[&str]) -> Result<Value, String> {
    let mut d = serde_json::Deserializer::from_str(text);
    let v = Keep(keys).deserialize(&mut d).map_err(|e| format!("json: {e}"))?;
    d.end().map_err(|e| format!("json: {e}"))?;
    Ok(v)
}

#[derive(Clone, Copy)]
struct Keep<'a>(&'a [&'a str]);

impl<'de> DeserializeSeed<'de> for Keep<'_> {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> { d.deserialize_any(self) }
}

impl<'de> Visitor<'de> for Keep<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("JSON") }
    fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> { Ok(v.into()) }
    fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_str<E: Error>(self, v: &str) -> Result<Value, E> { Ok(v.into()) }
    fn visit_unit<E: Error>(self) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = a.next_element_seed(self)? { out.push(v); }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(k) = a.next_key::<std::borrow::Cow<str>>()? {
            if self.0.contains(&k.as_ref()) { out.insert(k.into_owned(), a.next_value_seed(self)?); } else { a.next_value::<IgnoredAny>()?; }
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_named_fields_are_kept() {
        let v = parse(r#" {"a": [{"id": 1, "x": {"id": 2}, "t\u0069tle": "\u00e9\n", "n": null}, -5, 1.5, true], "id": {"y": 1, "title": ""}, "z": [[]]} "#, &["a", "id", "title", "n"]).unwrap();
        assert_eq!(v, serde_json::json!({"a": [{"id": 1, "title": "\u{e9}\n", "n": null}, -5, 1.5, true], "id": {"title": ""}}));
        for bad in ["", "{", "[1,]", "{} x", r#"{"skipped": [1, }"#] { assert!(parse(bad, &["id"]).is_err(), "{bad}"); }
    }
}
