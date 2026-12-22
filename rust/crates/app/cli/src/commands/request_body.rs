//! Writes the entries of a typed request body. A serde rename takes only a string literal, so a body that writes a key a
//! server constant names writes it through `SerializeMap` with that constant; this helper leaves out an optional field
//! that the caller did not set.

use serde::Serialize;
use serde::ser::SerializeMap;

/// Writes `key` with the field's value, or nothing when the field is `None`.
pub fn entry_if_some<M: SerializeMap, T: Serialize>(
  map: &mut M,
  key: &str,
  value: &Option<T>,
) -> Result<(), M::Error> {
  match value {
    Some(value) => map.serialize_entry(key, value),
    None => Ok(()),
  }
}
