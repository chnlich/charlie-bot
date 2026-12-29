//! The live log's physical-line reads: range windows, checkpointed seeks, the tail window, and the line index
//! and count that number them.
//!
//! Every reader here splits the log on `\n` only and numbers lines by their place in the file, so a line's index
//! is the same whichever window read it. Blank and malformed lines keep their index and parse to nothing.

use std::fs::{self, File, Metadata};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use memchr::memchr_iter;

use crate::event_state::{
  LINE_INDEX_STRIDE, LIVE_RANGE_WALK_BYTE_BUDGET, LineIndex, LiveRangeMemo, ParsedLiveLine,
  SharedLiveLines, TAIL_WINDOW_SIZE, TailLineWalk,
};
use crate::event_types::ChatEvent;
use crate::lock::lock;
use crate::log_anchor::{Anchor, read_up_to};
use crate::ndjson;
use crate::read_memos::{StampedSignature, file_signature, stamped_file_signature};
use crate::{Store, StoreResult};

impl Store {
  /// Read the live log as parsed events with one slot per physical line. The range memo holds four
  /// path-keyed entries, extends an append on the same inode, walks backward in 512 KiB windows, and
  /// falls back to a 32 MiB bound. Lines split on `\n` only, the same split every other live-line
  /// reader uses, so a line's index is its place in the file whatever window read it. A read failure
  /// logs and answers an empty page.
  pub(crate) fn live_range_lines(
    &self,
    session_id: &str,
    rel_start: usize,
  ) -> StoreResult<(SharedLiveLines, usize)> {
    let path = self.chat_events_path(session_id);
    let (metadata, stamp) = match stamped_file_signature(&path) {
      Ok(Some(stat)) => stat,
      Ok(None) => return Ok((Arc::new(Vec::new()), rel_start)),
      Err(error) => {
        tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
        return Ok((Arc::new(Vec::new()), rel_start));
      }
    };
    let signature = stamp.signature;
    let size = metadata.len() as usize;
    let inode = metadata.ino();
    let cached = lock(&self.event_read_caches, "event read cache mutex").live_ranges.get(&path);
    if let Some(mut entry) = cached {
      if (entry.mtime_ns != signature.mtime_ns || entry.size != signature.size)
        && entry.inode == inode
        && size >= entry.covered_byte_end
        && entry.ends_on_boundary
      {
        match read_live_range_suffix(&path, entry.covered_byte_end, size) {
          Ok(bytes) => {
            let suffix = parse_live_lines(&bytes);
            #[cfg(test)]
            {
              let mut caches = lock(&self.event_read_caches, "event read cache mutex");
              caches.live_range_bytes_read += bytes.len();
              caches.live_range_lines_parsed += suffix.len();
            }
            let mut lines = entry.lines.as_ref().clone();
            lines.extend(suffix);
            entry.lines = Arc::new(lines);
            entry.mtime_ns = signature.mtime_ns;
            entry.size = signature.size;
            entry.covered_byte_end += bytes.len();
            entry.ends_on_boundary = bytes.is_empty() || bytes.ends_with(b"\n");
            lock(&self.event_read_caches, "event read cache mutex").store_live_range(
              path.clone(),
              stamp.observed_ns,
              entry.clone(),
            );
          }
          Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
            return Ok((Arc::new(Vec::new()), rel_start));
          }
        }
      }
      if entry.mtime_ns == signature.mtime_ns && entry.size == signature.size {
        if rel_start >= entry.first_line_index {
          return Ok((Arc::clone(&entry.lines), entry.first_line_index));
        }
        if rel_start > 0 {
          let count = entry.first_line_index - rel_start;
          if let Some(walk) = walk_tail_line_texts(&path, entry.covered_byte_start, count)? {
            let prefix = parse_text_lines(&path, walk.lines)?;
            #[cfg(test)]
            {
              let mut caches = lock(&self.event_read_caches, "event read cache mutex");
              caches.live_range_bytes_read += walk.bytes_read;
              caches.live_range_lines_parsed += prefix.len();
            }
            #[cfg(not(test))]
            let _ = walk.bytes_read;
            let mut lines = prefix;
            lines.extend(entry.lines.iter().cloned());
            let covered = LiveRangeMemo {
              mtime_ns: entry.mtime_ns,
              size: entry.size,
              inode: entry.inode,
              lines: Arc::new(lines),
              covered_byte_end: entry.covered_byte_end,
              ends_on_boundary: entry.ends_on_boundary,
              first_line_index: rel_start,
              covered_byte_start: walk.byte_start,
            };
            let result = Arc::clone(&covered.lines);
            lock(&self.event_read_caches, "event read cache mutex").store_live_range(
              path.clone(),
              stamp.observed_ns,
              covered,
            );
            return Ok((result, rel_start));
          }
        }
      }
    }

    if rel_start > 0 {
      let total = self.count_chat_event_lines(&path, stamp)?;
      let after = file_signature(&path)?;
      if after.is_some_and(|(_, after_signature)| after_signature == signature) {
        let count = total.saturating_sub(rel_start);
        if let Some(walk) = walk_tail_line_texts(&path, size, count)? {
          let lines = Arc::new(parse_text_lines(&path, walk.lines)?);
          #[cfg(test)]
          {
            let mut caches = lock(&self.event_read_caches, "event read cache mutex");
            caches.live_range_bytes_read += walk.bytes_read;
            caches.live_range_lines_parsed += lines.len();
          }
          #[cfg(not(test))]
          let _ = walk.bytes_read;
          let entry = LiveRangeMemo {
            mtime_ns: signature.mtime_ns,
            size: signature.size,
            inode,
            lines: lines.clone(),
            covered_byte_end: size,
            ends_on_boundary: walk.ends_on_boundary,
            first_line_index: rel_start,
            covered_byte_start: walk.byte_start,
          };
          lock(&self.event_read_caches, "event read cache mutex").store_live_range(
            path,
            stamp.observed_ns,
            entry,
          );
          return Ok((lines, rel_start));
        }
      }
    }

    charliebot_core::read_tally::note(&path);
    let bytes = match fs::read(&path) {
      Ok(bytes) => bytes,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Ok((Arc::new(Vec::new()), rel_start));
      }
      Err(error) => {
        tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
        return Ok((Arc::new(Vec::new()), rel_start));
      }
    };
    let lines = Arc::new(parse_live_lines(&bytes));
    #[cfg(test)]
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      caches.live_range_bytes_read += bytes.len();
      caches.live_range_lines_parsed += lines.len();
    }
    let ends_on_boundary = bytes.is_empty() || bytes.ends_with(b"\n");
    let entry = LiveRangeMemo {
      mtime_ns: signature.mtime_ns,
      size: signature.size,
      inode,
      lines: Arc::clone(&lines),
      covered_byte_end: bytes.len(),
      ends_on_boundary,
      first_line_index: 0,
      covered_byte_start: 0,
    };
    lock(&self.event_read_caches, "event read cache mutex").store_live_range(
      path,
      stamp.observed_ns,
      entry,
    );
    Ok((lines, 0))
  }

  /// The live log's physical lines `[first_line, end)` as parsed events, one slot per line, split on `\n` only — the
  /// domain `ndjson.parse_ndjson_range` numbers on the unarchived cold path.
  ///
  /// The read starts at the line index's nearest checkpoint at or before `first_line`. So a page far inside a long log
  /// costs the lines from that checkpoint, not the log's head. On the mock home's 144 MB log, a page 50,000 lines in
  /// reads at most one stride of lines before the page, instead of the 50,000 before it. The lines between that
  /// checkpoint and the page are read past without parsing, because the caller discards them. A line's index matches
  /// the whole-file read's, because the split is the same `\n` one. A final line without a terminator is still a line.
  /// The returned pair carries the index of the first line returned.
  pub(crate) fn live_lines_from_checkpoint(
    &self,
    session_id: &str,
    first_line: usize,
    end: usize,
  ) -> StoreResult<(SharedLiveLines, usize, usize)> {
    let path = self.chat_events_path(session_id);
    let Some((_, stamp)) = stamped_file_signature(&path)? else {
      return Ok((Arc::new(Vec::new()), first_line, 0));
    };
    let index = self.live_line_index(&path, stamp)?;
    let (checkpoint_line, checkpoint_byte) = index.checkpoint_at(first_line);
    charliebot_core::read_tally::note(&path);
    let file = match File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Ok((Arc::new(Vec::new()), checkpoint_line, 0));
      }
      Err(error) => return Err(crate::path_error(&path, error)),
    };
    let mut reader = BufReader::new(file);
    reader
      .seek(SeekFrom::Start(checkpoint_byte))
      .map_err(|error| crate::path_error(&path, error))?;
    let mut lines = Vec::with_capacity(end.saturating_sub(first_line).min(1024));
    let mut line = Vec::new();
    let mut bytes_read = 0;
    let mut line_index = checkpoint_line;
    while line_index < end {
      line.clear();
      let read = BufRead::read_until(&mut reader, b'\n', &mut line)
        .map_err(|error| crate::path_error(&path, error))?;
      if read == 0 {
        break;
      }
      bytes_read += read;
      if line_index < first_line {
        // The page's own first line has not arrived yet, and this line is before it: the caller discards it.
        line_index += 1;
        continue;
      }
      if line.last() == Some(&b'\n') {
        line.pop();
      }
      lines.push(ndjson::parse_line_compact(&line).map(Arc::new));
      line_index += 1;
    }
    #[cfg(test)]
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      caches.live_range_bytes_read += bytes_read;
      caches.live_range_lines_parsed += lines.len();
    }
    #[cfg(not(test))]
    let _ = bytes_read;
    Ok((Arc::new(lines), first_line, bytes_read))
  }

  /// The log's line index, through the count memo that every line count already reads.
  fn live_line_index(&self, path: &Path, stamp: StampedSignature) -> StoreResult<LineIndex> {
    self.line_index(path, stamp)
  }

  /// The live log's physical lines from `first_line` to its end, parsed with one slot per line, or `None` when the tail
  /// window does not hold them.
  ///
  /// The page a reader opens first is the one that ends at the log's end. Reading the tail therefore answers it without
  /// the whole log. On the 144 MB mock-home log, that parse is 386 ms of the request, and the tail window is 512 KiB.
  /// The `\n` split keeps the blank lines the whole-file read keeps, so a line's index is the same either way. A page
  /// the line index places before the window's first byte cannot be held by it. That case returns without the read.
  ///
  /// The count names how many lines the tail holds, so an append between the count and the read would shift which lines
  /// the window returns. The signature the count was taken under is checked again after the read. A log that moved
  /// falls back to [`Self::live_lines_from_checkpoint`], whose byte names the line the read starts at.
  pub(crate) fn live_tail_lines_newline_split(
    &self,
    session_id: &str,
    first_line: usize,
  ) -> StoreResult<Option<(Vec<ParsedLiveLine>, usize)>> {
    let path = self.chat_events_path(session_id);
    let Some((metadata, stamp)) = stamped_file_signature(&path)? else { return Ok(None) };
    let index = self.line_index(&path, stamp)?;
    // The window starts inside a line, and the read drops that line. The window therefore holds the page only when the
    // page's first line starts after the window does. A checkpoint of a later line starts after that line does. So one
    // at or before the window start proves the page is outside it, without the 512 KiB read.
    let window_start = metadata.len().saturating_sub(TAIL_WINDOW_SIZE as u64);
    if let Some((_, byte)) = index.checkpoint_after(first_line)
      && byte <= window_start
    {
      return Ok(None);
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").tail_window_reads += 1;
    }
    let total = index.count;
    let Some((lines, bytes_read)) =
      read_ndjson_tail_physical_lines(&path, metadata.len(), total.saturating_sub(first_line))?
    else {
      return Ok(None);
    };
    let unchanged = file_signature(&path)?.is_some_and(|(_, after)| after == stamp.signature);
    if !unchanged {
      return Ok(None);
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").live_range_bytes_read += bytes_read;
    }
    #[cfg(not(test))]
    let _ = bytes_read;
    Ok(Some((
      lines.into_iter().map(|line| ndjson::parse_line_compact(&line).map(Arc::new)).collect(),
      bytes_read,
    )))
  }

  /// Return the total event-index extent: the archive offset plus the live log's physical line count.
  ///
  /// The count is the index space every range read numbers in, so it counts lines, not parsed events:
  /// a blank or malformed line takes an index and parses to nothing. A warm cache answers with the extent it
  /// stamped at build and advanced on each append; every append holds the cache lock, so the field is current.
  pub fn get_chat_event_count_sync(&self, session_id: &str) -> StoreResult<usize> {
    let cache_entry = self.events_cache_entry(session_id);
    if let Some(cached) = lock(&cache_entry, "session event cache mutex").as_ref() {
      return Ok(cached.next_event_index);
    }
    let offset = self.read_archive_offset(session_id)?;
    let path = self.chat_events_path(session_id);
    let Some((_, stamp)) = stamped_file_signature(&path)? else { return Ok(offset) };
    Ok(offset + self.count_chat_event_lines(&path, stamp)?)
  }

  /// Count physical lines through the 64-entry `(mtime_ns, size)` count memo.
  pub(crate) fn count_chat_event_lines(
    &self,
    path: &Path,
    stamp: StampedSignature,
  ) -> StoreResult<usize> {
    Ok(self.line_index(path, stamp)?.count)
  }

  /// The log's line count and checkpoints, through the 64-entry `(mtime_ns, size)` count memo.
  ///
  /// A page's first open of a session counts the session's whole log. The mock home's largest log is 144 MB, and that
  /// read costs 30 ms of the open, single-threaded. A log over [`PARALLEL_COUNT_MIN_BYTES`] is counted in contiguous
  /// ranges at once, one range per core up to [`MAX_COUNT_CORES`]. Ranges can be counted independently because the
  /// count is one sum of newline bytes, and a range boundary never changes it. The scan that counts the newlines also
  /// records where every [`LINE_INDEX_STRIDE`]-th line starts. So a page far inside the log seeks there instead of
  /// reading the head.
  fn line_index(&self, path: &Path, stamp: StampedSignature) -> StoreResult<LineIndex> {
    if let Some(index) = lock(&self.event_read_caches, "event read cache mutex")
      .count
      .fresh(&path.to_path_buf(), stamp.signature)
    {
      return Ok(index);
    }
    charliebot_core::read_tally::note(path);
    let file = match File::open(path) {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Ok(LineIndex { count: 0, checkpoints: vec![(0, 0)] });
      }
      Err(error) => return Err(crate::path_error(path, error)),
    };
    self.line_index_for_file(path, stamp, file)
  }

  pub(crate) fn line_index_for_file(
    &self,
    path: &Path,
    stamp: StampedSignature,
    file: File,
  ) -> StoreResult<LineIndex> {
    let size = stamp.signature.size;
    let metadata = file.metadata().map_err(|error| crate::path_error(path, error))?;
    let base =
      lock(&self.event_read_caches, "event read cache mutex").count_bases.get(&path.to_path_buf());
    if let Some((mut index, anchor)) = base
      && anchor.end <= size
      && anchor.holds(&file, &metadata, path)?
    {
      let bytes_read = count_appended_lines(&file, &mut index, anchor.end, size, path)?;
      self.keep_line_index(path, stamp, &file, &metadata, &index, bytes_read)?;
      return Ok(index);
    }
    let ranges = if size >= PARALLEL_COUNT_MIN_BYTES {
      let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
      let filled = usize::try_from(size / PARALLEL_COUNT_RANGE_BYTES).unwrap_or(usize::MAX);
      cores.min(MAX_COUNT_CORES).min(filled).max(1)
    } else {
      1
    };
    let (index, bytes_read) = count_lines_in_ranges(&file, size, ranges, path)?;
    self.keep_line_index(path, stamp, &file, &metadata, &index, bytes_read)?;
    Ok(index)
  }

  /// Memoize a counted log's index, and keep it as the base of a later count when the log ends on a line boundary.
  fn keep_line_index(
    &self,
    path: &Path,
    stamp: StampedSignature,
    file: &File,
    metadata: &Metadata,
    index: &LineIndex,
    bytes_read: usize,
  ) -> StoreResult<()> {
    let size = stamp.signature.size;
    let base = if last_byte_of(file, size, path)?.is_none_or(|byte| byte == b'\n') {
      Anchor::at(file, metadata, size, path)?
    } else {
      None
    };
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      #[cfg(test)]
      {
        caches.count_bytes_read += bytes_read;
      }
      #[cfg(not(test))]
      let _ = bytes_read;
      caches.count.record_settled(path.to_path_buf(), stamp, index.clone());
      if let Some(anchor) = base {
        caches.count_bases.store(path.to_path_buf(), (index.clone(), anchor));
      }
    }
    Ok(())
  }
}

/// Count into `index` the lines of `file` from `from`, a line boundary, to `len`, and return the bytes read.
fn count_appended_lines(
  file: &File,
  index: &mut LineIndex,
  from: u64,
  len: u64,
  path: &Path,
) -> StoreResult<usize> {
  let mut bytes = vec![0; (len - from) as usize];
  let held = read_up_to(file, &mut bytes, from, path)?;
  bytes.truncate(held);
  let mut start = 0;
  while start < bytes.len() {
    index.record_append(from + start as u64);
    start = memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |at| start + at + 1);
  }
  Ok(bytes.len())
}

/// The smallest log whose line count is split across the host's cores. A smaller log counts faster than the cores it
/// would start.
const PARALLEL_COUNT_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// The fewest bytes one core's range holds, so a log just over the split's size does not start cores it cannot fill.
const PARALLEL_COUNT_RANGE_BYTES: u64 = 2 * 1024 * 1024;

/// The most cores one count uses: past this many the count is bound by memory bandwidth, not by the cores.
pub(crate) const MAX_COUNT_CORES: usize = 8;

/// The bytes one core counts at a time.
const COUNT_CHUNK_BYTES: usize = 256 * 1024;

/// The line index of the `len`-byte `file`, split across `ranges` contiguous ranges, and the bytes read.
///
/// The sum of newline bytes over the ranges is the file's count, because a range boundary never moves a newline. The
/// file's last byte decides whether an unterminated final line adds one. Each range names the byte after every
/// [`LINE_INDEX_STRIDE`]-th newline it reads, counting from its own first newline. The ranges meet at byte boundaries
/// that need not fall on line starts. So the checkpoints of one range can sit up to a stride apart from its
/// neighbour's. Every one of them still starts a line.
pub(crate) fn count_lines_in_ranges(
  file: &File,
  len: u64,
  ranges: usize,
  path: &Path,
) -> StoreResult<(LineIndex, usize)> {
  if ranges < 2 || len == 0 {
    return count_lines_in_one_read(file, len, path);
  }
  let per = len.div_ceil(u64::try_from(ranges).expect("the range count fits u64"));
  let counts = std::thread::scope(|scope| {
    let handles = (0..ranges)
      .map(|index| {
        let start = u64::try_from(index).expect("the range index fits u64") * per;
        let end = (start + per).min(len);
        scope.spawn(move || count_newlines_in_range(file, start, end))
      })
      .collect::<Vec<_>>();
    handles
      .into_iter()
      .map(|handle| handle.join().expect("a count range does not panic"))
      .collect::<Vec<std::io::Result<NewlineScan>>>()
  });
  let mut total = 0usize;
  let mut bytes_read = 0usize;
  let mut checkpoints = vec![(0, 0)];
  for scan in counts {
    let scan = scan.map_err(|error| crate::path_error(path, error))?;
    let numbered_checkpoints = scan.checkpoints.iter().enumerate();
    for (k, byte) in numbered_checkpoints {
      checkpoints.push((total + k * LINE_INDEX_STRIDE + 1, *byte));
    }
    total += scan.count;
    bytes_read += scan.bytes;
  }
  if last_byte_of(file, len, path)?.is_some_and(|byte| byte != b'\n') {
    total += 1;
  }
  Ok((LineIndex { count: total, checkpoints }, bytes_read))
}

/// One range's newlines: how many it read, the bytes it read, and the byte after every [`LINE_INDEX_STRIDE`]-th
/// newline counted from the range's first.
struct NewlineScan {
  count: usize,
  bytes: usize,
  checkpoints: Vec<u64>,
}

/// The newlines in the `start..end` byte range of `file`.
fn count_newlines_in_range(file: &File, start: u64, end: u64) -> std::io::Result<NewlineScan> {
  use std::os::unix::fs::FileExt;

  let mut chunk = vec![0u8; COUNT_CHUNK_BYTES];
  let mut position = start;
  let mut scan = NewlineScan { count: 0, bytes: 0, checkpoints: Vec::new() };
  while position < end {
    let want = usize::try_from(
      (end - position).min(u64::try_from(COUNT_CHUNK_BYTES).expect("a chunk length fits u64")),
    )
    .expect("a chunk length fits usize");
    let read = file.read_at(&mut chunk[..want], position)?;
    if read == 0 {
      break;
    }
    for offset in memchr_iter(b'\n', &chunk[..read]) {
      if scan.count.is_multiple_of(LINE_INDEX_STRIDE) {
        scan.checkpoints.push(position + u64::try_from(offset).expect("an offset fits u64") + 1);
      }
      scan.count += 1;
    }
    position += u64::try_from(read).expect("a read length fits u64");
  }
  scan.bytes = usize::try_from(position - start).expect("the read range fits usize");
  Ok(scan)
}

/// The line index of the whole `len`-byte `file` read into one buffer, and the bytes read.
fn count_lines_in_one_read(file: &File, len: u64, path: &Path) -> StoreResult<(LineIndex, usize)> {
  use std::os::unix::fs::FileExt;

  let mut chunk = vec![0u8; 1024 * 1024];
  let mut total = 0usize;
  let mut bytes_read = 0usize;
  let mut last_byte = None;
  let mut checkpoints = vec![(0, 0)];
  while u64::try_from(bytes_read).expect("a read length fits u64") < len {
    let remaining = len - u64::try_from(bytes_read).expect("a read length fits u64");
    let want =
      usize::try_from(remaining.min(COUNT_CHUNK_BYTES as u64)).expect("a chunk length fits usize");
    let offset = u64::try_from(bytes_read).expect("a read length fits u64");
    let read =
      file.read_at(&mut chunk[..want], offset).map_err(|error| crate::path_error(path, error))?;
    if read == 0 {
      break;
    }
    let bytes = &chunk[..read];
    for newline in memchr_iter(b'\n', bytes) {
      if total.is_multiple_of(LINE_INDEX_STRIDE) {
        checkpoints
          .push((total + 1, offset + u64::try_from(newline).expect("an offset fits u64") + 1));
      }
      total += 1;
    }
    last_byte = bytes.last().copied();
    bytes_read += read;
  }
  if last_byte.is_some_and(|byte| byte != b'\n') {
    total += 1;
  }
  Ok((LineIndex { count: total, checkpoints }, bytes_read))
}

/// The file's last byte, or `None` when the file is empty.
fn last_byte_of(file: &File, len: u64, path: &Path) -> StoreResult<Option<u8>> {
  use std::os::unix::fs::FileExt;

  if len == 0 {
    return Ok(None);
  }
  let mut byte = [0u8; 1];
  let read = file.read_at(&mut byte, len - 1).map_err(|error| crate::path_error(path, error))?;
  Ok((read == 1).then_some(byte[0]))
}

/// The last `take` physical lines of a log, split on `\n` only, or `None` when the tail window does not hold them.
///
/// The first line of the window is dropped because the window may start inside it. A window that starts on a line
/// boundary loses one whole line to that rule, which only makes the caller's fallback likelier. A trailing newline
/// leaves no line of its own, as in the whole-file read.
fn read_ndjson_tail_physical_lines(
  path: &Path,
  file_size: u64,
  take: usize,
) -> StoreResult<Option<(Vec<Vec<u8>>, usize)>> {
  if take == 0 {
    return Ok(Some((Vec::new(), 0)));
  }
  if file_size <= TAIL_WINDOW_SIZE as u64 {
    return Ok(None);
  }
  charliebot_core::read_tally::note(path);
  let mut file = File::open(path).map_err(|error| crate::path_error(path, error))?;
  file
    .seek(SeekFrom::Start(file_size - TAIL_WINDOW_SIZE as u64))
    .map_err(|error| crate::path_error(path, error))?;
  let mut window = Vec::with_capacity(TAIL_WINDOW_SIZE);
  file.read_to_end(&mut window).map_err(|error| crate::path_error(path, error))?;
  let mut lines: Vec<&[u8]> = window.split(|byte| *byte == b'\n').skip(1).collect();
  if window.ends_with(b"\n") {
    lines.pop();
  }
  if lines.len() < take {
    return Ok(None);
  }
  let bytes_read = window.len();
  Ok(Some((lines[lines.len() - take..].iter().map(|line| line.to_vec()).collect(), bytes_read)))
}

/// The last `take` non-blank lines of a log, split on `\n`, or every such line when the log holds fewer.
///
/// Kept for the tail-reader tests: the page's tail read now goes through the physical-line window and the
/// line index's checkpoint instead.
#[cfg(test)]
pub(crate) fn read_ndjson_tail_lines(
  path: &Path,
  take: usize,
) -> StoreResult<(Vec<Vec<u8>>, usize)> {
  read_ndjson_tail_lines_from_step(path, take, TAIL_WINDOW_SIZE)
}

/// `read_ndjson_tail_lines` with its first step given, so a test can cross every step boundary in a small log.
#[cfg(test)]
pub(crate) fn read_ndjson_tail_lines_from_step(
  path: &Path,
  take: usize,
  first_step: usize,
) -> StoreResult<(Vec<Vec<u8>>, usize)> {
  let io_error = |error: std::io::Error| crate::path_error(path, error);
  charliebot_core::read_tally::note(path);
  let mut file = File::open(path).map_err(io_error)?;
  // The end is the file's length when the read opens it. A rewrite replaces the log by rename, so this handle keeps
  // reading the one file that its end names.
  let mut start = file.seek(SeekFrom::End(0)).map_err(io_error)?;
  let mut step = first_step as u64;
  // `window` holds the bytes from `start` to the end of the file.
  let mut window: Vec<u8> = Vec::new();
  loop {
    let lines = nonblank_window_lines(&window, start > 0);
    if lines.len() >= take || start == 0 {
      let selected =
        lines[lines.len().saturating_sub(take)..].iter().map(|line| line.to_vec()).collect();
      return Ok((selected, window.len()));
    }
    let len = step.min(start);
    start -= len;
    file.seek(SeekFrom::Start(start)).map_err(io_error)?;
    let mut grown = vec![0; len as usize];
    file.read_exact(&mut grown).map_err(io_error)?;
    grown.extend_from_slice(&window);
    window = grown;
    step = step.saturating_mul(2);
  }
}

/// The lines of `window` that hold a byte other than ASCII whitespace, split on `\n`. With `first_is_partial` set, the
/// first segment is dropped, because the window may begin inside a line.
#[cfg(test)]
pub(crate) fn nonblank_window_lines(window: &[u8], first_is_partial: bool) -> Vec<&[u8]> {
  window
    .split(|byte| *byte == b'\n')
    .skip(usize::from(first_is_partial))
    .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
    .collect()
}

fn read_live_range_suffix(path: &Path, start: usize, size: usize) -> std::io::Result<Vec<u8>> {
  charliebot_core::read_tally::note(path);
  let mut file = File::open(path)?;
  file.seek(SeekFrom::Start(start as u64))?;
  let mut bytes = Vec::with_capacity(size.saturating_sub(start));
  file.read_to_end(&mut bytes)?;
  Ok(bytes)
}

/// Split log bytes on `\n` and parse each physical line, keeping a slot for a line that parses to
/// nothing. A final fragment without a terminator is still a line, as in the whole-file read.
pub(crate) fn parse_live_lines(bytes: &[u8]) -> Vec<Option<Arc<ChatEvent>>> {
  let mut lines = Vec::new();
  let mut start = 0;
  for boundary in memchr_iter(b'\n', bytes) {
    lines.push(ndjson::parse_line_compact(&bytes[start..boundary]).map(Arc::new));
    start = boundary + 1;
  }
  if start < bytes.len() {
    lines.push(ndjson::parse_line_compact(&bytes[start..]).map(Arc::new));
  }
  lines
}

fn parse_text_lines(path: &Path, lines: Vec<Vec<u8>>) -> StoreResult<Vec<ParsedLiveLine>> {
  lines
    .into_iter()
    .map(|line| {
      let text = String::from_utf8(line).map_err(|error| crate::path_error(path, error))?;
      Ok(ndjson::parse_line_compact(text.as_bytes()).map(Arc::new))
    })
    .collect()
}

fn walk_tail_line_texts(
  path: &Path,
  size: usize,
  count: usize,
) -> StoreResult<Option<TailLineWalk>> {
  if count == 0 {
    return Ok(Some(TailLineWalk {
      lines: Vec::new(),
      byte_start: size,
      ends_on_boundary: true,
      bytes_read: 0,
    }));
  }
  charliebot_core::read_tally::note(path);
  let mut file = match File::open(path) {
    Ok(file) => file,
    Err(error) => {
      tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
      return Ok(None);
    }
  };
  let mut parts = Vec::new();
  let mut accumulated = 0usize;
  let mut bound = 0usize;
  let mut pos = size;
  let (spans, ends_on_boundary) = loop {
    if bound >= count + 2 || pos == 0 {
      let bytes =
        parts.iter().rev().flat_map(|part: &Vec<u8>| part.iter().copied()).collect::<Vec<_>>();
      let (spans, ends_on_boundary) = raw_line_spans(&bytes);
      let complete = spans.len().saturating_sub(usize::from(pos > 0));
      if complete >= count {
        break (spans, ends_on_boundary);
      }
      if pos == 0 {
        return Ok(None);
      }
    }
    if accumulated > LIVE_RANGE_WALK_BYTE_BUDGET {
      return Ok(None);
    }
    let step = TAIL_WINDOW_SIZE.min(pos);
    pos -= step;
    file.seek(SeekFrom::Start(pos as u64)).map_err(|error| crate::path_error(path, error))?;
    let mut chunk = vec![0; step];
    file.read_exact(&mut chunk).map_err(|error| crate::path_error(path, error))?;
    bound += memchr_iter(b'\n', &chunk).count();
    accumulated += step;
    parts.push(chunk);
  };
  let bytes = parts.iter().rev().flat_map(|part| part.iter().copied()).collect::<Vec<_>>();
  if spans.len() < count {
    return Ok(None);
  }
  let first = spans.len() - count;
  let selected =
    spans[first..].iter().map(|(start, end)| bytes[*start..*end].to_vec()).collect::<Vec<_>>();
  let byte_start = pos + spans[first].0;
  Ok(Some(TailLineWalk { lines: selected, byte_start, ends_on_boundary, bytes_read: accumulated }))
}

pub(crate) fn raw_line_spans(bytes: &[u8]) -> (Vec<(usize, usize)>, bool) {
  let mut spans = Vec::new();
  let mut start = 0;
  for boundary in memchr_iter(b'\n', bytes) {
    spans.push((start, boundary));
    start = boundary + 1;
  }
  let ends_on_boundary = start == bytes.len();
  if !ends_on_boundary {
    spans.push((start, bytes.len()));
  }
  (spans, ends_on_boundary)
}
