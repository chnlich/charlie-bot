//! The events file's identity answer, and the handle reads that the events answers take.
//!
//! The handler opens the events file once and fstats that handle. The tag and body memo key use that fstat, and a body
//! read takes exactly its size from that handle. A range reads only its requested bytes from that handle, or slices
//! them from the memoized body of the same fstat. When the request accepts brotli without a range, a `.br` sibling
//! serves in its place, read and tagged from its own handle.

use std::fs::{File, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::body_memo::BodyMemo;
use charliebot_compat::compression::HandlerNegotiated;
use charliebot_compat::headers::header_text;
use charliebot_compat::static_files::{
  FILE_BODY_MEMO_ENTRIES, FILE_BODY_MEMO_MAX_BYTES, FileBodyKey, MultipartByteranges, RangeError,
  content_range, file_identity, file_identity_etag, parse_http_date, parse_range_header,
  unsatisfiable_content_range,
};
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_core::timefmt;
use charliebot_store::{StoreError, StoreResult, path_error};
use http::response::Builder;

use super::events_read::{read_fstat, read_range, store_error};

/// The media type of the events file's identity answer.
const EVENTS_MEDIA_TYPE: &str = "application/x-ndjson";

/// The whole-file bodies served recently, bounded by entry count and body size.
static FILE_BODY_MEMO: LazyLock<Mutex<BodyMemo<FileBodyKey>>> =
  LazyLock::new(|| Mutex::new(BodyMemo::new(FILE_BODY_MEMO_ENTRIES, FILE_BODY_MEMO_MAX_BYTES)));

/// The file whose handle and fstat determine an identity answer.
struct IdentitySource {
  path: PathBuf,
  file: File,
  metadata: Metadata,
  precompressed: bool,
  vary_accept_encoding: bool,
}

/// The identity answer of the events file, from the handle and fstat that the handler opened for it.
pub(super) fn identity_answer(
  path: &Path,
  file: File,
  metadata: Metadata,
  headers: &HeaderMap,
) -> StoreResult<Response> {
  let source = identity_source(path, file, metadata, headers)?;
  identity_response(&source, headers)
}

/// The identity answer of the events file, computed on a blocking thread from the handler's handle and fstat.
pub(super) async fn serve_identity(
  path: PathBuf,
  file: File,
  metadata: Metadata,
  headers: HeaderMap,
) -> Response {
  let result =
    tokio::task::spawn_blocking(move || identity_answer(&path, file, metadata, &headers)).await;
  match result {
    Ok(Ok(response)) => response,
    Ok(Err(error)) => store_error(error),
    Err(error) => store_error(StoreError::new(error.to_string())),
  }
}

/// The file an identity answer sends. A range names the events file even when the request accepts brotli. Otherwise a
/// regular `.br` sibling serves when requested, with its own handle and fstat.
fn identity_source(
  path: &Path,
  file: File,
  metadata: Metadata,
  headers: &HeaderMap,
) -> StoreResult<IdentitySource> {
  if !accepts_brotli(headers) {
    return Ok(IdentitySource {
      path: path.to_path_buf(),
      file,
      metadata,
      precompressed: false,
      vary_accept_encoding: false,
    });
  }
  let brotli = brotli_path(path);
  if headers.contains_key(&header::RANGE) {
    let vary_accept_encoding = match std::fs::metadata(&brotli) {
      Ok(_) => true,
      Err(error) if error.kind() == ErrorKind::NotFound => false,
      Err(error) => return Err(path_error(&brotli, error)),
    };
    return Ok(IdentitySource {
      path: path.to_path_buf(),
      file,
      metadata,
      precompressed: false,
      vary_accept_encoding,
    });
  }
  let sibling = match File::open(&brotli) {
    Ok(sibling) => sibling,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Ok(IdentitySource {
        path: path.to_path_buf(),
        file,
        metadata,
        precompressed: false,
        vary_accept_encoding: false,
      });
    }
    Err(error) => return Err(path_error(&brotli, error)),
  };
  let sibling_metadata = sibling.metadata().map_err(|error| path_error(&brotli, error))?;
  if sibling_metadata.is_file() {
    Ok(IdentitySource {
      path: brotli,
      file: sibling,
      metadata: sibling_metadata,
      precompressed: true,
      vary_accept_encoding: true,
    })
  } else {
    Ok(IdentitySource {
      path: path.to_path_buf(),
      file,
      metadata,
      precompressed: false,
      vary_accept_encoding: true,
    })
  }
}

/// The `.br` sibling path of the events file.
fn brotli_path(path: &Path) -> PathBuf {
  let mut brotli = path.as_os_str().to_os_string();
  brotli.push(".br");
  PathBuf::from(brotli)
}

/// The `.br` sibling of the events file, when a regular file holds it. A request that accepts brotli takes its bytes.
pub(super) fn brotli_sibling(path: &Path) -> StoreResult<Option<PathBuf>> {
  let brotli = brotli_path(path);
  match std::fs::metadata(&brotli) {
    Ok(metadata) => Ok(metadata.is_file().then_some(brotli)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(path_error(&brotli, error)),
  }
}

/// Whether the request's `Accept-Encoding` names `br`.
fn accepts_brotli(headers: &HeaderMap) -> bool {
  header_text(headers, &header::ACCEPT_ENCODING)
    .split(',')
    .any(|coding| coding.split(';').next().is_some_and(|name| name.trim() == "br"))
}

/// The identity answer of the selected file. Revalidation uses the fstat before any body read. An active range takes
/// its bytes from the body memo when it holds this fstat, and otherwise reads each requested range from the same
/// handle. A whole-file response reuses the body memo for this fstat.
fn identity_response(source: &IdentitySource, headers: &HeaderMap) -> StoreResult<Response> {
  let tag = file_identity_etag(&source.metadata, source.precompressed);
  let mtime = timefmt::float_seconds(source.metadata.mtime(), source.metadata.mtime_nsec());
  let last_modified = timefmt::http_date(mtime.floor() as i64);
  if is_not_modified(headers, &tag, &last_modified) {
    let mut response = Response::builder()
      .status(StatusCode::NOT_MODIFIED)
      .header(header::ETAG, &tag)
      .body(Body::empty())
      .expect("a 304 response builds");
    apply_vary(&mut response, source);
    return Ok(response);
  }

  let range = headers.get(&header::RANGE).map(|_| header_text(headers, &header::RANGE));
  let if_range = headers.get(&header::IF_RANGE).map(|_| header_text(headers, &header::IF_RANGE));
  let use_range = match (&range, &if_range) {
    (None, _) => false,
    (Some(_), None) => true,
    (Some(_), Some(if_range)) => *if_range == last_modified || *if_range == tag,
  };
  if use_range {
    let range = range.as_deref().expect("use_range implies a Range header");
    let ranges = match parse_range_header(range, source.metadata.size()) {
      Ok(ranges) => ranges,
      Err(RangeError::Malformed(message)) => {
        return Ok(charliebot_compat::responses::plain_text(StatusCode::BAD_REQUEST, message));
      }
      Err(RangeError::NotSatisfiable) => {
        let mut response = Response::builder()
          .status(StatusCode::RANGE_NOT_SATISFIABLE)
          .header(header::CONTENT_RANGE, unsatisfiable_content_range(source.metadata.size()))
          .header(header::CONTENT_LENGTH, 0)
          .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
          .body(Body::empty())
          .expect("a 416 response builds");
        apply_vary(&mut response, source);
        return Ok(response);
      }
    };
    let parts = range_parts(source, &ranges)?;
    return Ok(range_response(source, &ranges, &parts));
  }

  let bytes = identity_body(source)?;
  let mut builder =
    identity_headers(source, StatusCode::OK, source.metadata.size(), &tag, &last_modified)
      .header(header::CONTENT_TYPE, EVENTS_MEDIA_TYPE);
  if source.precompressed {
    builder = builder.header(header::CONTENT_ENCODING, "br");
  }
  Ok(builder.body(Body::from(bytes)).expect("an events identity response builds"))
}

/// Whether the request's validators name the selected file's fstat.
fn is_not_modified(headers: &HeaderMap, tag: &str, last_modified: &str) -> bool {
  let if_none_match = header_text(headers, &header::IF_NONE_MATCH);
  if !if_none_match.is_empty() {
    return names_tag(&if_none_match, tag);
  }
  if headers.get(&header::IF_MODIFIED_SINCE).is_none() {
    return false;
  }
  match (
    parse_http_date(&header_text(headers, &header::IF_MODIFIED_SINCE)),
    parse_http_date(last_modified),
  ) {
    (Some(since), Some(modified)) => since >= modified,
    (None, _) | (_, None) => false,
  }
}

/// The whole-file body for this file identity, read through the fstat handle on a memo miss.
fn identity_body(source: &IdentitySource) -> StoreResult<Bytes> {
  let key = file_identity(&source.path, &source.metadata);
  if let Some(bytes) =
    FILE_BODY_MEMO.lock().expect("the events file body memo mutex is not poisoned").get(&key)
  {
    return Ok(bytes);
  }
  let (bytes, _) = read_fstat(&source.path, &source.file, &source.metadata, source.precompressed)?;
  FILE_BODY_MEMO
    .lock()
    .expect("the events file body memo mutex is not poisoned")
    .store(key, bytes.clone());
  Ok(bytes)
}

/// The bytes of each requested range, each within the fstat's size: parse_range_header checked every range against that
/// size. A memo hit slices the whole body the memo holds for this fstat. On a miss, each range is read from the handle
/// at its offset, and those partial reads stay out of the memo.
fn range_parts(source: &IdentitySource, ranges: &[(u64, u64)]) -> StoreResult<Vec<Bytes>> {
  let size = source.metadata.size();
  let key = file_identity(&source.path, &source.metadata);
  let memoized =
    FILE_BODY_MEMO.lock().expect("the events file body memo mutex is not poisoned").get(&key);
  let mut parts = Vec::with_capacity(ranges.len());
  for &(start, end) in ranges {
    let part = match &memoized {
      Some(bytes) => bytes.slice(start as usize..end as usize),
      None => read_range(&source.path, &source.file, size, start, end)?,
    };
    parts.push(part);
  }
  Ok(parts)
}

/// The response headers shared by complete and partial representations of this file identity. Each caller sets the
/// Content-Type, since the multipart form names its own, and a builder appends every value it is given.
fn identity_headers(
  source: &IdentitySource,
  status: StatusCode,
  content_length: u64,
  tag: &str,
  last_modified: &str,
) -> Builder {
  let builder = Response::builder()
    .status(status)
    .header(header::ACCEPT_RANGES, "bytes")
    .header(header::CONTENT_LENGTH, content_length)
    .header(header::LAST_MODIFIED, last_modified)
    .header(header::ETAG, tag);
  if source.vary_accept_encoding { builder.header(header::VARY, ACCEPT_ENCODING) } else { builder }
}

/// The requested ranges, with `parts` holding each range's bytes, in the static file responder's single and multipart
/// response shapes. The parts are identity bytes of the file, so the answers carry [`HandlerNegotiated`]: the transport
/// leaves them as they are, even for a client that also takes brotli.
fn range_response(source: &IdentitySource, ranges: &[(u64, u64)], parts: &[Bytes]) -> Response {
  let tag = file_identity_etag(&source.metadata, source.precompressed);
  let mtime = timefmt::float_seconds(source.metadata.mtime(), source.metadata.mtime_nsec());
  let last_modified = timefmt::http_date(mtime.floor() as i64);
  if let ([(start, end)], [part]) = (ranges, parts) {
    let (start, end) = (*start, *end);
    let builder =
      identity_headers(source, StatusCode::PARTIAL_CONTENT, end - start, &tag, &last_modified)
        .header(header::CONTENT_TYPE, EVENTS_MEDIA_TYPE)
        .header(header::CONTENT_RANGE, content_range(start, end, source.metadata.size()))
        .extension(HandlerNegotiated);
    return builder.body(Body::from(part.clone())).expect("a 206 response builds");
  }

  let framing = match MultipartByteranges::new() {
    Ok(framing) => framing,
    Err(response) => return *response,
  };
  let mut body = Vec::new();
  let range_parts = ranges.iter().zip(parts);
  for (&(start, end), part) in range_parts {
    body.extend_from_slice(
      framing.part_head(EVENTS_MEDIA_TYPE, start, end, source.metadata.size()).as_bytes(),
    );
    body.extend_from_slice(part);
    body.extend_from_slice(b"\r\n");
  }
  body.extend_from_slice(framing.close().as_bytes());
  let length = body.len() as u64;
  let mut response =
    identity_headers(source, StatusCode::PARTIAL_CONTENT, length, &tag, &last_modified)
      .header(header::CONTENT_TYPE, framing.content_type())
      .extension(HandlerNegotiated)
      .body(Body::from(body))
      .expect("a multipart response builds");
  apply_vary(&mut response, source);
  response
}

/// Apply the content-coding variation to responses that carry the selected file's validators.
fn apply_vary(response: &mut Response, source: &IdentitySource) {
  if source.vary_accept_encoding {
    response.headers_mut().insert(header::VARY, HeaderValue::from_static(ACCEPT_ENCODING));
  }
}

/// Whether an `If-None-Match` list names `tag`. A weak form of a tag names the same version as its strong form.
fn names_tag(if_none_match: &str, tag: &str) -> bool {
  if_none_match.split(',').any(|candidate| candidate.trim().trim_start_matches("W/") == tag)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::{Read, Write};
  use std::os::unix::fs::MetadataExt;
  use std::path::Path;

  use axum::body::to_bytes;
  use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
  use charliebot_compat::compression::{CompressedEncoding, HandlerNegotiated, coded_entity_tag};
  use charliebot_compat::static_files::file_identity_etag;
  use charliebot_core::headers::ACCEPT_ENCODING;
  use charliebot_core::timefmt;
  use flate2::read::GzDecoder;

  use super::{identity_answer, identity_response, identity_source};
  use crate::detail::events_read::BYTES_READ;
  use crate::detail::negotiation::{compress_file, events_compressed_response};

  fn append(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new()
      .append(true)
      .open(path)
      .and_then(|mut file| file.write_all(bytes))
      .expect("a second handle appends");
  }

  fn accepting(value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
    headers
  }

  /// An events file that grows after its fstat answers every form at the fstat's size, under the fstat's tag.
  #[tokio::test]
  async fn an_append_after_the_fstat_leaves_each_events_answer_at_the_fstat_size() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    let text = b"{\"type\":\"user\"}\n";
    fs::write(&path, text).expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    append(&path, b"{\"type\":\"assistant\"}\n");
    let identity_tag = file_identity_etag(&metadata, false);

    for coding in [CompressedEncoding::Gzip, CompressedEncoding::Zstd, CompressedEncoding::Brotli] {
      let body = compress_file(&path, &file, &metadata, coding).expect("the coded form builds");
      let decoded = match coding {
        CompressedEncoding::Gzip => {
          let mut decoded = Vec::new();
          GzDecoder::new(&body[..]).read_to_end(&mut decoded).expect("the gzip form decodes");
          decoded
        }
        CompressedEncoding::Zstd => zstd::decode_all(&body[..]).expect("the zstd form decodes"),
        CompressedEncoding::Brotli => {
          let mut decoded = Vec::new();
          brotli::BrotliDecompress(&mut &body[..], &mut decoded).expect("the brotli form decodes");
          decoded
        }
      };
      assert_eq!(decoded.len() as u64, metadata.size(), "the coded body holds the fstat's size");
      assert_eq!(decoded, text);
      let response = events_compressed_response(body, coding, &identity_tag);
      assert_eq!(
        response.headers()[header::ETAG],
        coded_entity_tag(&identity_tag, coding).as_str()
      );
    }

    let response = identity_answer(&path, file, metadata, &HeaderMap::new())
      .expect("the identity answer builds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::ETAG], identity_tag.as_str());
    assert_eq!(response.headers()[header::CONTENT_LENGTH], text.len().to_string().as_str());
    let served =
      to_bytes(response.into_body(), usize::MAX).await.expect("the identity body is read");
    assert_eq!(served.as_ref(), text, "the identity body holds the fstat's size");
  }

  /// An events file that shrinks after its fstat fails each answer with its cause, and no answer goes out.
  #[tokio::test]
  async fn an_events_file_shorter_than_its_fstat_fails_each_answer() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    fs::write(&path, b"{\"type\":\"user\"}\n").expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    fs::OpenOptions::new()
      .write(true)
      .open(&path)
      .and_then(|shrunk| shrunk.set_len(0))
      .expect("a second handle shrinks the events file");

    let Err(error) = compress_file(&path, &file, &metadata, CompressedEncoding::Gzip) else {
      panic!("a read shorter than the fstat's size is an error");
    };
    assert!(
      error.to_string().contains("the file holds 0 bytes"),
      "the error names the cause: {error}"
    );

    let Err(error) = identity_answer(&path, file, metadata, &HeaderMap::new()) else {
      panic!("a read shorter than the fstat's size fails the identity answer");
    };
    assert!(
      error.to_string().contains("the file holds 0 bytes"),
      "the error names the cause: {error}"
    );
  }

  /// With a `.br` sibling present, a brotli request gets the sibling's bytes under the sibling's own fstat tag. A
  /// request that does not accept brotli gets the events file.
  #[tokio::test]
  async fn an_identity_answer_serves_the_sibling_from_its_own_fstat() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    let sibling = dir.path().join("chat_events.jsonl.br");
    fs::write(&path, b"{\"type\":\"user\"}\n").expect("the events file is written");
    let sibling_bytes = b"sibling bytes\n";
    fs::write(&sibling, sibling_bytes).expect("the sibling is written");

    let plain = fs::File::open(&path).expect("the events file opens");
    let plain_metadata = plain.metadata().expect("the events file has an fstat");
    let plain_source = identity_source(&path, plain, plain_metadata, &HeaderMap::new())
      .expect("the events file is the source");
    assert!(
      !plain_source.precompressed,
      "a request that does not accept brotli gets the events file"
    );

    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let events_tag = file_identity_etag(&metadata, false);
    let accept = accepting("br");
    let sibling_source =
      identity_source(&path, file, metadata, &accept).expect("the sibling is the source");
    assert!(sibling_source.precompressed, "a brotli request takes the sibling");
    let sibling_tag = file_identity_etag(&sibling_source.metadata, true);
    assert_ne!(sibling_tag, events_tag, "the sibling's tag names its own version");
    append(&sibling, b"appended after the fstat\n");

    let response = identity_response(&sibling_source, &accept).expect("the sibling answer builds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_ENCODING], "br");
    assert_eq!(response.headers()[header::ETAG], sibling_tag.as_str());
    assert_eq!(
      response.headers()[header::CONTENT_LENGTH],
      sibling_bytes.len().to_string().as_str()
    );
    let served =
      to_bytes(response.into_body(), usize::MAX).await.expect("the sibling body is read");
    assert_eq!(served.as_ref(), sibling_bytes, "the sibling's bytes, not the appended ones");
  }

  /// A revalidation that names the identity tag gets `304` with no body.
  #[tokio::test]
  async fn a_revalidation_of_the_identity_answer_gets_304_with_no_body() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    fs::write(&path, b"{\"type\":\"user\"}\n").expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let tag = file_identity_etag(&metadata, false);
    let mut headers = HeaderMap::new();
    headers
      .insert(header::IF_NONE_MATCH, HeaderValue::from_str(&tag).expect("a tag is a header value"));

    let response =
      identity_answer(&path, file, metadata, &headers).expect("the revalidation answers");
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers()[header::ETAG], tag.as_str());
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the 304 body is read");
    assert!(body.is_empty(), "a 304 carries no body");
  }

  /// Identity range answers use the base single, suffix, unsatisfiable and multipart shapes from the fstat handle.
  #[tokio::test]
  async fn identity_range_answers_match_the_base_shapes_and_skip_the_brotli_sibling() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    let sibling = dir.path().join("chat_events.jsonl.br");
    fs::write(&path, b"abcdefgh").expect("the events file is written");
    fs::write(sibling, b"brotli bytes").expect("the sibling is written");

    let mut headers = accepting("br");
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=1-1"));
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let response =
      identity_answer(&path, file, metadata, &headers).expect("the single range answers");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 1-1/8");
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert!(
      response.extensions().get::<HandlerNegotiated>().is_some(),
      "the transport passes the identity range"
    );
    assert_eq!(response.headers()[header::VARY], ACCEPT_ENCODING);
    let body =
      to_bytes(response.into_body(), usize::MAX).await.expect("the single range body is read");
    assert_eq!(body.as_ref(), b"b", "the range comes from the events handle, not the sibling");

    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=-2"));
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let response =
      identity_answer(&path, file, metadata, &headers).expect("the suffix range answers");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 6-7/8");
    let body =
      to_bytes(response.into_body(), usize::MAX).await.expect("the suffix range body is read");
    assert_eq!(body.as_ref(), b"gh");

    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=10-"));
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let response =
      identity_answer(&path, file, metadata, &headers).expect("the unsatisfiable range answers");
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */8");
    assert!(response.headers().get(header::ACCEPT_RANGES).is_none());
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the 416 body is read");
    assert!(body.is_empty());

    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-1,6-7"));
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let response =
      identity_answer(&path, file, metadata, &headers).expect("the multipart range answers");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(
      response.extensions().get::<HandlerNegotiated>().is_some(),
      "the transport passes the multipart range"
    );
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    let content_type =
      response.headers()[header::CONTENT_TYPE].to_str().expect("a content type is text");
    let boundary = content_type
      .strip_prefix("multipart/byteranges; boundary=")
      .expect("a multipart boundary")
      .to_owned();
    let content_length = response.headers()[header::CONTENT_LENGTH].clone();
    let body =
      to_bytes(response.into_body(), usize::MAX).await.expect("the multipart body is read");
    let expected = format!(
      "--{boundary}\r\nContent-Type: application/x-ndjson\r\nContent-Range: bytes 0-1/8\r\n\r\nab\r\n\
       --{boundary}\r\nContent-Type: application/x-ndjson\r\nContent-Range: bytes 6-7/8\r\n\r\ngh\r\n\
       --{boundary}--"
    );
    assert_eq!(body.as_ref(), expected.as_bytes());
    assert_eq!(content_length, body.len().to_string().as_str());
  }

  /// A full read that accepts brotli gets `Vary` when a directory named `.br` sits beside the events file, and the same
  /// status and body as without the directory. A directory is not a regular file, so the events file is served.
  #[tokio::test]
  async fn a_full_read_with_a_directory_brotli_sibling_sets_vary_as_base_does() {
    let text = b"{\"type\":\"user\"}\n";
    let answer = |dir: &Path| {
      let path = dir.join("chat_events.jsonl");
      let file = fs::File::open(&path).expect("the events file opens");
      let metadata = file.metadata().expect("the events file has an fstat");
      identity_answer(&path, file, metadata, &accepting("br")).expect("the full read answers")
    };

    let plain_dir = tempfile::tempdir().expect("a scratch directory for the events file");
    fs::write(plain_dir.path().join("chat_events.jsonl"), text)
      .expect("the events file is written");
    let plain = answer(plain_dir.path());

    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    fs::write(dir.path().join("chat_events.jsonl"), text).expect("the events file is written");
    fs::create_dir(dir.path().join("chat_events.jsonl.br"))
      .expect("the directory sibling is created");
    let response = answer(dir.path());

    assert_eq!(response.status(), plain.status());
    assert_eq!(response.headers()[header::VARY], ACCEPT_ENCODING);
    let served = to_bytes(response.into_body(), usize::MAX).await.expect("the full body is read");
    let expected = to_bytes(plain.into_body(), usize::MAX).await.expect("the full body is read");
    assert_eq!(served, expected);
  }

  /// A single range reads only its own bytes from the events handle, so a 5-byte range of a 37-byte file reads 5 bytes.
  #[tokio::test]
  async fn a_range_request_reads_only_its_requested_bytes_from_the_handle() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    let text = b"{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n";
    fs::write(&path, text).expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=2-6"));

    BYTES_READ.with(|count| count.set(0));
    let response = identity_answer(&path, file, metadata, &headers).expect("the range answers");
    assert_eq!(BYTES_READ.with(|count| count.get()), 5, "the range reads its 5 bytes and no more");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the range body is read");
    assert_eq!(body.as_ref(), &text[2..7]);
  }

  /// A Range inside the bytes that a shrunk events file still holds fails with the path, since the fstat named more
  /// bytes than the file holds.
  #[test]
  fn a_range_over_an_events_file_shrunk_after_its_fstat_fails_with_its_path() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    fs::write(&path, b"{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n")
      .expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    fs::OpenOptions::new()
      .write(true)
      .open(&path)
      .and_then(|shrunk| shrunk.set_len(16))
      .expect("a second handle shrinks the events file");
    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=2-6"));

    let Err(error) = identity_answer(&path, file, metadata, &headers) else {
      panic!(
        "a range over a file shorter than its fstat fails the answer instead of answering 206"
      );
    };
    let named = path.to_str().expect("the scratch path is UTF-8");
    assert!(error.to_string().contains(named), "the error names the path: {error}");
  }

  /// A Range answered from the body memo slices the memoized body of its fstat and reads no bytes from the file.
  #[tokio::test]
  async fn a_range_answered_from_the_body_memo_reads_no_bytes() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    let text = b"{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n";
    fs::write(&path, text).expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let whole = identity_answer(
      &path,
      file.try_clone().expect("the events file handle clones"),
      metadata.clone(),
      &HeaderMap::new(),
    )
    .expect("the whole-file answer builds");
    let body = to_bytes(whole.into_body(), usize::MAX).await.expect("the whole-file body is read");
    assert_eq!(body.as_ref(), text);

    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=2-6"));
    BYTES_READ.with(|count| count.set(0));
    let response = identity_answer(&path, file, metadata, &headers).expect("the range answers");
    assert_eq!(
      BYTES_READ.with(|count| count.get()),
      0,
      "the memoized body serves the range with no file read"
    );
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let range = to_bytes(response.into_body(), usize::MAX).await.expect("the range body is read");
    assert_eq!(range.as_ref(), &text[2..7]);
  }

  /// A Range whose `.br` sibling stat fails with an error other than not-found fails with the sibling's path. The
  /// events file name is 255 bytes, so the 258-byte sibling name is past NAME_MAX and its stat fails with ENAMETOOLONG.
  #[test]
  fn a_range_fails_when_the_brotli_sibling_stat_fails_for_a_reason_other_than_not_found() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("e".repeat(255));
    fs::write(&path, b"{\"type\":\"user\"}\n").expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let mut headers = accepting("br");
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-3"));

    let Err(error) = identity_answer(&path, file, metadata, &headers) else {
      panic!("a sibling stat that fails other than not-found fails the range answer");
    };
    let sibling = format!("{}.br", path.display());
    assert!(
      error.to_string().starts_with(sibling.as_str()),
      "the error names the sibling path: {error}"
    );
  }

  /// If-Modified-Since uses the fstat's Last-Modified value and returns before reading a changed, shorter file.
  #[tokio::test]
  async fn an_if_modified_since_revalidation_uses_the_fstat_and_reads_no_body() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    fs::write(&path, b"events before revalidation\n").expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let last_modified = timefmt::http_date(
      timefmt::float_seconds(metadata.mtime(), metadata.mtime_nsec()).floor() as i64,
    );
    fs::OpenOptions::new()
      .write(true)
      .open(&path)
      .and_then(|shrunk| shrunk.set_len(0))
      .expect("a second handle shrinks the events file");
    let mut headers = HeaderMap::new();
    headers.insert(
      header::IF_MODIFIED_SINCE,
      HeaderValue::from_str(&last_modified).expect("an HTTP date is a header"),
    );

    let response =
      identity_answer(&path, file, metadata, &headers).expect("the revalidation answers");
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the 304 body is read");
    assert!(body.is_empty(), "the 304 check runs before the body read");
  }

  /// A repeat identity answer with the same fstat reuses its memoized body without reading the file again.
  #[tokio::test]
  async fn an_identity_answer_reuses_file_body_memo_for_the_fstat_identity() {
    let dir = tempfile::tempdir().expect("a scratch directory for the events file");
    let path = dir.path().join("chat_events.jsonl");
    let text = b"the memoized events body\n";
    fs::write(&path, text).expect("the events file is written");
    let file = fs::File::open(&path).expect("the events file opens");
    let metadata = file.metadata().expect("the events file has an fstat");
    let first = identity_answer(
      &path,
      file.try_clone().expect("the events file handle clones"),
      metadata.clone(),
      &HeaderMap::new(),
    )
    .expect("the first identity answer builds");
    let body = to_bytes(first.into_body(), usize::MAX).await.expect("the first body is read");
    assert_eq!(body.as_ref(), text);
    fs::OpenOptions::new()
      .write(true)
      .open(&path)
      .and_then(|shrunk| shrunk.set_len(0))
      .expect("a second handle shrinks the events file");

    let second = identity_answer(&path, file, metadata, &HeaderMap::new())
      .expect("the cached identity answer builds");
    let body = to_bytes(second.into_body(), usize::MAX).await.expect("the cached body is read");
    assert_eq!(body.as_ref(), text);
  }
}
