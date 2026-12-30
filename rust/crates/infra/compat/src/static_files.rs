//! Serving a directory of files: static file responses with validators, ranges and content-type guessing.
//!
//! A served file carries the content type the MIME table guesses, `accept-ranges`, `content-length`, `last-modified`
//! and an `etag`. A directory of bundled assets (`StaticDirectory::bundled`) tags each file with the md5 of the bytes
//! it carries. A release that rewrites a file with the same bytes keeps the tag. Any other directory tags a file
//! with the md5 of its mtime and size, which reads no body. A matching `If-None-Match` or a newer `If-Modified-Since`
//! answers 304, and a `Range` header answers 206, 400 or 416. The directory is checked per request until the check
//! first passes, so a directory that appears later serves without a restart. A missing one answers 500.

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_core::{int_text, paths, posix_path, text_repr, timefmt};
use futures_util::stream;
use http::response::Builder;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use md5::{Digest, Md5};

use crate::body_memo::BodyMemo;
use crate::headers::header_text;
use crate::mimetypes::{self, MimeTypes};
use crate::mimetypes_table::TEXT_PLAIN;
use crate::responses;

/// A body at least this long goes out in more than one message.
const CHUNK_SIZE: usize = 64 * 1024;

/// One file's identity beside the path its bytes were read from.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct FileBodyKey {
  path: PathBuf,
  mtime_ns: i128,
  size: u64,
}

/// How many whole-file bodies a body memo holds.
pub const FILE_BODY_MEMO_ENTRIES: usize = 64;

/// The largest body a body memo holds. A larger file is read and sent without being kept.
pub const FILE_BODY_MEMO_MAX_BYTES: usize = 256 * 1024;

/// The whole-file bodies served recently. A page load asks for the same few static files, and every request read its
/// file again. The read, its allocation and the body's message list cost more than the metadata read the request
/// already made. The key holds the file's path and the `(mtime, size)` identity its ETag is built from, so a file that
/// moved is read again on the next request.
static FILE_BODY_MEMO: LazyLock<Mutex<BodyMemo<FileBodyKey>>> =
  LazyLock::new(|| Mutex::new(BodyMemo::new(FILE_BODY_MEMO_ENTRIES, FILE_BODY_MEMO_MAX_BYTES)));

/// How many file tags the memo holds before it starts again. A tag costs one read of its file, once per identity.
const ETAG_MEMO_ENTRIES: usize = 4096;

/// The content tag of each file identity read so far, so a request reads its file's bytes only once per identity.
static ETAG_MEMO: LazyLock<Mutex<HashMap<FileBodyKey, String>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

/// The canonical path of each served directory, resolved the first time a request serves from it.
///
/// A mount's path is fixed while it serves, so resolving it per request walked every component of the home's path
/// for no new answer. A symlinked mount can be retargeted (a release switch moves the link), so a containment check
/// that fails resolves the mount again before refusing.
static RESOLVED_DIRECTORIES: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

/// The mount's canonical path, from the memo or resolved and kept.
fn resolved_directory(path: &Path) -> PathBuf {
  let mut memo =
    RESOLVED_DIRECTORIES.lock().expect("the static directory memo mutex is not poisoned");
  if let Some(resolved) = memo.get(path) {
    return resolved.clone();
  }
  let resolved = paths::realpath(path);
  memo.insert(path.to_path_buf(), resolved.clone());
  resolved
}

/// Resolve the mount's canonical path again and replace the memo's answer for a mount whose path moved.
fn reresolved_directory(path: &Path) -> PathBuf {
  let resolved = paths::realpath(path);
  RESOLVED_DIRECTORIES
    .lock()
    .expect("the static directory memo mutex is not poisoned")
    .insert(path.to_path_buf(), resolved.clone());
  resolved
}

/// How a served file's ETag is built.
#[derive(Clone, Copy)]
enum EtagSource {
  /// The md5 of the file's mtime and size: no body is read, and a rewrite of the file changes the tag.
  Identity,
  /// The md5 of the file's bytes: a rewrite with the same bytes keeps the tag, at one read per file identity.
  Bytes,
}

/// One served directory.
pub struct StaticDirectory {
  /// The served directory as the caller names it (unresolved).
  path: PathBuf,
  /// How this directory's files are tagged.
  etag: EtagSource,
  /// Whether the directory check has passed once.
  checked: AtomicBool,
}

impl StaticDirectory {
  /// A directory of user data, whose files are tagged from their mtime and size.
  pub fn new(path: PathBuf) -> StaticDirectory {
    StaticDirectory { path, etag: EtagSource::Identity, checked: AtomicBool::new(false) }
  }

  /// A directory of bundled assets, whose files are tagged from their bytes.
  pub fn bundled(path: PathBuf) -> StaticDirectory {
    StaticDirectory { path, etag: EtagSource::Bytes, checked: AtomicBool::new(false) }
  }

  /// The served directory as the caller named it.
  pub fn path(&self) -> &Path {
    &self.path
  }
}

/// Serve `route_path` (the decoded path below the directory, starting with `/`).
pub fn serve(
  served: &StaticDirectory,
  mime_types: &MimeTypes,
  route_path: &str,
  method: &Method,
  headers: &HeaderMap,
) -> Response {
  if !served.checked.load(Ordering::Acquire) {
    if let Some(failure) = directory_failure(&served.path) {
      return failure;
    }
    served.checked.store(true, Ordering::Release);
  }
  if method != Method::GET && method != Method::HEAD {
    return responses::http_exception(StatusCode::METHOD_NOT_ALLOWED);
  }
  let relative = posix_path::normpath(route_path.trim_start_matches('/'));
  let full_path = paths::realpath(&served.path.join(&relative));
  if !paths::is_within(&full_path, &resolved_directory(&served.path))
    && !paths::is_within(&full_path, &reresolved_directory(&served.path))
  {
    return responses::http_exception(StatusCode::NOT_FOUND);
  }
  let metadata = match std::fs::metadata(&full_path) {
    Ok(metadata) => metadata,
    Err(error) => {
      return match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidFilename => {
          responses::http_exception(StatusCode::NOT_FOUND)
        }
        ErrorKind::InvalidInput => responses::http_exception(StatusCode::NOT_FOUND),
        ErrorKind::PermissionDenied => responses::http_exception(StatusCode::UNAUTHORIZED),
        _ => responses::internal_error("OSError", format!("{}: {error}", full_path.display())),
      };
    }
  };
  if !metadata.is_file() {
    return responses::http_exception(StatusCode::NOT_FOUND);
  }
  file_response(&full_path, &metadata, mime_types, served.etag, method, headers)
}

/// One file's bytes held in memory, with the content tag a bundled directory gives those bytes.
#[derive(Clone)]
pub struct HeldFile {
  pub bytes: Bytes,
  etag: String,
}

impl HeldFile {
  pub fn new(bytes: Bytes) -> HeldFile {
    let etag = format!("\"{:x}\"", Md5::digest(&bytes));
    HeldFile { bytes, etag }
  }
}

/// Serve a file held in memory under `name`, with its `.br` sibling when there is one, as [`serve`] serves a bundled
/// file: the same type, tag, `304`, `HEAD` and brotli answers. It names no modification time and takes no `Range`.
pub fn serve_held(
  name: &Path,
  plain: &HeldFile,
  brotli: Option<&HeldFile>,
  mime_types: &MimeTypes,
  method: &Method,
  headers: &HeaderMap,
) -> Response {
  let coded = brotli.filter(|_| accepts_brotli(headers) && !headers.contains_key(header::RANGE));
  let (file, name) = match coded {
    Some(file) => (file, brotli_path(name)),
    None => (plain, name.to_path_buf()),
  };
  let guessed = mime_types.guess_type(&paths::display(&name)).unwrap_or(TEXT_PLAIN);
  let file_headers = FileHeaders {
    content_type: mimetypes::with_utf8_charset(guessed),
    size: file.bytes.len() as u64,
    last_modified: None,
    etag: file.etag.clone(),
    content_encoding: coded.map(|_| "br"),
    vary_accept_encoding: brotli.is_some(),
  };
  if is_not_modified(&file_headers, headers) {
    return not_modified(&file_headers);
  }
  let body =
    if method == Method::HEAD { Body::empty() } else { streamed_body(file.bytes.clone(), true) };
  let mut response = file_headers
    .apply(Response::builder().status(StatusCode::OK))
    .body(body)
    .expect("a file response builds");
  file_headers.apply_vary(&mut response);
  response
}

fn not_modified(file_headers: &FileHeaders) -> Response {
  let mut response = Response::builder()
    .status(StatusCode::NOT_MODIFIED)
    .header(header::ETAG, &file_headers.etag)
    .body(Body::empty())
    .expect("a 304 response builds");
  file_headers.apply_vary(&mut response);
  response
}

/// Whether the request's `Accept-Encoding` names `br`.
pub fn accepts_brotli(headers: &HeaderMap) -> bool {
  header_text(headers, &header::ACCEPT_ENCODING)
    .split(',')
    .any(|name| name.trim().split(';').next().is_some_and(|name| name.trim() == "br"))
}

/// What a file's name gains in the name of its brotli sibling.
pub const BROTLI_SUFFIX: &str = ".br";

/// The path of the `.br` sibling of `path`, whether or not a file is there.
pub fn brotli_path(path: &Path) -> PathBuf {
  let mut brotli = path.as_os_str().to_os_string();
  brotli.push(BROTLI_SUFFIX);
  PathBuf::from(brotli)
}

/// The 500 a mount answers while its directory is missing or not a directory.
fn directory_failure(directory: &Path) -> Option<Response> {
  match std::fs::metadata(directory) {
    Ok(metadata) if metadata.is_dir() => None,
    Ok(_) => Some(responses::internal_error(
      "RuntimeError",
      format!("StaticFiles path '{}' is not a directory.", directory.display()),
    )),
    Err(error) if error.kind() == ErrorKind::NotFound => Some(responses::internal_error(
      "RuntimeError",
      format!("StaticFiles directory '{}' does not exist.", directory.display()),
    )),
    Err(error) => {
      Some(responses::internal_error("OSError", format!("{}: {error}", directory.display())))
    }
  }
}

/// The validators and type headers of one file, in `FileResponse`'s order.
struct FileHeaders {
  content_type: String,
  size: u64,
  /// `None` for a file held in memory, which has no file time.
  last_modified: Option<String>,
  etag: String,
  /// The transport encoding the body carries, `Some` for a precompressed form.
  content_encoding: Option<&'static str>,
  vary_accept_encoding: bool,
}

impl FileHeaders {
  fn of(
    path: &Path,
    metadata: &Metadata,
    mime_types: &MimeTypes,
    content_encoding: Option<&'static str>,
    etag_source: EtagSource,
  ) -> std::io::Result<FileHeaders> {
    let guessed = mime_types.guess_type(&paths::display(path)).unwrap_or(TEXT_PLAIN);
    let content_type = mimetypes::with_utf8_charset(guessed);
    let mtime = timefmt::float_seconds(metadata.mtime(), metadata.mtime_nsec());
    let etag = match etag_source {
      EtagSource::Identity => file_identity_etag(metadata, content_encoding.is_some()),
      EtagSource::Bytes => content_etag(path, metadata)?,
    };
    Ok(FileHeaders {
      content_type,
      size: metadata.size(),
      last_modified: Some(timefmt::http_date(mtime.floor() as i64)),
      etag,
      content_encoding,
      vary_accept_encoding: false,
    })
  }

  fn apply(&self, builder: Builder) -> Builder {
    let mut builder = builder
      .header(header::CONTENT_TYPE, &self.content_type)
      .header(header::CONTENT_LENGTH, self.size)
      .header(header::ETAG, &self.etag);
    if let Some(last_modified) = &self.last_modified {
      builder =
        builder.header(header::ACCEPT_RANGES, "bytes").header(header::LAST_MODIFIED, last_modified);
    }
    if let Some(encoding) = self.content_encoding {
      builder.header(header::CONTENT_ENCODING, encoding)
    } else {
      builder
    }
  }

  fn apply_vary(&self, response: &mut Response) {
    if self.vary_accept_encoding {
      response.headers_mut().insert(header::VARY, HeaderValue::from_static(ACCEPT_ENCODING));
    }
  }
}

/// The file a request serves and how: a request that accepts brotli serves a file's `.br` sibling when
/// one sits beside it. The wire bytes match what the CDN the file replaced served. The sibling's own
/// validators name the encoding. A ranged request reads the plain file: a byte range names the decoded
/// form. `vary` is true when the sibling exists, so every encoding of the file names `Vary`.
fn precompressed(
  path: &Path,
  metadata: &Metadata,
  headers: &HeaderMap,
) -> (PathBuf, Metadata, Option<&'static str>, bool) {
  if !accepts_brotli(headers) {
    return (path.to_path_buf(), metadata.clone(), None, false);
  }
  let brotli = brotli_path(path);
  match std::fs::metadata(&brotli) {
    Ok(sibling) if sibling.is_file() && !headers.contains_key(&header::RANGE) => {
      (brotli, sibling, Some("br"), true)
    }
    Ok(_) => (path.to_path_buf(), metadata.clone(), None, true),
    Err(_) => (path.to_path_buf(), metadata.clone(), None, false),
  }
}

fn file_response(
  path: &Path,
  metadata: &Metadata,
  mime_types: &MimeTypes,
  etag_source: EtagSource,
  method: &Method,
  headers: &HeaderMap,
) -> Response {
  let (path, metadata, encoding, vary) = precompressed(path, metadata, headers);
  let mut file_headers = match FileHeaders::of(&path, &metadata, mime_types, encoding, etag_source)
  {
    Ok(headers) => headers,
    Err(error) => {
      return responses::internal_error("OSError", format!("{}: {error}", path.display()));
    }
  };
  if vary {
    file_headers.vary_accept_encoding = true;
  }
  if is_not_modified(&file_headers, headers) {
    return not_modified(&file_headers);
  }
  let head_only = method == Method::HEAD;
  let Some(range) =
    applicable_range(headers, file_headers.last_modified.as_deref(), &file_headers.etag)
  else {
    let body = if head_only {
      Body::empty()
    } else {
      match whole_file_body(&path, &metadata) {
        Ok(body) => body,
        Err(error) => {
          return responses::internal_error("OSError", format!("{}: {error}", path.display()));
        }
      }
    };
    let mut response = file_headers
      .apply(Response::builder().status(StatusCode::OK))
      .body(body)
      .expect("a file response builds");
    file_headers.apply_vary(&mut response);
    return response;
  };
  let ranges = match parse_range_header(&range, file_headers.size) {
    Ok(ranges) => ranges,
    Err(RangeError::Malformed(message)) => {
      return responses::plain_text(StatusCode::BAD_REQUEST, message);
    }
    Err(RangeError::NotSatisfiable) => {
      let mut response = range_not_satisfiable(file_headers.size);
      file_headers.apply_vary(&mut response);
      return response;
    }
  };
  if let [(start, end)] = ranges[..] {
    let builder = file_headers
      .apply(Response::builder().status(StatusCode::PARTIAL_CONTENT))
      .header(header::CONTENT_RANGE, content_range(start, end, file_headers.size));
    let body = if head_only {
      Body::empty()
    } else {
      match range_body(&path, start, end) {
        Ok(body) => body,
        Err(error) => {
          return responses::internal_error("OSError", format!("{}: {error}", path.display()));
        }
      }
    };
    let mut response = builder.body(body).expect("a 206 response builds");
    response.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    file_headers.apply_vary(&mut response);
    return response;
  }
  multipart_response(&path, &file_headers, &ranges, head_only)
}

/// The `Range` header the answer honors. An `If-Range` that names neither the file's
/// `last_modified` nor its `etag` drops the range, so the request takes the whole file.
pub fn applicable_range(
  headers: &HeaderMap,
  last_modified: Option<&str>,
  etag: &str,
) -> Option<String> {
  headers.get(header::RANGE)?;
  if headers.contains_key(header::IF_RANGE) {
    let if_range = header_text(headers, &header::IF_RANGE);
    if Some(if_range.as_str()) != last_modified && if_range != etag {
      return None;
    }
  }
  Some(header_text(headers, &header::RANGE))
}

/// The 416 for a `Range` that lies outside a file of `size` bytes.
pub fn range_not_satisfiable(size: u64) -> Response {
  Response::builder()
    .status(StatusCode::RANGE_NOT_SATISFIABLE)
    .header(header::CONTENT_RANGE, unsatisfiable_content_range(size))
    .header(header::CONTENT_LENGTH, 0)
    .header(header::CONTENT_TYPE, mimetypes::with_utf8_charset(TEXT_PLAIN))
    .body(Body::empty())
    .expect("a 416 response builds")
}

fn is_not_modified(file_headers: &FileHeaders, request: &HeaderMap) -> bool {
  let if_none_match = header_text(request, &header::IF_NONE_MATCH);
  if !if_none_match.is_empty() {
    return if_none_match
      .split(',')
      .any(|tag| tag.trim_matches(|c| c == ' ' || c == 'W' || c == '/') == file_headers.etag);
  }
  if request.get(header::IF_MODIFIED_SINCE).is_none() {
    return false;
  }
  match (
    parse_http_date(&header_text(request, &header::IF_MODIFIED_SINCE)),
    file_headers.last_modified.as_deref().and_then(parse_http_date),
  ) {
    (Some(since), Some(modified)) => since >= modified,
    (None, _) | (_, None) => false,
  }
}

/// Parse an HTTP date (`Sun, 18 Oct 2026 07:15:40 GMT`, with or without the weekday) into a
/// `(year, month, day, hour, minute, second)` tuple. The zone is ignored.
pub fn parse_http_date(text: &str) -> Option<(i64, i64, i64, i64, i64, i64)> {
  const MONTHS: [&str; 12] =
    ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
  let mut words: Vec<&str> = text.split_whitespace().collect();
  if words.first().is_some_and(|word| {
    word.ends_with(',') || word.len() == 3 && word.chars().all(char::is_alphabetic)
  }) {
    words.remove(0);
  }
  if words.len() < 4 {
    return None;
  }
  let day: i64 = words[0].parse().ok()?;
  let month =
    MONTHS.iter().position(|name| words[1].to_ascii_lowercase().starts_with(name))? as i64 + 1;
  let mut year: i64 = words[2].parse().ok()?;
  if year < 100 {
    year += if year > 68 { 1900 } else { 2000 };
  }
  let clock: Vec<i64> = words[3].split(':').map(str::parse).collect::<Result<_, _>>().ok()?;
  let (hour, minute, second) = match clock[..] {
    [hour, minute, second] => (hour, minute, second),
    [hour, minute] => (hour, minute, 0),
    _ => return None,
  };
  Some((year, month, day, hour, minute, second))
}

pub enum RangeError {
  Malformed(&'static str),
  NotSatisfiable,
}

/// The requested `[start, end)` ranges, merged when several.
pub fn parse_range_header(range: &str, file_size: u64) -> Result<Vec<(u64, u64)>, RangeError> {
  let (units, spec) =
    range.split_once('=').ok_or(RangeError::Malformed("Malformed range header."))?;
  if units.trim().to_lowercase() != "bytes" {
    return Err(RangeError::Malformed("Only support bytes range"));
  }
  let size = file_size as i128;
  let mut ranges: Vec<(i128, i128)> = Vec::new();
  for part in spec.split(',') {
    let part = part.trim();
    if part.is_empty() || part == "-" || !part.contains('-') {
      continue;
    }
    let (start_text, end_text) = part.split_once('-').expect("the part holds a dash");
    let (start_text, end_text) = (start_text.trim(), end_text.trim());
    let start = if start_text.is_empty() {
      int_text::int_value::<i128>(end_text).map(|end| size - end)
    } else {
      int_text::int_value(start_text)
    };
    let end = if !start_text.is_empty() && !end_text.is_empty() {
      int_text::int_value::<i128>(end_text).map(|end| if end < size { end + 1 } else { size })
    } else {
      Some(size)
    };
    if let (Some(start), Some(end)) = (start, end) {
      ranges.push((start, end));
    }
  }
  if ranges.is_empty() {
    return Err(RangeError::Malformed("Range header: range must be requested"));
  }
  if ranges.iter().any(|(start, _)| !(0 <= *start && *start < size)) {
    return Err(RangeError::NotSatisfiable);
  }
  if ranges.iter().any(|(start, end)| start > end) {
    return Err(RangeError::Malformed("Range header: start must be less than end"));
  }
  if ranges.len() > 1 {
    ranges.sort();
    let mut merged: Vec<(i128, i128)> = vec![ranges[0]];
    let ranges_after_first = ranges.into_iter().skip(1);
    for (start, end) in ranges_after_first {
      let last = merged.last_mut().expect("merged starts non-empty");
      if start <= last.1 {
        last.1 = last.1.max(end);
      } else {
        merged.push((start, end));
      }
    }
    ranges = merged;
  }
  Ok(ranges.into_iter().map(|(start, end)| (start as u64, end as u64)).collect())
}

/// The `Content-Range` value of the bytes `start..end` of a file of `size` bytes. `end` is exclusive.
pub fn content_range(start: u64, end: u64, size: u64) -> String {
  format!("bytes {start}-{}/{size}", end - 1)
}

/// The `Content-Range` value of a 416 answer: no byte of the file of `size` bytes satisfies the request.
fn unsatisfiable_content_range(size: u64) -> String {
  format!("bytes */{size}")
}

/// The framing of one `multipart/byteranges` body: the boundary that its parts share and the lines that open, separate
/// and close them.
pub struct MultipartByteranges {
  boundary: String,
}

impl MultipartByteranges {
  /// A body with a new boundary: thirteen random bytes in hex. A failed read gives the 500 answer.
  pub fn new() -> Result<Self, Box<Response>> {
    random_hex(13).map(|boundary| Self { boundary }).map_err(|error| {
      Box::new(responses::internal_error("OSError", format!("/dev/urandom: {error}")))
    })
  }

  /// The `Content-Type` of the response that carries this body.
  pub fn content_type(&self) -> String {
    format!("multipart/byteranges; boundary={}", self.boundary)
  }

  /// The head of one part: its boundary line, its content type and its `Content-Range`, then the blank line before the
  /// part's bytes. `end` is exclusive, as in `content_range`.
  pub fn part_head(&self, content_type: &str, start: u64, end: u64, size: u64) -> String {
    format!(
      "--{}\r\nContent-Type: {content_type}\r\nContent-Range: {}\r\n\r\n",
      self.boundary,
      content_range(start, end, size)
    )
  }

  /// The closing delimiter that follows the last part.
  pub fn close(&self) -> String {
    format!("--{}--", self.boundary)
  }
}

fn multipart_response(
  path: &Path,
  file_headers: &FileHeaders,
  ranges: &[(u64, u64)],
  head_only: bool,
) -> Response {
  let framing = match MultipartByteranges::new() {
    Ok(framing) => framing,
    Err(response) => return *response,
  };
  let mut messages: Vec<Bytes> = Vec::new();
  for (start, end) in ranges {
    messages.push(Bytes::from(framing.part_head(
      &file_headers.content_type,
      *start,
      *end,
      file_headers.size,
    )));
    let content = match read_file_range(path, *start, *end) {
      Ok(content) => content,
      Err(error) => {
        return responses::internal_error("OSError", format!("{}: {error}", path.display()));
      }
    };
    for chunk in content.chunks(CHUNK_SIZE) {
      messages.push(Bytes::copy_from_slice(chunk));
    }
    messages.push(Bytes::from_static(b"\r\n"));
  }
  messages.push(Bytes::from(framing.close()));
  let length: usize = messages.iter().map(Bytes::len).sum();
  let builder = file_headers.apply(Response::builder().status(StatusCode::PARTIAL_CONTENT));
  let body = if head_only {
    Body::empty()
  } else {
    Body::from_stream(stream::iter(messages.into_iter().map(Ok::<_, std::io::Error>)))
  };
  let mut response = builder.body(body).expect("a multipart response builds");
  response.headers_mut().insert(
    header::CONTENT_TYPE,
    HeaderValue::from_str(&framing.content_type()).expect("a hex boundary is header-safe"),
  );
  response.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(length));
  file_headers.apply_vary(&mut response);
  response
}

/// `count` random bytes in hex: the multipart boundary.
pub fn random_hex(count: usize) -> std::io::Result<String> {
  let mut bytes = vec![0u8; count];
  Read::read_exact(&mut File::open("/dev/urandom")?, &mut bytes)?;
  Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The identity a file's bytes are memoized under: its path, mtime and size.
pub fn file_identity(path: &Path, metadata: &Metadata) -> FileBodyKey {
  FileBodyKey {
    path: path.to_path_buf(),
    mtime_ns: i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
    size: metadata.size(),
  }
}

/// The ETag of a file's identity: the md5 of its mtime and size, with `-br` for a precompressed form.
fn identity_etag(mtime: f64, size: u64, precompressed: bool) -> String {
  let mut etag_base = format!("{}-{}", text_repr::float_repr(mtime), size);
  if precompressed {
    etag_base.push_str("-br");
  }
  format!("\"{:x}\"", Md5::digest(etag_base.as_bytes()))
}

/// The identity ETag of a file version, as the static tree serves it. A handler whose coded form of
/// the file names the identity answer's tag starts from this one.
pub fn file_identity_etag(metadata: &Metadata, precompressed: bool) -> String {
  identity_etag(
    timefmt::float_seconds(metadata.mtime(), metadata.mtime_nsec()),
    metadata.size(),
    precompressed,
  )
}

/// The ETag of a file's bytes: the md5 of the bytes the response carries. A release that rewrites a file with the same
/// bytes keeps its tag, so a revalidation of a stored copy answers 304 with no body. The tag is read once per identity.
fn content_etag(path: &Path, metadata: &Metadata) -> std::io::Result<String> {
  let key = file_identity(path, metadata);
  if let Some(etag) =
    ETAG_MEMO.lock().expect("the static file tag memo mutex is not poisoned").get(&key)
  {
    return Ok(etag.clone());
  }
  let etag = format!("\"{:x}\"", Md5::digest(std::fs::read(path)?));
  let mut memo = ETAG_MEMO.lock().expect("the static file tag memo mutex is not poisoned");
  if memo.len() >= ETAG_MEMO_ENTRIES {
    memo.clear();
  }
  memo.insert(key, etag.clone());
  Ok(etag)
}

/// The whole file's body: the bytes the memo holds while the file's identity still holds, else a read that the
/// memo keeps for the next request.
fn whole_file_body(path: &Path, metadata: &Metadata) -> std::io::Result<Body> {
  let key = file_identity(path, metadata);
  if let Some(bytes) =
    FILE_BODY_MEMO.lock().expect("the static file body memo mutex is not poisoned").get(&key)
  {
    return Ok(streamed_body(bytes, true));
  }
  let bytes = Bytes::from(std::fs::read(path)?);
  FILE_BODY_MEMO
    .lock()
    .expect("the static file body memo mutex is not poisoned")
    .store(key, bytes.clone());
  Ok(streamed_body(bytes, true))
}

/// The bytes `[start, end)` of `path` as a body: one message when the first chunk ends the body, a stream of
/// `CHUNK_SIZE` messages otherwise.
fn range_body(path: &Path, start: u64, end: u64) -> std::io::Result<Body> {
  Ok(streamed_body(read_file_range(path, start, end)?, false))
}

/// The body of `slice`: one message when the first chunk ends it, a stream of `CHUNK_SIZE` messages otherwise.
/// `whole_file` selects the whole-file rule (a full first chunk always announces more) over the range rule (more
/// only while bytes remain).
fn streamed_body(slice: Bytes, whole_file: bool) -> Body {
  let single_message =
    if whole_file { slice.len() < CHUNK_SIZE } else { slice.len() <= CHUNK_SIZE };
  if single_message {
    return Body::from(slice);
  }
  let mut messages: Vec<Bytes> = (0..slice.len())
    .step_by(CHUNK_SIZE)
    .map(|offset| slice.slice(offset..(offset + CHUNK_SIZE).min(slice.len())))
    .collect();
  if whole_file && slice.len().is_multiple_of(CHUNK_SIZE) {
    messages.push(Bytes::new());
  }
  Body::from_stream(stream::iter(messages.into_iter().map(Ok::<_, std::io::Error>)))
}

/// Seek to `[start, end)` and read only that range.
fn read_file_range(path: &Path, start: u64, end: u64) -> std::io::Result<Bytes> {
  let mut file = File::open(path)?;
  read_range(&mut file, start, end)
}

fn read_range(reader: &mut (impl Read + Seek), start: u64, end: u64) -> std::io::Result<Bytes> {
  reader.seek(SeekFrom::Start(start))?;
  let mut bytes = Vec::with_capacity(end.saturating_sub(start) as usize);
  reader.take(end.saturating_sub(start)).read_to_end(&mut bytes)?;
  Ok(Bytes::from(bytes))
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;
  use std::time::{Duration, SystemTime};

  use super::*;

  struct CountingReader {
    inner: Cursor<Vec<u8>>,
    bytes_read: usize,
  }

  impl Read for CountingReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
      let count = self.inner.read(buffer)?;
      self.bytes_read += count;
      Ok(count)
    }
  }

  impl Seek for CountingReader {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
      self.inner.seek(position)
    }
  }

  #[test]
  fn a_range_reads_only_the_requested_bytes() {
    let mut reader =
      CountingReader { inner: Cursor::new(vec![b'x'; 2 * 1024 * 1024]), bytes_read: 0 };
    let bytes = read_range(&mut reader, 1024 * 1024, 1024 * 1024 + 64 * 1024).unwrap();
    assert_eq!(bytes.len(), 64 * 1024);
    assert_eq!(reader.bytes_read, 64 * 1024);
  }

  #[test]
  fn ranges_parse_like_file_response() {
    assert!(matches!(parse_range_header("bytes=0-9", 100), Ok(ranges) if ranges == vec![(0, 10)]));
    assert!(
      matches!(parse_range_header("bytes=-10", 100), Ok(ranges) if ranges == vec![(90, 100)])
    );
    assert!(
      matches!(parse_range_header("bytes=90-", 100), Ok(ranges) if ranges == vec![(90, 100)])
    );
    assert!(
      matches!(parse_range_header("bytes=0-5,3-9,20-29", 100), Ok(ranges) if ranges == vec![(0, 10), (20, 30)])
    );
    assert!(matches!(parse_range_header("bytes=200-300", 100), Err(RangeError::NotSatisfiable)));
    assert!(matches!(
      parse_range_header("items=0-1", 100),
      Err(RangeError::Malformed("Only support bytes range"))
    ));
    assert!(matches!(
      parse_range_header("bytes=x-y", 100),
      Err(RangeError::Malformed("Range header: range must be requested"))
    ));
    assert!(matches!(
      parse_range_header("bytes", 100),
      Err(RangeError::Malformed("Malformed range header."))
    ));
  }

  /// A served asset is read again once its file moves, so an edited file never answers with the bytes it replaced.
  #[test]
  fn an_edited_file_is_served_from_disk_again() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("static");
    std::fs::create_dir(&root).unwrap();
    let file = root.join("app.js");
    std::fs::write(&file, "old body").unwrap();
    let served = StaticDirectory::new(root);
    let body = |served: &StaticDirectory| {
      let response =
        serve(served, &MimeTypes::builtin(), "/app.js", &Method::GET, &HeaderMap::new());
      tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
        .unwrap()
    };
    assert_eq!(&body(&served)[..], b"old body");
    std::fs::write(&file, "new body, longer").unwrap();
    assert_eq!(&body(&served)[..], b"new body, longer");
  }

  /// A path whose `..` parts climb out of the served directory answers 404, so no file above it is served.
  #[test]
  fn a_path_that_climbs_out_of_the_directory_is_not_found() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("static");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("app.js"), "served").unwrap();
    std::fs::write(home.path().join("secret.txt"), "not served").unwrap();
    let served = StaticDirectory::new(root);
    for path in ["/../secret.txt", "/a/../../secret.txt"] {
      let response = serve(&served, &MimeTypes::builtin(), path, &Method::GET, &HeaderMap::new());
      assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
  }

  /// A retargeted mount link serves from its new target: the memo's stale canonical path never refuses the file.
  #[test]
  fn a_retargeted_mount_serves_from_its_new_target() {
    let home = tempfile::tempdir().unwrap();
    let first = home.path().join("first");
    let second = home.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    std::fs::write(first.join("app.js"), "first body").unwrap();
    std::fs::write(second.join("app.js"), "second body, longer").unwrap();
    let mount = home.path().join("current");
    std::os::unix::fs::symlink(&first, &mount).unwrap();
    let served = StaticDirectory::new(mount.clone());
    let body = |served: &StaticDirectory| {
      let response =
        serve(served, &MimeTypes::builtin(), "/app.js", &Method::GET, &HeaderMap::new());
      tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
        .unwrap()
    };
    assert_eq!(&body(&served)[..], b"first body");
    std::fs::remove_file(&mount).unwrap();
    std::os::unix::fs::symlink(&second, &mount).unwrap();
    assert_eq!(&body(&served)[..], b"second body, longer");
  }

  #[test]
  fn http_dates_compare_as_parsedate_tuples() {
    assert_eq!(parse_http_date("Sun, 18 Oct 2026 07:15:40 GMT"), Some((2026, 10, 18, 7, 15, 40)));
    assert_eq!(parse_http_date("18 Oct 2026 07:15:40 GMT"), Some((2026, 10, 18, 7, 15, 40)));
    assert_eq!(parse_http_date("garbage"), None);
  }

  /// A request that accepts brotli serves a file's `.br` sibling with the encoding named, and its own
  /// ETag, so a revalidation of one form never answers for the other.
  #[test]
  fn a_brotli_request_serves_the_precompressed_sibling() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("static");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
      root.join("lib.js"),
      "a body long enough for compression to shrink it in wire bytes",
    )
    .unwrap();
    std::fs::write(root.join("lib.js.br"), b"precompressed bytes").unwrap();
    let served = StaticDirectory::new(root);

    let body_of = |headers: HeaderMap| {
      let response = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &headers);
      tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async { axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap() })
    };

    let mut br_headers = HeaderMap::new();
    br_headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate, br, zstd"));
    let br_response = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &br_headers);
    assert_eq!(br_response.headers().get(header::CONTENT_ENCODING).unwrap(), "br");
    assert_eq!(br_response.headers().get(header::VARY).unwrap(), "Accept-Encoding");
    let br_etag = br_response.headers().get(header::ETAG).unwrap().to_str().unwrap().to_string();
    assert_eq!(&body_of(br_headers.clone())[..], b"precompressed bytes");

    let plain_response =
      serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &HeaderMap::new());
    assert!(plain_response.headers().get(header::CONTENT_ENCODING).is_none());
    assert_ne!(plain_response.headers().get(header::ETAG).unwrap().to_str().unwrap(), br_etag);
    assert_eq!(
      &body_of(HeaderMap::new())[..],
      b"a body long enough for compression to shrink it in wire bytes"
    );

    // A revalidation of the precompressed form answers 304 only for its own ETag, and a ranged request
    // reads the plain file.
    let mut revalidate = br_headers.clone();
    revalidate.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&br_etag).unwrap());
    let not_modified = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &revalidate);
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    let mut ranged = br_headers;
    ranged.insert(header::RANGE, HeaderValue::from_static("bytes=0-9"));
    let ranged_response = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &ranged);
    assert_eq!(ranged_response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged_response.headers().get(header::VARY).unwrap(), "Accept-Encoding");
    assert!(ranged_response.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(&body_of(ranged)[..], b"a body lon");
  }

  /// The tag names the bytes, not the mtime. A release that rewrites a file with the same bytes keeps its ETag, so a
  /// revalidation answers 304. A file with changed bytes gets a new tag.
  #[test]
  fn an_unchanged_file_keeps_its_etag_when_its_mtime_moves() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("static");
    std::fs::create_dir(&root).unwrap();
    let file = root.join("lib.js");
    std::fs::write(&file, "console.log(1);").unwrap();
    let served = StaticDirectory::bundled(root);
    let etag_of = |response: &Response| {
      response.headers().get(header::ETAG).unwrap().to_str().unwrap().to_string()
    };
    let tag =
      etag_of(&serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &HeaderMap::new()));

    File::options()
      .write(true)
      .open(&file)
      .unwrap()
      .set_modified(SystemTime::now() + Duration::from_secs(3600))
      .unwrap();
    let moved = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &HeaderMap::new());
    assert_eq!(etag_of(&moved), tag, "the same bytes keep their tag when the mtime moves");
    let mut revalidate = HeaderMap::new();
    revalidate.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&tag).unwrap());
    let not_modified = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &revalidate);
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);

    std::fs::write(&file, "console.log(22);").unwrap();
    let changed = serve(&served, &MimeTypes::builtin(), "/lib.js", &Method::GET, &HeaderMap::new());
    assert_ne!(etag_of(&changed), tag, "changed bytes get a new tag");
  }
}
