//! The checkpoint rewrite that the refresh sweep leaves once a session's appended tail reaches [`REFRESH_TAIL_BYTES`].
//!
//! A resumed scan folds the bytes past a checkpoint's offset. The sweep then rewrites the checkpoint over the longer
//! prefix, so a later boot folds only the bytes appended since. The rewrite keeps the checkpoint's event lines and
//! table bytes as they are, appends the tail's lines, and merges the tail's table entries into the sorted table. It
//! reads the checkpoint's bytes and the tail, never the covered log. The file it writes is the file a full scan writes
//! over the same history.

use std::collections::HashSet;

use crate::StoreResult;
use crate::compact::CompactValue;
use crate::event_types::SharedChatEvent;
use crate::fact_checkpoint::{CheckpointFile, encode_event, facts_to_value, header_text};
use crate::log_prefix::ArchiveMark;
use crate::run_facts::RunFacts;
use crate::task_tree_state::{LivePromptChanges, NodeFacts, PrefixIndex, event_id_hash};

/// The appended tail, in bytes, at which the refresh sweep rewrites a checkpoint over the longer prefix.
pub(crate) const REFRESH_TAIL_BYTES: u64 = 8 << 20;

/// One resumed scan's fold over the checkpoint's prefix and the tail past its offset.
pub(crate) struct Extension<'a> {
  /// The checkpoint's event lines and table, which the rewrite keeps.
  pub(crate) prefix: &'a PrefixIndex,
  /// The archived extent and archive files the checkpoint folded, which the rewrite keeps as they are.
  pub(crate) archived: usize,
  pub(crate) archive_marks: &'a [ArchiveMark],
  /// The live events the checkpoint covered before this tail.
  pub(crate) covered: usize,
  /// The live-log prefix the rewrite covers, through the end of the tail.
  pub(crate) file: &'a [u8],
  pub(crate) facts: &'a NodeFacts,
  pub(crate) runs: &'a RunFacts,
  pub(crate) prompt_changes: &'a LivePromptChanges,
  /// The events of the tail, in log order.
  pub(crate) tail: &'a [SharedChatEvent],
}

impl CheckpointFile {
  /// The checkpoint over `ext.file`: the checkpoint's index extended by the tail's lines and table entries. An error when
  /// the fold has no task facts, which a checkpoint cannot store.
  pub(crate) fn extend(ext: Extension<'_>) -> StoreResult<Self> {
    let task = ext.facts.task()?;
    let mut lines = ext.prefix.bytes[ext.prefix.lines_start..ext.prefix.lines_end].to_vec();
    let mut fresh: Vec<(u64, u32)> = Vec::new();
    let mut tail_ids: HashSet<&str> = HashSet::new();
    for event in ext.tail {
      // A full write takes each line's offset in the whole index section, so the offset counts the kept lines too.
      let offset =
        u32::try_from(lines.len()).expect("one session's index section fits in four gigabytes");
      if let Some(id) = event.get("id").and_then(CompactValue::as_str)
        && !ext.prefix.contains_id(id)
        && tail_ids.insert(id)
      {
        fresh.push((event_id_hash(id), offset));
      }
      let mut text = String::new();
      encode_event(event, &mut text);
      lines.extend_from_slice(text.as_bytes());
      lines.push(b'\n');
    }
    fresh.sort_unstable();
    let mut table = Vec::with_capacity(ext.prefix.events + fresh.len());
    let mut old = ext.prefix.table_entries().peekable();
    for entry in fresh {
      while let Some(old_entry) = old.next_if(|old_entry| *old_entry < entry) {
        table.push(old_entry);
      }
      table.push(entry);
    }
    table.extend(old);
    let covered = ext.covered + ext.tail.len();
    Ok(Self {
      header: header_text(
        ext.archived,
        covered,
        ext.file,
        ext.archive_marks,
        lines.len(),
        table.len(),
      ),
      facts: facts_to_value(task, ext.runs, ext.prompt_changes),
      table,
      lines,
    })
  }
}
