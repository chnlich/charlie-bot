//! The compressed forms of the session detail's events file for the clients that negotiate them: the whole file's kept
//! form, and the window responses that carry a window's form.

use std::fs::{File, Metadata};
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  CompressedEncoding, HandlerNegotiated, coded_entity_tag, coded_response, gzip_level_four,
  gzip_level_one, zstd_fast_body,
};
use charliebot_compat::kept_form::{self, CachedEncoding};
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_core::timefmt;
use charliebot_store::StoreResult;
use lru::LruCache;

use super::events_read::read_fstat;

const FILE_COMPRESSED_MEMO_LIMIT: usize = 2;

/// The compressed body of an events file, keyed by its path and `(mtime, size)`.
///
/// The value holds a [`CachedEncoding`] (`Bytes` handle plus coding), so a repeat hit for the same coding shares the
/// buffer through a refcount bump while a coding switch replaces it instead of doubling memory. The largest production
/// log holds about 18 MB of compressed bytes.
type FileCompressedMemo = Mutex<LruCache<(PathBuf, i64, u64), CachedEncoding>>;

static EVENTS_FILE_COMPRESSED_MEMO: LazyLock<FileCompressedMemo> = LazyLock::new(|| {
  Mutex::new(LruCache::new(
    NonZeroUsize::new(FILE_COMPRESSED_MEMO_LIMIT).expect("the compressed memo limit is nonzero"),
  ))
});

/// The compressed form of the events file that `file` opens. `metadata` is the fstat of `file`: it names the memo key,
/// and the form covers the `metadata.size()` bytes that the handle reads, so the form and its tag name one version.
pub(super) fn compress_file(
  path: &Path,
  file: &File,
  metadata: &Metadata,
  coding: CompressedEncoding,
) -> StoreResult<Bytes> {
  kept_file_form(&EVENTS_FILE_COMPRESSED_MEMO, path, file, metadata, coding, |bytes| match coding {
    CompressedEncoding::Gzip => gzip_level_one(bytes),
    CompressedEncoding::Zstd => zstd_fast_body(bytes),
    CompressedEncoding::Brotli => brotli_form::fast_body(bytes),
  })
}

/// The compressed form of an events file: the form `memo` holds for its path and `(mtime, size)`, or `compress`'s
/// output of the bytes `file` holds for the size in `metadata`, kept for the next request. The read and the compression
/// run with the memo's lock released.
fn kept_file_form(
  memo: &FileCompressedMemo,
  path: &Path,
  file: &File,
  metadata: &Metadata,
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8]) -> Vec<u8>,
) -> StoreResult<Bytes> {
  let mtime_ns = timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64;
  let size = metadata.size();
  let key = (path.to_path_buf(), mtime_ns, size);
  kept_form::try_serve(
    memo,
    key,
    |cache, key| kept_form::lru_held(cache, key, coding),
    |_| {
      let (bytes, _) = read_fstat(path, file, metadata, false)?;
      Ok(compress(&bytes))
    },
    |cache, key, bytes| kept_form::lru_keep(cache, key, coding, bytes),
  )
}

/// How many compressed windows the window memo holds. Each entry is one request's window of one file version.
const WINDOW_MEMO_ENTRIES: usize = 4;

/// The largest window body the memo keeps. A larger window is compressed and sent without being kept, as the
/// transport's memo does for its bodies.
const WINDOW_MEMO_MAX_BODY_BYTES: usize = 256 * 1024;

/// The request a window answers, and the file identity its bytes were read at: a window of one version is the same
/// bytes on every repeat request.
#[derive(Clone, PartialEq, Eq, Hash)]
struct WindowKey {
  path: PathBuf,
  mtime_ns: i64,
  size: u64,
  tail: usize,
  before: Option<u64>,
}

type WindowMemo = Mutex<LruCache<WindowKey, CachedEncoding>>;

static EVENTS_WINDOW_MEMO: LazyLock<WindowMemo> = LazyLock::new(|| {
  Mutex::new(LruCache::new(
    NonZeroUsize::new(WINDOW_MEMO_ENTRIES).expect("the window memo limit is nonzero"),
  ))
});

/// The `coding` form of one events window: the form the memo keeps for its request and file identity, or the form of
/// `body`, the window's bytes, kept for the next request. `metadata` is the fstat of the events file the window reads.
pub(super) fn window_form(
  path: &Path,
  metadata: &Metadata,
  tail: usize,
  before: Option<u64>,
  coding: CompressedEncoding,
  body: &[u8],
) -> Bytes {
  if body.len() > WINDOW_MEMO_MAX_BODY_BYTES {
    return Bytes::from(compress_window(body, coding));
  }
  let mtime_ns = timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64;
  let key = WindowKey { path: path.to_path_buf(), mtime_ns, size: metadata.size(), tail, before };
  kept_form::serve(
    &*EVENTS_WINDOW_MEMO,
    key,
    |cache, key| kept_form::lru_held(cache, key, coding),
    |_| compress_window(body, coding),
    |cache, key, bytes| kept_form::lru_keep(cache, key, coding, bytes),
  )
}

/// The window's form in `coding`. Brotli takes the memo tier of `brotli_form`: for a 200-line window that tier gives
/// the smallest first answer on a slow link, counting its compression once per version. Gzip takes level four, whose
/// longer hash chain finds the repeated keys of a window's rows.
fn compress_window(body: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_level_four(body),
    CompressedEncoding::Zstd => zstd_fast_body(body),
    CompressedEncoding::Brotli => brotli_form::memo_body(body),
  }
}

/// One window of the events file: its bytes, the byte offset where the window starts, and its compressed form when
/// the request negotiated brotli or gzip.
///
/// The window negotiates its own coding, so it carries [`HandlerNegotiated`] and the transport passes it through: a
/// client that takes only zstd gets the identity window the parent served.
pub(super) fn events_window_response(
  body: Bytes,
  compressed: Option<CachedEncoding>,
  start: u64,
) -> Response {
  let (served, encoding) = match compressed {
    Some(compressed) => (compressed.bytes, Some(compressed.encoding.content_encoding())),
    None => (body, None),
  };
  let mut builder = Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, "application/x-ndjson")
    .header(header::CONTENT_LENGTH, served.len())
    .header("x-window-start", start)
    .header(header::VARY, ACCEPT_ENCODING)
    .extension(HandlerNegotiated);
  if let Some(encoding) = encoding {
    builder = builder.header(header::CONTENT_ENCODING, encoding);
  }
  builder.body(Body::from(served)).expect("an events window response builds")
}

/// The whole events file's coded form. Its identity answer carries the file's identity ETag, so this form names that
/// tag with the coding's name.
pub(super) fn events_compressed_response(
  body: Bytes,
  coding: CompressedEncoding,
  identity_tag: &str,
) -> Response {
  coded_response("application/x-ndjson", body, coding, &coded_entity_tag(identity_tag, coding))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::num::NonZeroUsize;
  use std::sync::Mutex;

  use charliebot_compat::compression::{CompressedEncoding, gzip_level_one};
  use charliebot_compat::kept_form::is_same_body;
  use lru::LruCache;

  use super::{FILE_COMPRESSED_MEMO_LIMIT, FileCompressedMemo, kept_file_form, window_form};

  #[test]
  fn a_brotli_window_form_decodes_to_its_window_and_repeats_from_the_memo() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("events.jsonl");
    let text: Vec<u8> =
      (0..40).flat_map(|index| format!("{{\"n\":{index}}}\n").into_bytes()).collect();
    fs::write(&path, &text).expect("the events file is written");
    let metadata = fs::metadata(&path).expect("the events file has a stat");
    let first = window_form(&path, &metadata, 5, None, CompressedEncoding::Brotli, &text);
    let mut decoded = Vec::new();
    brotli::BrotliDecompress(&mut first.as_ref(), &mut decoded).expect("the window form decodes");
    assert_eq!(decoded, text);
    let repeat = window_form(&path, &metadata, 5, None, CompressedEncoding::Brotli, &text);
    assert!(
      is_same_body(&first, &repeat),
      "a repeat request for the same file version reads the kept form"
    );
  }

  #[test]
  fn the_events_file_form_compresses_with_the_memo_unlocked() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("events.jsonl");
    let text = b"{\"type\":\"user\"}\n";
    fs::write(&path, text).expect("the events file is written");
    let memo: FileCompressedMemo = Mutex::new(LruCache::new(
      NonZeroUsize::new(FILE_COMPRESSED_MEMO_LIMIT).expect("the memo limit is nonzero"),
    ));
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let form = kept_file_form(&memo, &path, &file, &metadata, CompressedEncoding::Gzip, |bytes| {
      assert!(memo.try_lock().is_ok(), "the memo lock is free while the form compresses");
      gzip_level_one(bytes)
    })
    .expect("the events file form builds");
    assert_eq!(form.as_ref(), gzip_level_one(text).as_slice());
  }
}
