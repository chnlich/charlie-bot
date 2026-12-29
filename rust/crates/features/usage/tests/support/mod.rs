//! Helpers that the usage golden tests share.

pub fn decode_hex(value: &str) -> Vec<u8> {
  value
    .as_bytes()
    .as_chunks::<2>()
    .0
    .iter()
    .map(|pair| {
      let high = charliebot_core::str_methods::hex_value(char::from(pair[0])).unwrap();
      let low = charliebot_core::str_methods::hex_value(char::from(pair[1])).unwrap();
      (high << 4) | low
    })
    .collect()
}
