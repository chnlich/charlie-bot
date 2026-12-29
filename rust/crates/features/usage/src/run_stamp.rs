//! Capture and sweep key a run by its plain path even after compaction.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use charliebot_services::usage::file_signature;
use charliebot_store::run_logs::compressed_path;

const RULE: &str = "p3:";

pub(crate) struct RunStamp {
  pub stat: String,
  compressed: bool,
}

impl RunStamp {
  pub fn read(path: &Path) -> io::Result<Option<Self>> {
    Self::read_counted(path, &AtomicU64::new(0))
  }

  /// [`Self::read`] that adds each stat call it makes to `stat_calls`.
  pub fn read_counted(path: &Path, stat_calls: &AtomicU64) -> io::Result<Option<Self>> {
    let stat = |path: &Path| {
      stat_calls.fetch_add(1, Ordering::Relaxed);
      fs::metadata(path)
    };
    match stat(path) {
      Ok(metadata) => return Ok(Some(Self { stat: file_signature(&metadata), compressed: false })),
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(error),
    }
    match stat(&compressed_path(path)) {
      Ok(metadata) => Ok(Some(Self { stat: file_signature(&metadata), compressed: true })),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
      Err(error) => Err(error),
    }
  }

  pub fn signature(&self) -> String {
    let storage = if self.compressed { "zst:" } else { "" };
    format!("{RULE}{storage}{}", self.stat)
  }

  pub fn matches_old_format(&self, prior: &str) -> bool {
    prior.strip_prefix(RULE) == Some(&self.stat)
  }
}

// Compaction verifies the archive before unlinking the plain log. Only then is the
// archive authoritative and immutable. Plain logs still need a check for compaction.
pub(crate) fn archived(signature: &str) -> bool {
  signature.strip_prefix(RULE).is_some_and(|rest| rest.starts_with("zst:"))
}
