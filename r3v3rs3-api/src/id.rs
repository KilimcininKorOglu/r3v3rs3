use crate::error::Error;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use utoipa::ToSchema;

#[derive(
    Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ToSchema, schemars::JsonSchema,
)]
#[schema(value_type = String)]
#[schemars(with = "String")]
pub struct ShortId([u8; 8]);

impl ShortId {
    /// A random id of seven bytes, so two new resources or connections never share one.
    pub fn new() -> Self {
        Self::from(rand::random::<[u8; 7]>())
    }
}

impl From<[u8; 7]> for ShortId {
    fn from(id: [u8; 7]) -> Self {
        let mut bytes = [0; 8];
        bytes[1..].copy_from_slice(&id);
        Self(bytes)
    }
}

impl fmt::Debug for ShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShortId({})", self)
    }
}

impl fmt::Display for ShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0[0] == 0 {
            f.pad(&hex::encode(&self.0[1..]))
        } else {
            let len = self.0.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            f.pad(&String::from_utf8_lossy(&self.0[..len]))
        }
    }
}

fn is_valid_short_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl FromStr for ShortId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut id = [0; 8];
        if hex::decode_to_slice(s, &mut id[1..]).is_ok() {
            return Ok(ShortId(id));
        }
        let str = s.to_ascii_lowercase();
        if !is_valid_short_id(&str) {
            return Err(Error::InvalidShortId { id: s.to_string() });
        }
        let bytes = str.as_bytes();
        let len = bytes.len().min(id.len());
        id[..len].copy_from_slice(&bytes[..len]);
        Ok(ShortId(id))
    }
}

impl Serialize for ShortId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ShortId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        ShortId::from_str(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// A new id names a new resource, so two new ids never name the same one.
    #[test]
    fn each_new_id_is_different() {
        let ids: std::collections::HashSet<ShortId> = (0..1000).map(|_| ShortId::new()).collect();
        assert_eq!(ids.len(), 1000);
    }

    /// An id travels as JSON text, so the OpenAPI schema of the clients must name a string.
    #[test]
    fn the_schema_of_an_id_is_a_string() {
        use utoipa::PartialSchema;
        assert!(serde_json::to_value(ShortId::new()).unwrap().is_string());
        let schema = serde_json::to_value(ShortId::schema()).unwrap();
        assert_eq!(schema["type"], "string", "{schema}");
    }

    #[test]
    fn parse_hex() {
        let id = ShortId::from_str("f9cf7e3faa1aca").unwrap();
        assert_eq!(id.to_string(), "f9cf7e3faa1aca");
    }

    /// `std::fmt` fills a value to the width of the format string. The tables of the command line
    /// client depend on it.
    #[test]
    fn an_id_fills_the_width_of_its_column() {
        let id = ShortId::from_str("djs-vjd").unwrap();
        assert_eq!(format!("{id:<10}|{id:>10}|"), "djs-vjd   |   djs-vjd|");
        let hex = ShortId::from_str("f9cf7e3faa1aca").unwrap();
        assert_eq!(format!("{hex:<16}|"), "f9cf7e3faa1aca  |");
    }

    #[test]
    fn parse_hyphen_id() {
        let id = ShortId::from_str("djs-vjd").unwrap();
        assert_eq!(id.to_string(), "djs-vjd");
    }

    #[test]
    fn reject_characters_outside_alphanumeric_and_hyphen() {
        assert!(ShortId::from_str("/abc-def").is_err());
        assert!(ShortId::from_str("abc/def").is_err());
        assert!(ShortId::from_str("abc.def").is_err());
        assert!(ShortId::from_str("abc?def").is_err());
        assert!(ShortId::from_str("").is_err());
        assert!(ShortId::from_str("toolongid").is_err());
    }
}
