//! Splits a history scan across threads. A session's history reaches hundreds of megabytes, and the web reply routes
//! read it several times in one request, so one thread per scan keeps a request above a second.

use std::num::NonZeroUsize;
use std::thread;

/// The switch of the split scan.
const ENABLE_PARALLEL_SCAN: bool = true;
/// The fewest bytes a thread is started for.
const MIN_PART_BYTES: usize = 4 << 20;
/// The most threads one scan runs on.
const MAX_PARTS: usize = 8;

/// Run `scan` over consecutive parts of `bytes[floor..end]` and return the results in byte order. Each part starts at
/// `floor` or after a newline, so every line lies in exactly one part.
pub(crate) fn scan_parts<T: Send>(
  bytes: &[u8],
  floor: usize,
  end: usize,
  scan: impl Fn(usize, usize) -> T + Sync,
) -> Vec<T> {
  let len = end.saturating_sub(floor);
  let cores = thread::available_parallelism().map_or(1, NonZeroUsize::get);
  let parts = (len / MIN_PART_BYTES).min(cores).min(MAX_PARTS);
  if !ENABLE_PARALLEL_SCAN || parts < 2 {
    return vec![scan(floor, end)];
  }
  let mut bounds = vec![floor];
  for part in 1..parts {
    let at = (floor + len / parts * part).max(bounds[bounds.len() - 1]);
    bounds.push(memchr::memchr(b'\n', &bytes[at..end]).map_or(end, |offset| at + offset + 1));
  }
  bounds.push(end);
  let scan = &scan;
  thread::scope(|scope| {
    let rest: Vec<_> = bounds[1..]
      .windows(2)
      .map(|part| {
        let (start, stop) = (part[0], part[1]);
        scope.spawn(move || scan(start, stop))
      })
      .collect();
    let mut results = vec![scan(bounds[0], bounds[1])];
    results.extend(
      rest
        .into_iter()
        .map(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))),
    );
    results
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_parts_cover_every_line_once_in_order() {
    let mut bytes = Vec::new();
    let mut lines = 0;
    while bytes.len() < MIN_PART_BYTES * 3 {
      bytes.extend_from_slice(format!("line {lines} {}\n", "x".repeat(lines % 5000)).as_bytes());
      lines += 1;
    }
    let parts = scan_parts(&bytes, 0, bytes.len(), |start, end| bytes[start..end].to_vec());
    assert!(parts.iter().all(|part| part.ends_with(b"\n")));
    assert_eq!(parts.concat(), bytes);
  }
}
