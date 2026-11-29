//! The compressed forms of the session detail's events file for the clients that negotiate them: the whole file's kept
//! form, and the window responses that carry a window's form.

use std::fs;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::{
  CachedEncoding, CompressedEncoding, HandlerNegotiated, gzip_level_one, zstd_fast_body,
};
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_core::timefmt;
use charliebot_store::{StoreResult, path_error};
use lru::LruCache;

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

pub(super) fn compress_file(path: &Path, metadata: fs::Metadata, coding: CompressedEncoding) -> StoreResult<Bytes> {
  let mtime_ns = timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64;
  let size = metadata.size();
  let key = (path.to_path_buf(), mtime_ns, size);
  if let Some(bytes) = EVENTS_FILE_COMPRESSED_MEMO
    .lock()
    .expect("events-file compressed memo mutex is not poisoned")
    .get(&key)
    .filter(|cached| cached.encoding == coding)
    .map(|cached| cached.bytes.clone())
  {
    return Ok(bytes);
  }
  let bytes = fs::read(path).map_err(|error| path_error(path, error))?;
  let compressed = Bytes::from(match coding {
    CompressedEncoding::Gzip => gzip_level_one(&bytes),
    CompressedEncoding::Zstd => zstd_fast_body(&bytes),
  });
  let mut memo = EVENTS_FILE_COMPRESSED_MEMO.lock().expect("events-file compressed memo mutex is not poisoned");
  if let Some(kept) = memo.get(&key).filter(|cached| cached.encoding == coding).map(|cached| cached.bytes.clone()) {
    return Ok(kept);
  }
  memo.put(key, CachedEncoding { encoding: coding, bytes: compressed.clone() });
  Ok(compressed)
}

/// One window of the events file: its bytes, the byte offset where the window starts, and its compressed form when
/// the request negotiated gzip or zstd.
///
/// The window negotiates its own coding (gzip alone), so it carries [`HandlerNegotiated`] and the transport passes it
/// through: a client that takes only zstd gets the identity window the parent served.
pub(super) fn events_window_response(body: Bytes, compressed: Option<CachedEncoding>, start: u64) -> Response {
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

pub(super) fn events_compressed_response(body: Bytes, coding: CompressedEncoding) -> Response {
  Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, "application/x-ndjson")
    .header(header::CONTENT_LENGTH, body.len())
    .header(header::CONTENT_ENCODING, coding.content_encoding())
    .header(header::VARY, ACCEPT_ENCODING)
    .body(Body::from(body))
    .expect("a compressed events response builds")
}
