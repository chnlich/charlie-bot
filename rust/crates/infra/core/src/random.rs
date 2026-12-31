//! Random bytes from the operating system. Code that needs raw random bytes draws them here, not from the system or a
//! random crate directly.

use std::fmt::Write;
use std::io;

/// Fill `bytes` with random bytes from the operating system.
pub fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
  getrandom::fill(bytes).map_err(|error| io::Error::other(error.to_string()))
}

/// `count` random bytes written as `2 * count` lowercase hex digits.
pub fn random_hex(count: usize) -> io::Result<String> {
  let mut bytes = vec![0u8; count];
  fill_random(&mut bytes)?;
  let mut hex = String::with_capacity(count * 2);
  for byte in bytes {
    write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
  }
  Ok(hex)
}
