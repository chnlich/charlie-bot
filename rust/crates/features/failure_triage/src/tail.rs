//! The end of a run's stderr log. A scan reads only the tail: the failure's lines are at the end, and the record's
//! `error` is cut from the same tail, so its first line can hold only the end of a progress line.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};

/// The bytes read from the end of a run's stderr log, matching the failure inventory's tail.
pub(crate) const STDERR_TAIL_BYTES: u64 = 8_000;

/// The last `max_bytes` of a file as text. A missing file reads as empty.
pub(crate) fn read_tail(path: &Path, max_bytes: u64) -> Result<String> {
  let mut file = match File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
    Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
  };
  let length = file.metadata().with_context(|| format!("stating {}", path.display()))?.len();
  file
    .seek(SeekFrom::Start(length.saturating_sub(max_bytes)))
    .with_context(|| format!("seeking {}", path.display()))?;
  let mut bytes = Vec::new();
  file.read_to_end(&mut bytes).with_context(|| format!("reading {}", path.display()))?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}
