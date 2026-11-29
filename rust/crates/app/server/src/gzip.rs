//! Transport compression.
//!
//! A request negotiates `zstd`, `gzip`, or `identity` via [`ResponseEncoding::for_request`], and a static asset under
//! `/static/` negotiates `gzip` or `identity` (`negotiated_encoding`). Both compressed encodings
//! pass a response through untouched when it already sets `Content-Encoding` or its type is excluded: compressed
//! responders exclude the media types of [`SKIP_MEDIA_PREFIXES`], the identity responder only `text/event-stream`.
//! Otherwise the first body message decides: shorter than [`MINIMUM_SIZE`] and complete passes untouched; complete and
//! longer gains `Vary: Accept-Encoding` and, under compression, a compressed body with a new `Content-Length`; a
//! message with more to follow gains `Vary` and, under compression, streams compressed without `Content-Length`.
//!
//! A complete body that carries an ETag has one version named by that ETag, so the memo keeps its compressed bytes and
//! serves them to every repeat request. A body the memo can hold compresses once per version and encoding
//! (`gzip_memoized_body`, `zstd_memoized_body`, or `zstd_json_api_memo_body` for a JSON API body). A body longer than
//! the memo's input bound, and a response compressed per request, keep the fast level (`gzip_level_one` or
//! `zstd_fast_body`).
//!
//! The ETag names the identity body, so a compressed form takes its own tag, the identity tag with the coding's name
//! (`coded_entity_tag`). A request that names that tag gets `304` here, since the entity-tag layer inside this one
//! matches only the identity tag.

use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::body_memo::BodyMemo;
use charliebot_compat::compression::{
  CompressedEncoding, HandlerNegotiated, ResponseEncoding, StreamCompressor, coded_entity_tag, gzip_level_one,
  gzip_memoized_body, zstd_fast_body, zstd_json_api_memo_body, zstd_memoized_body,
};
use charliebot_compat::headers::header_text;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_registry::pages::STATIC_URL_PREFIX;
use futures_util::{StreamExt, stream};
use http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use http_body::{Body as _, Frame};
use http_body_util::{BodyExt, BodyStream, StreamBody};

/// `GZipMiddleware(minimum_size=1000)`.
pub const MINIMUM_SIZE: usize = charliebot_compat::compression::MINIMUM_DEFLATE_BYTES;

/// `_TRANSPORT_GZIP_SKIP_MEDIA_PREFIXES`: content types already entropy-coded, matched by prefix.
pub use charliebot_compat::compression::SKIP_MEDIA_PREFIXES;

/// The identity responder's own exclusion (`DEFAULT_EXCLUDED_CONTENT_TYPES`).
const IDENTITY_EXCLUDED_PREFIX: &str = charliebot_compat::compression::TEXT_EVENT_STREAM;

/// Whether a compressed responder passes a response of this content type through untouched.
pub fn skips_transport_gzip(content_type: &str) -> bool {
  SKIP_MEDIA_PREFIXES.iter().any(|prefix| content_type.starts_with(prefix))
}

/// Whether `encoding` leaves a response with these headers untouched before reading its body.
fn passes_through(encoding: ResponseEncoding, headers: &HeaderMap) -> bool {
  let content_type = header_text(headers, &header::CONTENT_TYPE);
  let excluded = match encoding {
    ResponseEncoding::Gzip | ResponseEncoding::Zstd => skips_transport_gzip(&content_type),
    ResponseEncoding::Identity => content_type.starts_with(IDENTITY_EXCLUDED_PREFIX),
  };
  headers.contains_key(header::CONTENT_ENCODING) || excluded
}

/// The middleware as an axum layer.
pub async fn layer(request: Request, next: Next) -> Response {
  let encoding = negotiated_encoding(request.uri(), request.headers());
  let uri = request.uri().clone();
  let if_none_match = header_text(request.headers(), &header::IF_NONE_MATCH);
  let response = next.run(request).await;
  apply(encoding, &uri, &if_none_match, response).await
}

/// The coding a response to this request takes.
///
/// A static asset takes gzip, the form the parent served, even from a client that also takes zstd. On the three static
/// assets, zstd at levels 8 and 9 is between 1.0% smaller and 0.3% larger than the gzip form, and level 19 is 5.0% to
/// 6.6% smaller. Level 19 takes tens of milliseconds per asset, and each new version of an asset pays it again. The
/// status answer and the events file, its tail window and its whole file, also take gzip alone: their handlers
/// negotiate gzip, and a client that does not take gzip gets identity from them (see [`HandlerNegotiated`]). Every
/// other response takes the zstd form when the client takes it.
fn negotiated_encoding(uri: &Uri, headers: &HeaderMap) -> ResponseEncoding {
  if uri.path().starts_with(STATIC_URL_PREFIX) {
    ResponseEncoding::for_gzip_request(headers)
  } else {
    ResponseEncoding::for_request(headers)
  }
}

async fn apply(encoding: ResponseEncoding, uri: &Uri, if_none_match: &str, response: Response) -> Response {
  let (mut parts, mut body) = response.into_parts();
  if parts.extensions.get::<HandlerNegotiated>().is_some() || passes_through(encoding, &parts.headers) {
    return Response::from_parts(parts, body);
  }
  if let Some(coding) = encoding.compressed()
    && parts.status == StatusCode::OK
    && let Some(coded) = coded_tag(&parts.headers, coding)
    && names_tag(if_none_match, &coded)
  {
    add_vary_accept_encoding(&mut parts.headers);
    return not_modified(&coded, &parts.headers);
  }
  let first = match body.frame().await {
    None => return Response::from_parts(parts, Body::empty()),
    Some(Err(error)) => {
      return Response::from_parts(parts, Body::from_stream(stream::once(async { Err::<Bytes, _>(error) })));
    }
    Some(Ok(frame)) => frame,
  };
  let first = match first.into_data() {
    Ok(data) => data,
    Err(frame) => return Response::from_parts(parts, rejoin(frame, body)),
  };
  let more_body = !body.is_end_stream();
  if first.len() < MINIMUM_SIZE && !more_body {
    return Response::from_parts(parts, Body::from(first));
  }
  add_vary_accept_encoding(&mut parts.headers);
  match (encoding.compressed(), more_body) {
    (None, false) => Response::from_parts(parts, Body::from(first)),
    (None, true) => Response::from_parts(parts, rejoin(Frame::data(first), body)),
    (Some(coding), false) => {
      let compressed = compressed_body(uri, &parts, &first, coding);
      set_coding(&mut parts, coding);
      parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
      Response::from_parts(parts, Body::from(compressed))
    }
    // A response that names its whole body by ETag and length is one version of one file even when it arrives in
    // several messages, so the memo can answer it: collect the body the length bounds and send it as one compressed
    // message. A body past the memo's cap, and any body without both headers, keeps streaming.
    (Some(coding), true) if collectable(uri, &parts, coding) => match collect_body(first, body).await {
      Ok(whole) => {
        let compressed = compressed_body(uri, &parts, &whole, coding);
        set_coding(&mut parts, coding);
        parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
        Response::from_parts(parts, Body::from(compressed))
      }
      Err(error) => Response::from_parts(parts, Body::from_stream(stream::once(async { Err::<Bytes, _>(error) }))),
    },
    (Some(coding), true) => {
      set_coding(&mut parts, coding);
      parts.headers.remove(header::CONTENT_LENGTH);
      Response::from_parts(parts, compressed_stream(coding, first, body))
    }
  }
}

/// Marks `parts` as the `coding` form of its body: the coding, and the response's ETag named for that form. The identity
/// ETag names the identity body, and each compressed form is a representation of its own (RFC 9110 section 8.8.3).
fn set_coding(parts: &mut http::response::Parts, coding: CompressedEncoding) {
  parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding.content_encoding()));
  if let Some(coded) = coded_tag(&parts.headers, coding) {
    parts.headers.insert(header::ETAG, HeaderValue::from_str(&coded).expect("a coded entity tag is visible ASCII"));
  }
}

/// The ETag the response names, or `None` when it names none. Every reader of the header goes through here, so the memo
/// key and the coded tag read one value. A server-set entity tag is visible ASCII, so an unreadable one is a server
/// defect and stops the request rather than reading as a response with no version.
fn response_etag(headers: &HeaderMap) -> Option<&str> {
  headers.get(header::ETAG).map(|tag| tag.to_str().expect("a server-set entity tag is visible ASCII"))
}

/// The ETag of the `coding` form of the response with these headers, or `None` when the response names no version.
fn coded_tag(headers: &HeaderMap, coding: CompressedEncoding) -> Option<String> {
  Some(coded_entity_tag(response_etag(headers)?, coding))
}

/// Whether an `If-None-Match` value names `tag`, the same comparison the entity-tag layer makes for identity tags.
fn names_tag(if_none_match: &str, tag: &str) -> bool {
  if_none_match.trim() == "*"
    || if_none_match.split(',').any(|candidate| candidate.trim().trim_start_matches("W/") == tag)
}

/// The `304` answer to a request that names the form's tag: the form's ETag, and the `Cache-Control` and `Vary` the
/// response carries, with no body.
fn not_modified(coded: &str, headers: &HeaderMap) -> Response {
  let mut response = Response::new(Body::empty());
  *response.status_mut() = StatusCode::NOT_MODIFIED;
  let out = response.headers_mut();
  out.insert(header::ETAG, HeaderValue::from_str(coded).expect("a coded entity tag is visible ASCII"));
  for name in [header::CACHE_CONTROL, header::VARY] {
    if let Some(value) = headers.get(&name) {
      out.insert(name, value.clone());
    }
  }
  response
}

/// Whether the memo can answer this response's body: a whole `200` version named by its ETag, whose declared length
/// fits the memo.
fn collectable(uri: &Uri, parts: &http::response::Parts, encoding: CompressedEncoding) -> bool {
  body_key(uri, parts, encoding).is_some() && declared_length(parts).is_some_and(|length| length <= MEMO_MAX_BODY_BYTES)
}

/// The body length the response declares, which bounds how much the memo buffers.
fn declared_length(parts: &http::response::Parts) -> Option<usize> {
  parts.headers.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

/// One body's data messages joined: the first, then every frame left in `body`.
async fn collect_body(first: Bytes, mut body: Body) -> Result<Vec<u8>, axum::Error> {
  let mut whole = Vec::with_capacity(first.len());
  whole.extend_from_slice(&first);
  while let Some(frame) = body.frame().await {
    if let Ok(data) = frame?.into_data() {
      whole.extend_from_slice(&data);
    }
  }
  Ok(whole)
}

/// `MutableHeaders.add_vary_header`: an existing `Vary` list gains the `Accept-Encoding` name.
fn add_vary_accept_encoding(headers: &mut HeaderMap) {
  let value = match headers.get(header::VARY) {
    Some(existing) => {
      let joined = [existing.as_bytes(), b", ", ACCEPT_ENCODING.as_bytes()].concat();
      HeaderValue::from_bytes(&joined).expect("appending visible ASCII keeps a header value valid")
    }
    None => HeaderValue::from_static(ACCEPT_ENCODING),
  };
  headers.insert(header::VARY, value);
}

/// A body that yields `first`, then the rest of `body`.
fn rejoin(first: Frame<Bytes>, body: Body) -> Body {
  Body::new(StreamBody::new(stream::once(async { Ok::<_, axum::Error>(first) }).chain(BodyStream::new(body))))
}

/// How many compressed bodies the memo holds.
const MEMO_ENTRIES: usize = 64;

/// The largest compressed body the memo holds; a larger one is compressed and sent without being kept.
const MEMO_MAX_BODY_BYTES: usize = 256 * 1024;

/// The longest body whose memoized form the memo still holds: [`MEMO_MAX_BODY_BYTES`] less a margin for the header,
/// trailer and worst-case stored-block overhead. A body at this length compresses to at most the cap, so a memoized
/// form of it is kept, and a longer body keeps the per-response fast form of the cap's own case.
const MEMO_MAX_INPUT_BYTES: usize = MEMO_MAX_BODY_BYTES - 512;

/// One memo key: the request's path and query, the ETag of the response it answered, and its encoding.
#[derive(Clone, PartialEq, Eq, Hash)]
struct BodyKey {
  uri: Uri,
  etag: String,
  encoding: CompressedEncoding,
}

/// The complete compressed bodies one request answered with, reused while the response keeps its ETag.
///
/// Compressing a body costs far more than looking it up, and a page load asks for dozens of static files whose bytes
/// hold across requests. Static files are the responses that carry an ETag, which is the file version's identity: the
/// client's own cache treats the same ETag as the same bytes. A response without an ETag, or one that is not a whole
/// 200, is compressed fresh and never cached.
static BODY_MEMO: LazyLock<Mutex<BodyMemo<BodyKey>>> =
  LazyLock::new(|| Mutex::new(BodyMemo::new(MEMO_ENTRIES, MEMO_MAX_BODY_BYTES)));

/// The compressed body the transport sends for one complete response: the bytes memoized for this request's
/// resource, ETag and encoding, or a fresh compression that the memo keeps for the next request.
///
/// A body the memo can hold compresses once per version and encoding (`gzip_memoized_body`, `zstd_memoized_body`, or
/// `zstd_json_api_memo_body`), and every repeat request reads the smaller bytes. A body longer than the memo's input
/// bound compresses at the fast level, and the memo keeps that form only when it fits the memo's cap. A response with
/// no ETag to key on compresses at the fast level and is not kept.
fn compressed_body(uri: &Uri, parts: &http::response::Parts, body: &[u8], encoding: CompressedEncoding) -> Bytes {
  compressed_body_with_input_limit(uri, parts, body, encoding, MEMO_MAX_INPUT_BYTES)
}

fn compressed_body_with_input_limit(
  uri: &Uri,
  parts: &http::response::Parts,
  body: &[u8],
  encoding: CompressedEncoding,
  memo_max_input_bytes: usize,
) -> Bytes {
  let key = body_key(uri, parts, encoding);
  let memoized = key.is_some() && body.len() <= memo_max_input_bytes;
  let json_api = is_json_api(uri, parts);
  kept_compressed(&BODY_MEMO, key, || match (encoding, memoized) {
    (CompressedEncoding::Gzip, true) => gzip_memoized_body(body),
    (CompressedEncoding::Gzip, false) => gzip_level_one(body),
    (CompressedEncoding::Zstd, true) if json_api => zstd_json_api_memo_body(body),
    (CompressedEncoding::Zstd, true) => zstd_memoized_body(body),
    (CompressedEncoding::Zstd, false) => zstd_fast_body(body),
  })
}

/// The compressed form for one memo key: the bytes `memo` holds under `key`, or `compress`'s output kept under `key`
/// for the next request. The compression runs with the memo's lock released, and the insert keeps the first form stored
/// under the key. A response with no key is compressed and not kept.
fn kept_compressed(memo: &Mutex<BodyMemo<BodyKey>>, key: Option<BodyKey>, compress: impl FnOnce() -> Vec<u8>) -> Bytes {
  if let Some(key) = &key
    && let Some(cached) = memo.lock().expect("the gzip body memo mutex is not poisoned").get(key)
  {
    return cached;
  }
  let compressed = Bytes::from(compress());
  let Some(key) = key else {
    return compressed;
  };
  let mut memo = memo.lock().expect("the gzip body memo mutex is not poisoned");
  if let Some(kept) = memo.get(&key) {
    return kept;
  }
  memo.store(key, compressed.clone());
  compressed
}

/// The identity a complete response's bytes answer under, or `None` when the response names no version of them.
fn body_key(uri: &Uri, parts: &http::response::Parts, encoding: CompressedEncoding) -> Option<BodyKey> {
  if parts.status != StatusCode::OK {
    return None;
  }
  let etag = response_etag(&parts.headers)?;
  Some(BodyKey { uri: uri.clone(), etag: etag.to_string(), encoding })
}

/// Whether a response is a JSON API body: a body under `/api/` with a JSON content type. The ETag layer tags these by
/// the session data they answer (`etag.rs`), and the memo compresses them at `JSON_API_MEMO_LEVEL`.
fn is_json_api(uri: &Uri, parts: &http::response::Parts) -> bool {
  uri.path().starts_with("/api/") && header_text(&parts.headers, &header::CONTENT_TYPE).starts_with(APPLICATION_JSON)
}

/// `first` and the rest of `body` compressed as one stream, each message emitting what it produced.
fn compressed_stream(encoding: CompressedEncoding, first: Bytes, body: Body) -> Body {
  let mut compressor = StreamCompressor::new(encoding);
  let head = Bytes::from(compressor.push(&first));
  let tail = stream::unfold(Some((compressor, BodyStream::new(body))), |state| async move {
    let (mut compressor, mut rest) = state?;
    loop {
      match rest.next().await {
        Some(Ok(frame)) => {
          if let Ok(data) = frame.into_data() {
            let produced = compressor.push(&data);
            if !produced.is_empty() {
              return Some((Ok(Bytes::from(produced)), Some((compressor, rest))));
            }
          }
        }
        Some(Err(error)) => return Some((Err(error), None)),
        None => return Some((Ok(Bytes::from(compressor.finish())), None)),
      }
    }
  });
  Body::from_stream(stream::once(async { Ok::<_, axum::Error>(head) }).chain(tail))
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_compat::compression::{accepted_weight, gzip_level_four};
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::Map;
  use std::io::Read;
  use std::sync::Arc;
  use tower::ServiceExt;

  #[test]
  fn the_skip_list_matches_by_prefix() {
    for skipped in [
      "image/png",
      "font/woff2",
      "video/mp4",
      "audio/ogg",
      "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
      "text/event-stream; charset=utf-8",
    ] {
      assert!(skips_transport_gzip(skipped), "{skipped}");
    }
    for compressed in
      ["text/html; charset=utf-8", "application/json", "image/svg+xml", "text/css; charset=utf-8", "text/csv", ""]
    {
      assert!(!skips_transport_gzip(compressed), "{compressed}");
    }
  }

  #[test]
  fn the_identity_responder_only_excludes_event_streams() {
    let mut png = HeaderMap::new();
    png.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    assert!(!passes_through(ResponseEncoding::Identity, &png));
    assert!(passes_through(ResponseEncoding::Gzip, &png));
    assert!(passes_through(ResponseEncoding::Zstd, &png));
    let mut encoded = HeaderMap::new();
    encoded.insert(header::CONTENT_ENCODING, HeaderValue::from_static("br"));
    assert!(passes_through(ResponseEncoding::Identity, &encoded));
    assert!(passes_through(ResponseEncoding::Gzip, &encoded));
    assert!(passes_through(ResponseEncoding::Zstd, &encoded));
  }

  #[test]
  fn the_responder_reads_every_accept_encoding_line() {
    let mut headers = HeaderMap::new();
    headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
    headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
    assert_eq!(ResponseEncoding::for_request(&headers), ResponseEncoding::Gzip);
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));
    assert_eq!(ResponseEncoding::for_request(&headers), ResponseEncoding::Gzip);
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate, br, zstd"));
    assert_eq!(ResponseEncoding::for_request(&headers), ResponseEncoding::Zstd);
  }

  #[test]
  fn a_zero_weight_forbids_a_coding_the_header_still_names() {
    let headers = |value: &'static str| {
      let mut headers = HeaderMap::new();
      headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
      headers
    };
    let weight =
      |value: &'static str| (accepted_weight(&headers(value), "gzip"), accepted_weight(&headers(value), "zstd"));
    assert_eq!(weight("gzip"), (Some(1.0), None));
    assert_eq!(weight("GZIP;q=0.5"), (Some(0.5), None));
    assert_eq!(weight("gzip;q=0"), (None, None));
    assert_eq!(weight("gzip;q=0, zstd;q=1"), (None, Some(1.0)));
    assert_eq!(weight("br"), (None, None));
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=0")), ResponseEncoding::Identity);
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=0.2")), ResponseEncoding::Gzip);
  }

  #[test]
  fn a_static_asset_takes_gzip_and_other_responses_take_the_preferred_coding() {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("zstd, gzip"));
    let asset: Uri = "/static/css/styles.css".parse().unwrap();
    let api: Uri = "/api/sessions/one/bootstrap".parse().unwrap();
    assert_eq!(negotiated_encoding(&asset, &headers), ResponseEncoding::Gzip);
    assert_eq!(negotiated_encoding(&api, &headers), ResponseEncoding::Zstd);
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("zstd"));
    assert_eq!(negotiated_encoding(&asset, &headers), ResponseEncoding::Identity);
  }

  async fn run(encoding: ResponseEncoding, content_type: &str, body: Body) -> (HeaderMap, Vec<u8>) {
    run_at("/", None, encoding, content_type, body).await
  }

  async fn run_at(
    uri: &str,
    etag: Option<&str>,
    encoding: ResponseEncoding,
    content_type: &str,
    body: Body,
  ) -> (HeaderMap, Vec<u8>) {
    let (_, headers, bytes) = run_conditional(uri, etag, encoding, content_type, body, "").await;
    (headers, bytes)
  }

  /// Drive one response through the layer for a request whose `If-None-Match` is `if_none_match`.
  async fn run_conditional(
    uri: &str,
    etag: Option<&str>,
    encoding: ResponseEncoding,
    content_type: &str,
    body: Body,
    if_none_match: &str,
  ) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Response::builder();
    if let Some(etag) = etag {
      builder = builder.header(header::ETAG, etag);
    }
    let response = builder.header(header::CONTENT_TYPE, content_type).body(body).unwrap();
    let response = apply(encoding, &uri.parse().expect("the test URI parses"), if_none_match, response).await;
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
  }

  /// The bytes a gzip response carried before the deflate.
  fn inflated(body: &[u8]) -> String {
    let mut text = String::new();
    flate2::read::GzDecoder::new(body).read_to_string(&mut text).unwrap();
    text
  }

  fn zstd_decoded(body: &[u8]) -> String {
    String::from_utf8(zstd::decode_all(body).unwrap()).unwrap()
  }

  #[tokio::test]
  async fn a_repeat_response_serves_the_body_its_etag_names() {
    // The ETag names one version of a resource, so the memo answers that version instead of deflating again: the same
    // URI and ETag carry the same body, and a moved ETag compresses the new one.
    let first = "a".repeat(MINIMUM_SIZE * 2);
    let (_, compressed) =
      run_at("/static/a.js", Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(first)).await;
    assert_eq!(inflated(&compressed), "a".repeat(MINIMUM_SIZE * 2));

    let changed = "b".repeat(MINIMUM_SIZE * 2);
    let (_, repeat) =
      run_at("/static/a.js", Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(changed.clone())).await;
    assert_eq!(repeat, compressed, "the ETag's version answers a repeat request");

    let (zstd_headers, zstd_first) =
      run_at("/static/a.js", Some("\"v1\""), ResponseEncoding::Zstd, "text/plain", Body::from(changed.clone())).await;
    assert_eq!(zstd_headers[header::CONTENT_ENCODING], "zstd");
    assert_eq!(zstd_decoded(&zstd_first), changed, "zstd keeps its own memo slot for the same ETag");

    let (_, moved) =
      run_at("/static/a.js", Some("\"v2\""), ResponseEncoding::Gzip, "text/plain", Body::from(changed.clone())).await;
    assert_eq!(inflated(&moved), "b".repeat(MINIMUM_SIZE * 2), "a moved ETag compresses its own bytes");

    let (_, other) =
      run_at("/static/b.js", Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(changed)).await;
    assert_eq!(inflated(&other), "b".repeat(MINIMUM_SIZE * 2), "another path is another resource");
  }

  #[test]
  fn a_body_past_the_memo_input_bound_keeps_its_level_one_deflate() {
    // A body above the memo input bound uses level 1 instead of a memoized form, which a kept version's repeats pay
    // once.
    let body = "a".repeat(64);
    let response = Response::builder().header(header::ETAG, "\"v1\"").body(Body::empty()).unwrap();
    let (parts, _) = response.into_parts();
    let uri = "/static/past-the-cap.js".parse().unwrap();
    let compressed =
      compressed_body_with_input_limit(&uri, &parts, body.as_bytes(), CompressedEncoding::Gzip, body.len() - 1);
    // The gzip header's XFL byte records 4 for a fastest-level deflate and 2 for the memo's maximum-compression form.
    assert_eq!(compressed[8], 4);
    assert_eq!(inflated(&compressed), body);
  }

  #[test]
  fn a_json_api_body_memo_takes_level_nine_and_a_page_body_takes_level_nineteen() {
    // The memo's zstd form follows the body's kind: a JSON API body keeps the level-9 form and a page body keeps the
    // level-19 form. The assertion that the two forms differ keeps the test from passing on a body where they agree.
    let body: Vec<u8> = (0..200)
      .map(|index| format!("{{\"id\":{index},\"goal\":\"{}\"}}\n", index * 7919 % 10007))
      .collect::<String>()
      .into_bytes();
    let level_nine = zstd_json_api_memo_body(&body);
    let level_nineteen = zstd_memoized_body(&body);
    assert_ne!(level_nine, level_nineteen, "the two levels' forms differ on this body");

    let api_uri: Uri = "/api/sessions/level-nine/tree".parse().unwrap();
    let api = Response::builder()
      .header(header::ETAG, "\"api-v1\"")
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::empty())
      .unwrap();
    let (api_parts, _) = api.into_parts();
    let api_form = compressed_body(&api_uri, &api_parts, &body, CompressedEncoding::Zstd);
    assert_eq!(api_form.as_ref(), level_nine.as_slice(), "a JSON API body takes level 9");

    let page_uri: Uri = "/level-nineteen".parse().unwrap();
    let page = Response::builder()
      .header(header::ETAG, "\"page-v1\"")
      .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
      .body(Body::empty())
      .unwrap();
    let (page_parts, _) = page.into_parts();
    let page_form = compressed_body(&page_uri, &page_parts, &body, CompressedEncoding::Zstd);
    assert_eq!(page_form.as_ref(), level_nineteen.as_slice(), "a page body takes level 19");
  }

  #[test]
  fn compression_runs_outside_the_transport_memo_lock() {
    // The first response compresses while a second response, on its own thread, reads and writes the memo. The first
    // compression waits for that answer, so it completes only if the memo's lock is free during the compression. The
    // thread is detached: when the timeout fails the test, the unwind drops the memo guard the thread waits on.
    let memo = Arc::new(Mutex::new(BodyMemo::new(MEMO_ENTRIES, MEMO_MAX_BODY_BYTES)));
    let key = |path: &str| BodyKey {
      uri: path.parse().expect("the test URI parses"),
      etag: "\"v1\"".to_string(),
      encoding: CompressedEncoding::Gzip,
    };
    let body = Arc::new("a".repeat(MINIMUM_SIZE * 2).into_bytes());
    let (sent, received) = std::sync::mpsc::channel();
    let first = kept_compressed(&memo, Some(key("/static/first.js")), || {
      let (memo, shared, sent) = (Arc::clone(&memo), Arc::clone(&body), sent.clone());
      std::thread::spawn(move || {
        let second = kept_compressed(&memo, Some(key("/static/second.js")), || gzip_memoized_body(&shared));
        sent.send(second).expect("the first compression waits for the second answer");
      });
      received
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the second response read and wrote the memo during this compression");
      gzip_memoized_body(&body)
    });
    assert_eq!(first.as_ref(), gzip_memoized_body(&body).as_slice());
    let kept = memo.lock().expect("the memo mutex is not poisoned").get(&key("/static/second.js"));
    assert!(kept.is_some(), "the second response's form is kept in the memo");
  }

  /// Drive one response whose body arrives in several messages and whose length it declares.
  async fn run_stream(
    uri: &str,
    etag: &str,
    declared: usize,
    encoding: ResponseEncoding,
    body: Body,
  ) -> (HeaderMap, Vec<u8>) {
    let response = Response::builder()
      .header(header::ETAG, etag)
      .header(header::CONTENT_LENGTH, declared)
      .header(header::CONTENT_TYPE, "text/plain")
      .body(body)
      .unwrap();
    let response = apply(encoding, &uri.parse().expect("the test URI parses"), "", response).await;
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    (headers, bytes)
  }

  /// One body split into two messages, as a file past `CHUNK_SIZE` arrives.
  fn split_body(text: String) -> Body {
    let (left, right) = text.split_at(text.len() / 2);
    let messages = vec![Ok::<_, std::io::Error>(Bytes::from(left.to_string())), Ok(Bytes::from(right.to_string()))];
    Body::from_stream(stream::iter(messages))
  }

  #[tokio::test]
  async fn a_multi_message_file_is_memoized_by_its_etag_and_length() {
    let length = MINIMUM_SIZE * 2;
    let first = "a".repeat(length);
    let (headers, compressed) =
      run_stream("/static/big.js", "\"v1\"", length, ResponseEncoding::Gzip, split_body(first.clone())).await;
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), &compressed.len().to_string());
    assert_eq!(inflated(&compressed), first);

    let (_, repeat) =
      run_stream("/static/big.js", "\"v1\"", length, ResponseEncoding::Gzip, split_body("b".repeat(length))).await;
    assert_eq!(repeat, compressed, "the ETag's version answers a repeat request that arrived in pieces");
  }

  #[tokio::test]
  async fn a_body_past_the_memo_cap_keeps_streaming() {
    // The memo's collect decision reads the declared Content-Length alone, so a declared length one
    // byte past the cap keeps a small body on the streamed path a real 256 KiB body takes.
    let text = "a".repeat(MINIMUM_SIZE + 1);
    let (headers, body) = run_stream(
      "/static/huge.js",
      "\"v1\"",
      MEMO_MAX_BODY_BYTES + 1,
      ResponseEncoding::Gzip,
      split_body(text.clone()),
    )
    .await;
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert!(headers.get(header::CONTENT_LENGTH).is_none(), "a streamed body carries no length");
    assert_eq!(inflated(&body), text);

    let (zstd_headers, zstd_body) = run_stream(
      "/static/huge.js",
      "\"v1\"",
      MEMO_MAX_BODY_BYTES + 1,
      ResponseEncoding::Zstd,
      split_body(text.clone()),
    )
    .await;
    assert_eq!(zstd_headers.get(header::CONTENT_ENCODING).unwrap(), "zstd");
    assert!(zstd_headers.get(header::CONTENT_LENGTH).is_none(), "a streamed body carries no length");
    assert_eq!(zstd_decoded(&zstd_body), text);
  }

  #[tokio::test]
  async fn an_empty_response_never_answers_a_later_body() {
    // A `HEAD` of a static file answers its headers with no body and the same ETag, so the memo must not keep that
    // empty body under the version's key.
    let (headers, head) =
      run_at("/static/c.js", Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::empty()).await;
    assert!(head.is_empty());
    assert!(headers.get(header::CONTENT_ENCODING).is_none());

    let text = "c".repeat(MINIMUM_SIZE * 2);
    let (_, get) =
      run_at("/static/c.js", Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(text.clone())).await;
    assert_eq!(inflated(&get), text, "the version's body is computed, not the empty one");
  }

  #[tokio::test]
  async fn a_response_without_an_etag_is_never_memoized() {
    let first = "a".repeat(MINIMUM_SIZE * 2);
    let (_, compressed) = run_at("/api/thing", None, ResponseEncoding::Gzip, "text/plain", Body::from(first)).await;
    let changed = "b".repeat(MINIMUM_SIZE * 2);
    let (_, repeat) = run_at("/api/thing", None, ResponseEncoding::Gzip, "text/plain", Body::from(changed)).await;
    assert_eq!(inflated(&compressed), "a".repeat(MINIMUM_SIZE * 2));
    assert_eq!(inflated(&repeat), "b".repeat(MINIMUM_SIZE * 2));
  }

  #[tokio::test]
  async fn the_first_message_decides_vary_and_compression() {
    let small = "x".repeat(MINIMUM_SIZE - 1);
    let (headers, body) = run(ResponseEncoding::Gzip, "text/plain", Body::from(small.clone())).await;
    assert!(headers.get(header::VARY).is_none() && headers.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body, small.as_bytes());

    let large = "y".repeat(MINIMUM_SIZE);
    let (headers, body) = run(ResponseEncoding::Identity, "text/plain", Body::from(large.clone())).await;
    assert_eq!(headers.get(header::VARY).unwrap(), "Accept-Encoding");
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body, large.as_bytes());

    let (headers, body) = run(ResponseEncoding::Gzip, "text/plain", Body::from(large.clone())).await;
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), &body.len().to_string());
    let mut inflated = String::new();
    flate2::read::GzDecoder::new(&body[..]).read_to_string(&mut inflated).unwrap();
    assert_eq!(inflated, large);

    let (headers, body) = run(ResponseEncoding::Zstd, "text/plain", Body::from(large.clone())).await;
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "zstd");
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), &body.len().to_string());
    assert_eq!(zstd_decoded(&body), large);

    let chunks = stream::iter(["a".repeat(10), "b".repeat(10)].map(|text| Ok::<_, std::io::Error>(Bytes::from(text))));
    let (headers, body) = run(ResponseEncoding::Gzip, "text/plain", Body::from_stream(chunks)).await;
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert!(headers.get(header::CONTENT_LENGTH).is_none());
    let mut inflated = String::new();
    flate2::read::GzDecoder::new(&body[..]).read_to_string(&mut inflated).unwrap();
    assert_eq!(inflated, format!("{}{}", "a".repeat(10), "b".repeat(10)));

    let chunks = stream::iter(["a".repeat(10), "b".repeat(10)].map(|text| Ok::<_, std::io::Error>(Bytes::from(text))));
    let (headers, body) = run(ResponseEncoding::Zstd, "text/plain", Body::from_stream(chunks)).await;
    assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "zstd");
    assert!(headers.get(header::CONTENT_LENGTH).is_none());
    assert_eq!(zstd_decoded(&body), format!("{}{}", "a".repeat(10), "b".repeat(10)));

    let (headers, _) = run(ResponseEncoding::Gzip, "image/png", Body::from(large.clone())).await;
    assert!(headers.get(header::VARY).is_none() && headers.get(header::CONTENT_ENCODING).is_none());
  }

  #[tokio::test]
  async fn alternating_codings_of_one_body_each_keep_their_form() {
    // Each coding keeps its own memoized form, so a client that alternates gzip and zstd reads both back: a changed
    // body under the same ETag gets the first body's bytes in each coding, which shows no coding was compressed again.
    let uri = "/static/alternating-codings.js";
    let first = "a".repeat(MINIMUM_SIZE * 2);
    let changed = "b".repeat(MINIMUM_SIZE * 2);
    let (_, gzip) = run_at(uri, Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(first.clone())).await;
    let (_, zstd) = run_at(uri, Some("\"v1\""), ResponseEncoding::Zstd, "text/plain", Body::from(first.clone())).await;
    for _ in 0..2 {
      let (_, again_gzip) =
        run_at(uri, Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(changed.clone())).await;
      let (_, again_zstd) =
        run_at(uri, Some("\"v1\""), ResponseEncoding::Zstd, "text/plain", Body::from(changed.clone())).await;
      assert_eq!(again_gzip, gzip, "the gzip form is kept across the switch");
      assert_eq!(again_zstd, zstd, "the zstd form is kept across the switch");
    }
    assert_eq!(inflated(&gzip), first);
    assert_eq!(zstd_decoded(&zstd), first);
  }

  #[tokio::test]
  async fn a_compressed_form_takes_its_own_etag_and_answers_a_request_for_it() {
    // The identity ETag names the identity body. The gzip form names itself `"<tag>-gzip"` (RFC 9110 section 8.8.3), and
    // a request that names that tag gets `304` with no body. A zstd request names its own tag, so the gzip tag does not
    // answer it.
    let uri = "/static/coded-etag.js";
    let text = "c".repeat(MINIMUM_SIZE * 2);
    let (headers, _) =
      run_at(uri, Some("\"v1\""), ResponseEncoding::Gzip, "text/plain", Body::from(text.clone())).await;
    assert_eq!(headers[header::ETAG], "\"v1-gzip\"");

    let (status, headers, body) = run_conditional(
      uri,
      Some("\"v1\""),
      ResponseEncoding::Gzip,
      "text/plain",
      Body::from(text.clone()),
      "\"v1-gzip\"",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(headers[header::ETAG], "\"v1-gzip\"");
    assert_eq!(headers[header::VARY], "Accept-Encoding");

    let (status, headers, _) =
      run_conditional(uri, Some("\"v1\""), ResponseEncoding::Zstd, "text/plain", Body::from(text), "\"v1-gzip\"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::ETAG], "\"v1-zstd\"");
  }

  #[tokio::test]
  async fn the_events_tail_window_negotiates_gzip_alone_through_the_transport() {
    // Each value goes through the composed app, so the transport sees the window the handler returns. The parent's coding
    // is the expected one for every value except three the head names: `gzip;q=0` and `x-gzip` are identity, since the
    // parent's substring match served them gzip, and `GZIP` is gzip at level four, where the parent's transport gave
    // level one.
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: synthetic-access-key\n")
      .expect("the credentials file");
    let (app, features) = crate::packages::composed_app(home.path());
    let session = features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic session".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("a synthetic session");
    let events = features.store.chat_events_path(&session.id);
    std::fs::create_dir_all(events.parent().expect("the session directory")).expect("create the session directory");
    let window = format!("{{\"type\":\"assistant\",\"content\":\"{}\"}}\n", "w".repeat(MINIMUM_SIZE));
    std::fs::write(&events, format!("{{\"type\":\"user\",\"content\":\"earlier\"}}\n{window}"))
      .expect("the events file");
    let uri = format!("/api/sessions/{}/events.jsonl?tail=1", session.id);

    // (Accept-Encoding, the wire coding the window takes: gzip when the client negotiates it, identity otherwise.)
    let cases: [(Option<&str>, Option<&str>); 8] = [
      (None, None),
      (Some("gzip"), Some("gzip")),
      (Some("zstd"), None),
      (Some("zstd, gzip"), Some("gzip")),
      (Some("br"), None),
      (Some("gzip;q=0"), None),
      (Some("x-gzip"), None),
      (Some("GZIP"), Some("gzip")),
    ];
    for (accept, wire) in cases {
      let mut request = Request::builder().uri(&uri).header(header::AUTHORIZATION, "Bearer synthetic-access-key");
      if let Some(accept) = accept {
        request = request.header(header::ACCEPT_ENCODING, accept);
      }
      let response = app.clone().oneshot(request.body(Body::empty()).expect("the request builds")).await;
      let response = response.expect("the window answers");
      assert_eq!(response.status(), StatusCode::OK, "Accept-Encoding {accept:?}");
      let coding = response.headers().get(header::CONTENT_ENCODING).map(|value| value.to_str().unwrap().to_string());
      assert_eq!(coding.as_deref(), wire, "the wire coding for Accept-Encoding {accept:?}");
      let bytes = response.into_body().collect().await.expect("the window body").to_bytes();
      let decoded = match wire {
        None => bytes.to_vec(),
        Some(_) => {
          let mut inflated = Vec::new();
          flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut inflated).expect("the window inflates");
          inflated
        }
      };
      assert_eq!(decoded, window.as_bytes(), "the decoded window for Accept-Encoding {accept:?}");
      if accept == Some("GZIP") {
        assert_eq!(bytes.as_ref(), gzip_level_four(window.as_bytes()), "uppercase GZIP takes gzip level four");
      }
    }
  }

  #[tokio::test]
  async fn the_status_answer_takes_gzip_alone_through_the_transport() {
    // The status answer negotiates gzip by the static assets' rule. A zstd-only client gets the identity body, and the
    // transport passes the answer through, so the coding is the handler's alone. `gzip;q=0` and `x-gzip` get identity.
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: synthetic-access-key\n")
      .expect("the credentials file");
    let (app, features) = crate::packages::composed_app(home.path());
    features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic-status".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic status session".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("a synthetic session");
    let cases: [(Option<&str>, Option<&str>); 6] = [
      (None, None),
      (Some("gzip"), Some("gzip")),
      (Some("zstd"), None),
      (Some("zstd, gzip"), Some("gzip")),
      (Some("gzip;q=0"), None),
      (Some("x-gzip"), None),
    ];
    for (accept, wire) in cases {
      let mut request = Request::builder()
        .uri("/api/sessions/status?filter=all")
        .header(header::AUTHORIZATION, "Bearer synthetic-access-key");
      if let Some(accept) = accept {
        request = request.header(header::ACCEPT_ENCODING, accept);
      }
      let response = app.clone().oneshot(request.body(Body::empty()).expect("the request builds")).await;
      let response = response.expect("the status answers");
      assert_eq!(response.status(), StatusCode::OK, "Accept-Encoding {accept:?}");
      let coding = response.headers().get(header::CONTENT_ENCODING).map(|value| value.to_str().unwrap().to_string());
      assert_eq!(coding.as_deref(), wire, "the wire coding for Accept-Encoding {accept:?}");
      let bytes = response.into_body().collect().await.expect("the status body").to_bytes();
      let plain = match wire {
        None => bytes.to_vec(),
        Some(_) => {
          let mut inflated = Vec::new();
          flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut inflated).expect("the status inflates");
          inflated
        }
      };
      serde_json::from_slice::<serde_json::Value>(&plain).expect("the status body is JSON");
    }
  }

  #[tokio::test]
  async fn the_events_full_file_takes_gzip_alone_through_the_transport() {
    // The full events file takes gzip alone, as the parent served it: gzip for a client that accepts it, whatever else
    // it accepts, and identity for a client that does not. The route marks its identity answer `HandlerNegotiated`, so
    // the transport passes the coding through instead of compressing the identity form itself.
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: synthetic-access-key\n")
      .expect("the credentials file");
    let (app, features) = crate::packages::composed_app(home.path());
    let session = features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic-events".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic events session".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("a synthetic session");
    let events = features.store.chat_events_path(&session.id);
    std::fs::create_dir_all(events.parent().expect("the session directory")).expect("create the session directory");
    let text = format!("{{\"type\":\"assistant\",\"content\":\"{}\"}}\n", "w".repeat(MINIMUM_SIZE));
    std::fs::write(&events, &text).expect("the events file");
    let uri = format!("/api/sessions/{}/events.jsonl", session.id);
    let cases: [(Option<&str>, Option<&str>); 5] = [
      (None, None),
      (Some("gzip"), Some("gzip")),
      (Some("zstd"), None),
      (Some("zstd, gzip"), Some("gzip")),
      (Some("gzip;q=0"), None),
    ];
    for (accept, wire) in cases {
      let mut request = Request::builder().uri(&uri).header(header::AUTHORIZATION, "Bearer synthetic-access-key");
      if let Some(accept) = accept {
        request = request.header(header::ACCEPT_ENCODING, accept);
      }
      let response = app.clone().oneshot(request.body(Body::empty()).expect("the request builds")).await;
      let response = response.expect("the events file answers");
      assert_eq!(response.status(), StatusCode::OK, "Accept-Encoding {accept:?}");
      let coding = response.headers().get(header::CONTENT_ENCODING).map(|value| value.to_str().unwrap().to_string());
      assert_eq!(coding.as_deref(), wire, "the wire coding for Accept-Encoding {accept:?}");
      let bytes = response.into_body().collect().await.expect("the events file body").to_bytes();
      let decoded = match wire {
        None => bytes.to_vec(),
        Some(_) => {
          let mut inflated = Vec::new();
          flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut inflated).expect("the events file inflates");
          inflated
        }
      };
      assert_eq!(decoded, text.as_bytes(), "the decoded events file for Accept-Encoding {accept:?}");
      if wire == Some("gzip") {
        assert_eq!(bytes.as_ref(), gzip_level_one(text.as_bytes()), "the full file is gzip level one");
      }
    }
  }
}
