//! Random bytes written as lowercase hex, for the ids and boundaries that must not repeat.

use std::fmt::Write;
use std::io;

/// `count` random bytes from the operating system, as `2 * count` lowercase hex digits.
pub fn random_hex(count: usize) -> io::Result<String> {
  let mut bytes = vec![0u8; count];
  getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
  let mut hex = String::with_capacity(count * 2);
  for byte in bytes {
    write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
  }
  Ok(hex)
}
