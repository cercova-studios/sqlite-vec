//! Check decoded names before a map can replace an earlier value.
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::{collections::HashSet, fmt};

struct Checked;

impl<'de> Deserialize<'de> for Checked {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Checked)
    }
}

impl<'de> Visitor<'de> for Checked {
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value with unique object keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(de::Error::custom("duplicate object key"));
            }
            map.next_value::<Checked>()?;
        }
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Checked>()?.is_some() {}
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
}

/// Validate a raw JSON request before decoding it into a transport-specific type.
pub fn validate_request_json(bytes: &[u8]) -> serde_json::Result<()> {
    serde_json::from_slice::<Checked>(bytes).map(|_| ())
}

/// Check decoded keys before deserializing into maps that overwrite duplicates.
pub fn strict_json<T: serde::de::DeserializeOwned>(raw: &str) -> serde_json::Result<T> {
    validate_request_json(raw.as_bytes())?;
    serde_json::from_str(raw)
}

#[cfg(test)]
mod tests {
    use super::validate_request_json;

    #[test]
    fn keys_are_local_to_each_object() {
        assert!(
            validate_request_json(br#"[{"id":1,"x":false},{"id":null,"x":[-1,2.5,"id"]}]"#).is_ok()
        );
        assert!(validate_request_json(br#"[{"id":1,"\u0069d":2}]"#).is_err());
    }
}
