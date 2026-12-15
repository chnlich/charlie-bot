//! The whole raw log of a Claude Code run: its rotated parts, `agent.raw.ndjson.N`, oldest first, then the live file. A
//! split needs every event of the run, so the sums of a rotated run match its result. Each part is read as the store keeps
//! it, plain or compressed.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_store::run_logs::{self, RunLogKind};
use serde_json::Value;

use crate::ndjson;

/// The rotated parts of the raw log at `raw`, `.1` first. Rotation numbers its parts from 1 with no gap, so the scan stops
/// at the first number with no part, plain or compressed.
fn rotated_parts(raw: &Path) -> Vec<PathBuf> {
  let mut parts = Vec::new();
  for index in 1.. {
    let part = raw.with_file_name(RunLogKind::RawRotated(index).file_name());
    if run_logs::resolve(&part).is_none() {
      break;
    }
    parts.push(part);
  }
  parts
}

/// The objects of the whole raw log at `raw`, given its `live` objects: the rotated parts' first, in the order the run
/// wrote them. A run that never rotated borrows `live` as it is.
pub(crate) fn whole_run<'a, M: AsRef<[u8]>>(
  raw: &Path,
  live: &'a [Value],
  markers: &[M],
) -> anyhow::Result<Cow<'a, [Value]>> {
  let parts = rotated_parts(raw);
  if parts.is_empty() {
    return Ok(Cow::Borrowed(live));
  }
  let mut objects = Vec::new();
  for part in parts {
    objects.extend(
      ndjson::parse_marker_lines(&part, markers)
        .with_context(|| format!("reading {}", part.display()))?,
    );
  }
  objects.extend_from_slice(live);
  Ok(Cow::Owned(objects))
}
