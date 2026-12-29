//! The reads of chat file contents: the byte codes of the content index, one file's index and needle search, and the
//! batches that split them across threads.

use std::cmp::Reverse;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, ErrorKind, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use memchr::memmem::Finder;

use super::run::SearchRun;

pub(super) const SEARCH_CHUNK_SIZE: usize = 1 << 18;
/// The number of lowercase ASCII letters a trigram position may take.
pub(super) const TRIGRAM_LETTERS: u8 = 26;
/// Every three-letter sequence's bit in one file's content index.
pub(super) const TRIGRAM_BITS: usize = 26 * 26 * 26;
/// The bytes one file's trigram bitmap takes.
pub(super) const TRIGRAM_BYTES: usize = TRIGRAM_BITS.div_ceil(8);
/// The bytes one file's bigram bitmap takes: one bit per pair of [`BIGRAM_SYMBOLS`].
pub(super) const BIGRAM_BYTES: usize = BIGRAM_SYMBOLS.len() * BIGRAM_SYMBOLS.len() / 8;
/// The bytes one file's high-byte bigram bitmap takes: one bit per pair of bytes at or above 0x80.
///
/// A multibyte character's UTF-8 bytes all lie at or above 0x80, so every pair inside such a needle is a high-byte
/// pair this bitmap can test. Unknown or rare multibyte text carries few of the pairs a common needle holds, so the
/// test rules out the files a trigram cannot encode.
pub(super) const HIGH_BIGRAM_BYTES: usize = 128 * 128 / 8;
/// The code of a byte that is neither a lowercase ASCII letter nor a [`BIGRAM_SYMBOLS`] entry.
pub(super) const CONTENT_NONE: u8 = u8::MAX;
/// The symbols a content index's bigrams distinguish: the lowercase ASCII letters, the digits, and the punctuation
/// text carries.
///
/// The trigram bitmap keeps the 26 letters alone, because a bitmap over these 64 symbols would take 32 KB per file.
/// A bigram needs only 64 × 64 bits, so it covers the digits and symbols that a needle such as an identifier, a
/// version number or a path holds. No letter trigram can prove such a needle absent.
pub(super) const BIGRAM_SYMBOLS: &[u8; 64] =
  b"abcdefghijklmnopqrstuvwxyz0123456789 ._-/:,;()[]{}<>=\"'`|&#*@+%!";
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileSignature {
  pub(super) mtime_ns: i128,
  pub(super) size: u64,
  pub(super) inode: u64,
}

/// One watched chat file: the path a content scan opens, and its path below the sessions directory,
/// which a signature read resolves from that directory's open handle.
///
/// `below_sessions` is None when a store's sessions directory does not contain the path, so the read
/// falls back to the path form.
#[derive(Clone)]
pub(super) struct WatchedFile {
  pub(super) path: PathBuf,
  /// The path's [`path_key`], which the content index memo is keyed by.
  pub(super) key: u64,
  pub(super) below_sessions: Option<CString>,
}

/// The content index's code per byte: the byte's position in [`BIGRAM_SYMBOLS`], its letter's position for an
/// uppercase letter, and [`CONTENT_NONE`] for every byte the symbols do not hold.
static CONTENT_CODES: LazyLock<[u8; 256]> = LazyLock::new(|| {
  let mut codes = [CONTENT_NONE; 256];
  let indexed_symbols = BIGRAM_SYMBOLS.iter().enumerate();
  for (code, symbol) in indexed_symbols {
    let code = code as u8;
    codes[*symbol as usize] = code;
    if symbol.is_ascii_lowercase() {
      codes[symbol.to_ascii_uppercase() as usize] = code;
    }
  }
  codes
});

/// One file's content index and whether the needle occurs in it, or the read that failed.
pub(super) type ContentIndexAnswer = io::Result<(Box<[u8]>, Box<[u8]>, Box<[u8]>, bool)>;

/// The trigrams a lowercase ASCII needle holds. A window with any other byte contributes none.
///
/// Every window of the needle's own bytes is a window of any text that holds the needle. An index that lacks one
/// of these trigrams therefore proves the needle absent. A window the index cannot encode proves nothing and is
/// dropped.
pub(super) fn needle_trigrams(needle: &str) -> Vec<usize> {
  if !needle.is_ascii() {
    return Vec::new();
  }
  let codes = &*CONTENT_CODES;
  let bytes = needle.as_bytes();
  bytes
    .windows(3)
    .filter_map(|window| {
      trigram_number(
        codes[window[0] as usize],
        codes[window[1] as usize],
        codes[window[2] as usize],
      )
    })
    .collect()
}

/// The bigrams a lowercase ASCII needle holds. A pair of letters and a pair holding a byte outside [`BIGRAM_SYMBOLS`]
/// contribute none.
///
/// A bigram holds a digit or a symbol the trigram index cannot, so a needle such as an identifier or a version number
/// becomes provable absent. A pair of letters adds nothing the trigram index does not already prove.
pub(super) fn needle_bigrams(needle: &str) -> Vec<usize> {
  if !needle.is_ascii() {
    return Vec::new();
  }
  let codes = &*CONTENT_CODES;
  let bytes = needle.as_bytes();
  bytes
    .windows(2)
    .filter_map(|window| bigram_number(codes[window[0] as usize], codes[window[1] as usize]))
    .collect()
}

/// The high-byte bigrams a needle holds: one for each adjacent pair of bytes at or above 0x80.
///
/// Every multibyte character's UTF-8 bytes lie at or above 0x80, so a needle that holds one carries at least one of
/// these pairs. The trigram and bigram indexes cannot encode it.
///
/// Only a needle the raw-byte scan handles gets them. The index folds ASCII only, while any other needle is scanned
/// with Unicode lowercase folding, and that fold can produce bytes the index never saw. U+0130 lowers to `i` and
/// U+0307, whose bytes an index built from a file that holds U+0130 lacks.
pub(super) fn needle_high_bigrams(needle: &str) -> Vec<usize> {
  if needle.is_ascii() || !uncased_alphanumeric(needle) {
    return Vec::new();
  }
  needle
    .as_bytes()
    .windows(2)
    .filter_map(|window| high_bigram_number(window[0], window[1]))
    .collect()
}

/// The bit position of three letter codes, or None when one code is not a lowercase letter.
///
/// Each code is checked before it enters the sum. A later code that is not a letter would still sum below
/// [`TRIGRAM_BITS`] and alias the bit of a letter sequence the text does not hold.
pub(super) fn trigram_number(first: u8, second: u8, third: u8) -> Option<usize> {
  if first >= TRIGRAM_LETTERS || second >= TRIGRAM_LETTERS || third >= TRIGRAM_LETTERS {
    return None;
  }
  Some(first as usize * 676 + second as usize * 26 + third as usize)
}

/// The bit position of a pair of bytes at or above 0x80, or None when either byte lies below that.
pub(super) fn high_bigram_number(first: u8, second: u8) -> Option<usize> {
  if first < 0x80 || second < 0x80 {
    return None;
  }
  Some((first as usize - 0x80) * 128 + (second as usize - 0x80))
}

/// The bit position of two symbol codes, or None when a code is not a [`BIGRAM_SYMBOLS`] entry or both codes are
/// letters.
///
/// A pair of letters needs no bit. The trigram index already holds every letter sequence, and giving most positions a
/// bigram would double the first query's indexing pass for evidence the next query does not need.
pub(super) fn bigram_number(first: u8, second: u8) -> Option<usize> {
  let symbols = BIGRAM_SYMBOLS.len() as u8;
  if first >= symbols || second >= symbols || (first < TRIGRAM_LETTERS && second < TRIGRAM_LETTERS)
  {
    return None;
  }
  Some(first as usize * BIGRAM_SYMBOLS.len() + second as usize)
}

/// The fewest scans a batch runs on its own threads: starting them costs more than a short batch saves.
pub(super) const SCAN_BATCH_MIN_JOBS: usize = 32;
/// One file's content index and whether the needle occurs in it, from one pass over its bytes.
///
/// The needle search matches the scan's rule: both read the text with ASCII case folding, so a needle the index
/// cleared the file for can still match here. `window` carries the last bytes of each chunk, which keeps a trigram,
/// a bigram and a needle that span the boundary.
pub(super) fn index_and_search_file(
  path: &Path,
  needle: &str,
  run: &SearchRun,
) -> ContentIndexAnswer {
  let mut file = run.open(path)?;
  let mut trigrams = vec![0u8; TRIGRAM_BYTES];
  let mut bigrams = vec![0u8; BIGRAM_BYTES];
  let mut high_bigrams = vec![0u8; HIGH_BIGRAM_BYTES];
  let finder = Finder::new(needle.as_bytes());
  let codes = &*CONTENT_CODES;
  let overlap = needle.len().saturating_sub(1).max(2);
  let mut carry: Vec<u8> = Vec::with_capacity(overlap);
  let mut chunk = vec![0u8; SEARCH_CHUNK_SIZE];
  let mut window: Vec<u8> = Vec::with_capacity(overlap + SEARCH_CHUNK_SIZE);
  let mut matched = false;
  loop {
    let count = run.read(&mut file, &mut chunk)?;
    if count == 0 {
      return Ok((
        trigrams.into_boxed_slice(),
        bigrams.into_boxed_slice(),
        high_bigrams.into_boxed_slice(),
        matched,
      ));
    }
    window.clear();
    window.extend_from_slice(&carry);
    window.extend_from_slice(&chunk[..count]);
    window.make_ascii_lowercase();
    // One pass sets all three bitmaps: a second pass over the window would stream the whole file through memory again.
    // The loop ends two bytes short of the window, so the last pair's bigram follows it. ASCII folding leaves the high
    // bytes unchanged, so the high-byte pairs are the text's own.
    let last_pair = window.len().saturating_sub(2);
    for position in 0..last_pair {
      let first = codes[window[position] as usize];
      let second = codes[window[position + 1] as usize];
      let third = codes[window[position + 2] as usize];
      if let Some(index) = bigram_number(first, second) {
        bigrams[index >> 3] |= 1u8 << (index & 7);
      }
      if let Some(index) = trigram_number(first, second, third) {
        trigrams[index >> 3] |= 1u8 << (index & 7);
      }
      if let Some(index) = high_bigram_number(window[position], window[position + 1]) {
        high_bigrams[index >> 3] |= 1u8 << (index & 7);
      }
    }
    if window.len() >= 2 {
      let first = codes[window[window.len() - 2] as usize];
      let second = codes[window[window.len() - 1] as usize];
      if let Some(index) = bigram_number(first, second) {
        bigrams[index >> 3] |= 1u8 << (index & 7);
      }
      if let Some(index) = high_bigram_number(window[window.len() - 2], window[window.len() - 1]) {
        high_bigrams[index >> 3] |= 1u8 << (index & 7);
      }
    }
    if !matched && finder.find(&window).is_some() {
      matched = true;
    }
    let keep = window.len().min(overlap);
    carry.clear();
    carry.extend_from_slice(&window[window.len() - keep..]);
  }
}

/// A content index and a needle search for each named candidate, each answer carrying its candidate's index.
///
/// The split is why the answers come in no fixed order. The caller pairs each answer with the index it carries.
pub(super) fn index_and_search_files(
  paths: &[WatchedFile],
  jobs: &[usize],
  signatures: &[Option<FileSignature>],
  needle: &str,
  run: &SearchRun,
) -> Vec<(usize, ContentIndexAnswer)> {
  let workers = run.workers();
  if jobs.len() < SCAN_BATCH_MIN_JOBS || workers < 2 {
    return jobs
      .iter()
      .map(|index| (*index, index_and_search_file(&paths[*index].path, needle, run)))
      .collect();
  }
  let bins = size_balanced_bins(
    jobs.len(),
    |slot| run.share_weight(signatures[jobs[slot]].map_or(0, |signature| signature.size)),
    workers,
  );
  run_bins(
    bins,
    "an index worker finishes without panic",
    || (),
    |(), slot| (jobs[slot], index_and_search_file(&paths[jobs[slot]].path, needle, run)),
  )
}

/// `job` run for every slot of `bins`, one thread per non-empty bin. Each thread builds one `state` and lends it to
/// each of its jobs. The answers come bin by bin.
fn run_bins<S, T: Send>(
  bins: Vec<Vec<usize>>,
  panic_message: &str,
  state: impl Fn() -> S + Sync,
  job: impl Fn(&mut S, usize) -> T + Sync,
) -> Vec<T> {
  let (state, job) = (&state, &job);
  let mut answers = Vec::new();
  std::thread::scope(|scope| {
    let handles: Vec<_> = bins
      .into_iter()
      .filter(|bin| !bin.is_empty())
      .map(|bin| {
        scope.spawn(move || {
          let mut held = state();
          bin.into_iter().map(|slot| job(&mut held, slot)).collect::<Vec<_>>()
        })
      })
      .collect();
    for handle in handles {
      answers.extend(handle.join().expect(panic_message));
    }
  });
  answers
}

fn scan_content(
  path: &Path,
  needle: &str,
  start: u64,
  buffer: &mut ScanBuffer,
  run: &SearchRun,
) -> io::Result<bool> {
  let mut file = run.open(path)?;
  file.seek(SeekFrom::Start(start))?;
  if needle.is_ascii() {
    return scan_ascii(&mut file, needle.as_bytes(), buffer, run);
  }
  // Folding the text is the scan's expensive half. On the 7,160-session mock home, a Chinese needle spends four
  // fifths of its user CPU in Unicode lowercase conversion and UTF-8 validation. The needle search itself spends
  // under 1%. A needle folding cannot change reads the file's bytes directly instead.
  if uncased_alphanumeric(needle) {
    return scan_bytes(&mut file, needle.as_bytes(), false, buffer, run);
  }
  scan_unicode(&mut file, needle, start > 0, run)
}

/// Whether Unicode case folding leaves every occurrence of `needle` exactly where the raw bytes hold it.
///
/// Folding rewrites only cased characters, and the characters it produces are cased or combining marks: Unicode's
/// only unconditional lowercase expansion, U+0130, yields `i` and a combining dot. A needle of uncased
/// alphanumerics — Han characters, digits, uncased letters — is therefore present in the folded text exactly when
/// the file's own bytes carry it. The scan then searches the bytes and skips decoding and lowering every chunk.
pub(super) fn uncased_alphanumeric(needle: &str) -> bool {
  needle.chars().all(|c| c.is_alphanumeric() && !c.is_lowercase() && !c.is_uppercase())
}

/// The read buffer one scan worker reuses across the files it scans.
///
/// A query scans thousands of files, so a fresh zeroed buffer per file would cost more than the reads it holds. The
/// buffer keeps each read's last bytes in front of the next read, so a needle that spans a chunk boundary is still
/// one contiguous window.
pub(super) struct ScanBuffer {
  bytes: Vec<u8>,
}

impl ScanBuffer {
  pub(super) fn new(overlap: usize) -> Self {
    Self { bytes: vec![0_u8; overlap + SEARCH_CHUNK_SIZE] }
  }
}

pub(super) fn scan_ascii(
  file: &mut File,
  needle: &[u8],
  buffer: &mut ScanBuffer,
  run: &SearchRun,
) -> io::Result<bool> {
  scan_bytes(file, needle, true, buffer, run)
}

/// The needle searched for in each window of the file's bytes, with each window ASCII-folded when `fold_ascii`.
pub(super) fn scan_bytes(
  file: &mut File,
  needle: &[u8],
  fold_ascii: bool,
  buffer: &mut ScanBuffer,
  run: &SearchRun,
) -> io::Result<bool> {
  let overlap = needle.len().saturating_sub(1);
  // memchr's memmem is the two-way search behind the substring test, built once per scan over the windows.
  let finder = Finder::new(needle);
  let mut carry = 0;
  loop {
    let count = run.read(file, &mut buffer.bytes[carry..])?;
    if count == 0 {
      return Ok(false);
    }
    let filled = carry + count;
    let window = &mut buffer.bytes[..filled];
    if fold_ascii {
      window.make_ascii_lowercase();
    }
    if finder.find(window).is_some() {
      return Ok(true);
    }
    carry = filled.min(overlap);
    buffer.bytes.copy_within(filled - carry..filled, 0);
  }
}

fn scan_unicode(
  file: &mut File,
  needle: &str,
  replace_invalid: bool,
  run: &SearchRun,
) -> io::Result<bool> {
  let overlap = needle.chars().count().saturating_sub(1);
  let mut tail = String::new();
  let mut pending = Vec::new();
  let mut chunk = vec![0_u8; SEARCH_CHUNK_SIZE];
  loop {
    let count = run.read(file, &mut chunk)?;
    if count == 0 && pending.is_empty() {
      return Ok(false);
    }
    pending.extend_from_slice(&chunk[..count]);
    let decoded = match std::str::from_utf8(&pending) {
      Ok(text) => {
        let text = text.to_string();
        pending.clear();
        text
      }
      Err(error) if error.error_len().is_none() => {
        let complete = std::str::from_utf8(&pending[..error.valid_up_to()])
          .expect("valid prefix is UTF-8")
          .to_string();
        pending.drain(..error.valid_up_to());
        if count == 0 {
          if replace_invalid {
            let suffix = String::from_utf8_lossy(&pending).into_owned();
            pending.clear();
            complete + &suffix
          } else {
            return Err(io::Error::new(ErrorKind::InvalidData, "chat events are not valid UTF-8"));
          }
        } else {
          complete
        }
      }
      Err(_error) if replace_invalid => {
        let text = String::from_utf8_lossy(&pending).into_owned();
        pending.clear();
        text
      }
      Err(_) => {
        return Err(io::Error::new(ErrorKind::InvalidData, "chat events are not valid UTF-8"));
      }
    };
    let lowered = decoded.to_lowercase();
    let mut window = std::mem::take(&mut tail);
    window.push_str(&lowered);
    if window.contains(needle) {
      return Ok(true);
    }
    let start = window.char_indices().rev().nth(overlap).map_or(window.len(), |(index, _)| index);
    tail = window[start..].to_string();
    if count == 0 {
      return Ok(false);
    }
  }
}

/// `jobs` split across `workers` bins so the heaviest bin holds the least bytes it can.
///
/// The batches' files range over four orders of magnitude, and a batch waits on its heaviest worker. A file count per
/// worker would hand one worker a 144 MB file beside its share of the small ones.
fn size_balanced_bins(jobs: usize, size: impl Fn(usize) -> u64, workers: usize) -> Vec<Vec<usize>> {
  let mut order: Vec<usize> = (0..jobs).collect();
  order.sort_by_key(|job| Reverse(size(*job)));
  let mut bins: Vec<Vec<usize>> = (0..workers).map(|_| Vec::new()).collect();
  let mut loads = vec![0u64; workers];
  for job in order {
    let lightest = (0..workers).min_by_key(|worker| loads[*worker]).expect("a worker exists");
    loads[lightest] += size(job);
    bins[lightest].push(job);
  }
  bins
}

/// The scan answer of every job, in the jobs' order.
///
/// A scan reads its file from the start offset to the end. The jobs touch different files, so a batch long
/// enough to pay for them runs the jobs on their own threads. Each thread holds one read buffer for every file it
/// scans.
pub(super) fn scan_contents(
  paths: &[WatchedFile],
  scans: &[(usize, u64)],
  signatures: &[Option<FileSignature>],
  needle: &str,
  run: &SearchRun,
) -> Vec<io::Result<bool>> {
  let workers = run.workers();
  if scans.len() < SCAN_BATCH_MIN_JOBS || workers < 2 {
    let mut buffer = ScanBuffer::new(needle.len().saturating_sub(1));
    return scans
      .iter()
      .map(|(index, start)| scan_content(&paths[*index].path, needle, *start, &mut buffer, run))
      .collect();
  }
  let bins = size_balanced_bins(
    scans.len(),
    |slot| run.share_weight(signatures[scans[slot].0].map_or(0, |signature| signature.size)),
    workers,
  );
  let scanned = run_bins(
    bins,
    "a scan worker finishes without panic",
    || ScanBuffer::new(needle.len().saturating_sub(1)),
    |buffer, slot| {
      let (index, start) = scans[slot];
      (slot, scan_content(&paths[index].path, needle, start, buffer, run))
    },
  );
  let mut answers: Vec<Option<io::Result<bool>>> = scans.iter().map(|_| None).collect();
  for (slot, answer) in scanned {
    answers[slot] = Some(answer);
  }
  answers.into_iter().map(|answer| answer.expect("every scan job answers")).collect()
}

#[cfg(test)]
mod tests {
  use super::{CONTENT_CODES, bigram_number, trigram_number};

  /// A non-letter in any position must name no trigram: the combined sum alone would alias another sequence's bit.
  #[test]
  fn a_window_with_a_non_letter_names_no_trigram() {
    let codes = &*CONTENT_CODES;
    let code = |byte: u8| codes[byte as usize];
    assert_eq!(trigram_number(code(b'a'), code(b'{'), code(b'a')), None);
    assert_eq!(trigram_number(code(b'a'), code(b'b'), code(b'{')), None);
    assert_eq!(trigram_number(code(b'{'), code(b'b'), code(b'c')), None);
    assert_eq!(trigram_number(code(b'a'), code(b'b'), code(b'c')), Some(28));
    // The bigram index keeps the symbols the trigram index drops.
    assert_eq!(bigram_number(code(b'a'), code(b'1')), Some(27));
    assert_eq!(bigram_number(code(b'a'), code(b'b')), None);
    assert_eq!(bigram_number(code(b'a'), code(b'\r')), None);
  }
}
