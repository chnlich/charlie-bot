//! The approved demo that a web change's body names on its `Demo:` line, and that its review reads.

use std::path::Path;

/// The approved demo's file name: a web change's body names it on its `Demo:` line, and the demo sits at the top level.
pub const DEMO_FILE: &str = "demo.png";

/// Writes the approved demo into `dir`, where a web change's body names it.
pub fn write_demo(dir: &Path) {
  write_png(&dir.join(DEMO_FILE), 10, 10);
}

/// Writes a PNG whose IHDR chunk carries `width` and `height`, as a round's capture writes one.
pub fn write_png(path: &Path, width: u32, height: u32) {
  let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  bytes.extend_from_slice(&13u32.to_be_bytes());
  bytes.extend_from_slice(b"IHDR");
  bytes.extend_from_slice(&width.to_be_bytes());
  bytes.extend_from_slice(&height.to_be_bytes());
  std::fs::write(path, bytes).unwrap();
}
