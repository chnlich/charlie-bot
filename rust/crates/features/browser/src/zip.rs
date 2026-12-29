//! A zip file with stored (uncompressed) entries, which every system unpacks.

use flate2::Crc;

/// 1980-01-01, the first date the format holds.
const DATE: u16 = 0x21;

pub(crate) fn stored(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
  let mut out = Vec::new();
  let mut directory = Vec::new();
  for (name, data) in files {
    let offset = out.len() as u32;
    let mut crc = Crc::new();
    crc.update(data);
    // Version 20, no flags, stored, time 0: the fields that the local header and the directory share.
    let mut shared = Vec::new();
    for field in [20u16, 0, 0, 0, DATE] {
      shared.extend(field.to_le_bytes());
    }
    for field in [crc.sum(), data.len() as u32, data.len() as u32] {
      shared.extend(field.to_le_bytes());
    }
    shared.extend((name.len() as u16).to_le_bytes());
    shared.extend(0u16.to_le_bytes());
    out.extend(0x0403_4b50u32.to_le_bytes());
    out.extend(&shared);
    out.extend(name.as_bytes());
    out.extend(data);
    directory.extend(0x0201_4b50u32.to_le_bytes());
    directory.extend(20u16.to_le_bytes());
    directory.extend(&shared);
    // No comment, disk 0, no attributes.
    directory.extend([0u8; 10]);
    directory.extend(offset.to_le_bytes());
    directory.extend(name.as_bytes());
  }
  let start = out.len() as u32;
  out.extend(&directory);
  out.extend(0x0605_4b50u32.to_le_bytes());
  out.extend([0u8; 4]);
  let count = files.len() as u16;
  out.extend(count.to_le_bytes());
  out.extend(count.to_le_bytes());
  out.extend((directory.len() as u32).to_le_bytes());
  out.extend(start.to_le_bytes());
  out.extend(0u16.to_le_bytes());
  out
}
