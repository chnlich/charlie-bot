//! The request path's one-shot gzip deflators, and the brotli and zstd forms of a body a memo serves.
//!
//! A response pays the deflate once per body it builds, and a memo serves the repeats. The level-1 deflator covers
//! every per-response gzip body, and its byte count is one counter. The level-4 form serves the history form and the
//! events window of a client that takes gzip but not brotli, where repeated rows need its longer hash chain. A
//! per-response zstd body that no memo keeps takes the level-3 zstd form.
//!
//! A body a memo keeps also has a brotli form and a zstd form. A client that takes brotli takes the brotli form, and a
//! client that takes zstd without brotli takes the zstd form. Zstd compresses a page's markup and inline script smaller
//! than gzip does. The memo pays each form's slower compression once per body version.
//!
//! [`PageTail`] keeps the compressed forms of the bytes after a page's last substituted value, which every body of
//! the page shares.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::response::Response;
use brotli::CompressorWriter;
use bytes::Bytes;
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_core::text_repr::sha256_bytes_hex;
use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::{Compress, Compression as DeflateLevel, Crc, FlushCompress, Status};
use http::{HeaderMap, StatusCode, header};
use zstd::stream::write::Encoder;

use crate::brotli_form;
use crate::mimetypes_table::{
  APPLICATION_GZIP, APPLICATION_JSON, APPLICATION_MSWORD, APPLICATION_PDF,
  APPLICATION_VND_MS_POWERPOINT, APPLICATION_X_7Z_COMPRESSED, APPLICATION_ZIP, FONT_WOFF,
  IMAGE_GIF, IMAGE_HEIC, IMAGE_JPEG, IMAGE_PNG, IMAGE_VND_MICROSOFT_ICON, IMAGE_WEBP,
};

static LEVEL_ONE_BYTES_DEFLATED: AtomicU64 = AtomicU64::new(0);

/// The calls [`entity_tag`] has made, compiled in only for the test that counts an answer path's hashes.
#[cfg(feature = "hash-count")]
static ENTITY_TAG_HASHES: AtomicU64 = AtomicU64::new(0);

/// The smallest complete body worth deflating: `GZipMiddleware(minimum_size=1000)` of the transport, and the
/// smallest body a page compresses itself.
pub const MINIMUM_DEFLATE_BYTES: usize = 1000;

/// The server-sent event media type. The gzip skip list and the server's identity responder both exclude it, so the
/// name is spelled once here.
pub const TEXT_EVENT_STREAM: &str = "text/event-stream";

/// `_TRANSPORT_GZIP_SKIP_MEDIA_PREFIXES`: content types already entropy-coded, matched by prefix. A content type the
/// MIME table names is spelled there and read here.
pub const SKIP_MEDIA_PREFIXES: &[&str] = &[
  TEXT_EVENT_STREAM,
  IMAGE_GIF,
  IMAGE_HEIC,
  IMAGE_JPEG,
  IMAGE_PNG,
  IMAGE_WEBP,
  "image/x-icon",
  IMAGE_VND_MICROSOFT_ICON,
  "video/",
  "audio/",
  APPLICATION_PDF,
  APPLICATION_ZIP,
  "application/x-zip-compressed",
  APPLICATION_X_7Z_COMPRESSED,
  APPLICATION_GZIP,
  "application/x-gzip",
  "application/vnd.openxmlformats-officedocument",
  APPLICATION_VND_MS_POWERPOINT,
  APPLICATION_MSWORD,
  FONT_WOFF,
  "application/font-woff",
];

/// The weight a request's `Accept-Encoding` gives `coding`, or `None` when the header names no positive weight for it.
///
/// A coding named without a weight has full weight and `q=0` forbids it, so `gzip;q=0` is not acceptable. The wildcard
/// is not consulted: a request that names no coding of its own takes the identity body, as it did before this
/// negotiation existed. Every `Accept-Encoding` field line is read as one list (RFC 9110 section 5.3), and the last form
/// that names the coding sets its weight.
///
/// A line that is not visible ASCII names no coding. A malformed weight refuses its coding (see [`qvalue`]).
pub fn accepted_weight(headers: &HeaderMap, coding: &str) -> Option<f32> {
  let mut weight = None;
  for line in headers.get_all(header::ACCEPT_ENCODING) {
    for form in line.to_str().unwrap_or_default().split(',') {
      let mut parameters = form.split(';');
      let name = parameters.next().unwrap_or_default().trim();
      if !name.eq_ignore_ascii_case(coding) {
        continue;
      }
      let mut value = 1.0f32;
      for parameter in parameters {
        if let Some((key, text)) = parameter.trim().split_once('=')
          && key.trim().eq_ignore_ascii_case("q")
        {
          // The grammar puts no whitespace between the name and the `=`, so a spaced name is a malformed weight.
          value = if key.eq_ignore_ascii_case("q") { qvalue(text).unwrap_or(0.0) } else { 0.0 };
        }
      }
      weight = Some(value);
    }
  }
  weight.filter(|value| *value > 0.0)
}

/// The weight of a `q=` parameter, by the qvalue grammar of RFC 9110 section 12.4.2: `0` with up to three decimals, or
/// `1` with up to three zeros. Any other text is malformed.
///
/// Rule: identity is always a valid response, so a malformed q-value is a refusal of its coding, and `gzip;q=1.5`
/// gets identity rather than a guess at what the client meant.
fn qvalue(text: &str) -> Option<f32> {
  let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
  let decimals = fraction.len() <= 3 && fraction.bytes().all(|byte| byte.is_ascii_digit());
  let in_grammar = match whole {
    "0" => decimals,
    "1" => decimals && fraction.bytes().all(|byte| byte == b'0'),
    _ => false,
  };
  if !in_grammar {
    return None;
  }
  text.parse().ok()
}

/// A compressed response encoding, excluding identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompressedEncoding {
  Gzip,
  Zstd,
  Brotli,
}

impl CompressedEncoding {
  /// The HTTP `Content-Encoding` header value for this coding.
  pub fn content_encoding(self) -> &'static str {
    match self {
      Self::Gzip => "gzip",
      Self::Zstd => "zstd",
      Self::Brotli => "br",
    }
  }
}

/// The JSON response of an identity body: its `Content-Type` and `Content-Length`. The entity-tag layer names its
/// version.
pub fn json_bytes_response(body: Bytes) -> Response {
  Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header(header::CONTENT_LENGTH, body.len())
    .body(Body::from(body))
    .expect("a JSON response builds")
}

/// The response of a body a handler compressed to `coding`: its `Content-Type` and `Content-Length`, the coding's
/// `Content-Encoding`, `Vary: Accept-Encoding`, and `coded_tag`, the form's entity tag from [`coded_entity_tag`]: the
/// identity body's tag with the coding's name.
pub fn coded_response(
  content_type: &str,
  body: Bytes,
  coding: CompressedEncoding,
  coded_tag: &str,
) -> Response {
  Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, content_type)
    .header(header::CONTENT_LENGTH, body.len())
    .header(header::CONTENT_ENCODING, coding.content_encoding())
    .header(header::VARY, ACCEPT_ENCODING)
    .header(header::ETAG, coded_tag)
    .body(Body::from(body))
    .expect("a coded response builds")
}

/// A response extension that marks a response whose handler negotiated its own content coding. The transport passes
/// such a response through untouched, so a client the handler sent identity still gets identity. Only a response that
/// names its coded tag is the exception: the gzip layer's early check can answer it 304 before the pass-through.
#[derive(Clone, Copy, Debug)]
pub struct HandlerNegotiated;

/// The entity tag a response takes when `coding` changes its representation: the tag with the coding's name before its
/// closing quote, as in `"<hex>-zstd"`. Each coding of one body has its own tag (RFC 9110 section 8.8.3).
pub fn coded_entity_tag(tag: &str, coding: CompressedEncoding) -> String {
  let unquoted =
    tag.strip_suffix('"').expect("a server-set entity tag ends with its closing quote");
  format!("{unquoted}-{}\"", coding.content_encoding())
}

/// The entity tag of a body: the first 128 bits of its SHA-256, in the quoted form an `ETag` header carries. The
/// entity-tag layer names an identity answer with this tag, and every coded form of the same body starts from it.
pub fn entity_tag(body: &[u8]) -> String {
  #[cfg(feature = "hash-count")]
  ENTITY_TAG_HASHES.fetch_add(1, Ordering::Relaxed);
  let hex = &sha256_bytes_hex(body)[..32];
  format!("\"{hex}\"")
}

/// The entity tag of the `coding` form of the body bytes `identity`, the bytes this function receives: the entity tag
/// of those identity bytes with the coding's name (RFC 9110 section 8.8.3).
pub fn coded_body_tag(identity: &[u8], coding: CompressedEncoding) -> String {
  coded_entity_tag(&entity_tag(identity), coding)
}

/// The encoding a response body travels in: the smallest form the request names as acceptable.
///
/// A form with a higher weight wins. Equal weights take `Brotli` over `Zstd` over `Gzip`, the order of the forms' sizes
/// on the dynamic bodies (see `brotli_form`). A form the request does not name, or names with `q=0`, is not acceptable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResponseEncoding {
  Identity,
  Gzip,
  Zstd,
  Brotli,
}

impl ResponseEncoding {
  /// The encoding a request's `Accept-Encoding` prefers among the forms a response keeps.
  pub fn for_request(headers: &HeaderMap) -> ResponseEncoding {
    let forms = [
      (accepted_weight(headers, "br"), ResponseEncoding::Brotli),
      (accepted_weight(headers, "zstd"), ResponseEncoding::Zstd),
      (accepted_weight(headers, "gzip"), ResponseEncoding::Gzip),
    ];
    // An accepted form has a weight above zero, so the first accepted form beats identity, and a later form takes over
    // only with a strictly higher weight.
    let mut best = (0.0f32, ResponseEncoding::Identity);
    for (weight, encoding) in forms {
      if let Some(weight) = weight
        && weight > best.0
      {
        best = (weight, encoding);
      }
    }
    best.1
  }

  /// The encoding a request takes when only gzip is negotiated: gzip when the request accepts it, else identity.
  pub fn for_gzip_request(headers: &HeaderMap) -> ResponseEncoding {
    match accepted_weight(headers, "gzip") {
      Some(_) => ResponseEncoding::Gzip,
      None => ResponseEncoding::Identity,
    }
  }

  /// The encoding an events window takes: brotli when the request accepts it, else what
  /// [`ResponseEncoding::for_gzip_request`] gives. A window's handler negotiates this itself, so the transport passes
  /// the window through.
  pub fn for_window_request(headers: &HeaderMap) -> ResponseEncoding {
    match accepted_weight(headers, "br") {
      Some(_) => ResponseEncoding::Brotli,
      None => Self::for_gzip_request(headers),
    }
  }

  /// The compressed coding when the request accepts compression, or `None` for identity.
  pub fn compressed(self) -> Option<CompressedEncoding> {
    match self {
      Self::Identity => None,
      Self::Gzip => Some(CompressedEncoding::Gzip),
      Self::Zstd => Some(CompressedEncoding::Zstd),
      Self::Brotli => Some(CompressedEncoding::Brotli),
    }
  }
}

/// Incremental compressor for streamed responses whose whole body is not buffered.
pub enum StreamCompressor {
  Gzip(GzEncoder<Vec<u8>>),
  Zstd(Encoder<'static, Vec<u8>>),
  Brotli(Box<CompressorWriter<Vec<u8>>>),
}

impl StreamCompressor {
  /// Starts a stream compressor for `encoding` at the fast streaming level.
  pub fn new(encoding: CompressedEncoding) -> Self {
    match encoding {
      CompressedEncoding::Gzip => Self::Gzip(GzEncoder::new(Vec::new(), DeflateLevel::new(1))),
      CompressedEncoding::Zstd => {
        Self::Zstd(Encoder::new(Vec::new(), ZSTD_FAST_LEVEL).expect("a zstd encoder builds"))
      }
      CompressedEncoding::Brotli => Self::Brotli(Box::new(crate::brotli_form::stream_writer())),
    }
  }

  /// Compresses `chunk` and returns any output bytes produced so far.
  pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
    match self {
      Self::Gzip(encoder) => {
        encoder.write_all(chunk).expect("writing to a Vec cannot fail");
        std::mem::take(encoder.get_mut())
      }
      Self::Zstd(encoder) => {
        encoder.write_all(chunk).expect("writing to a Vec cannot fail");
        std::mem::take(encoder.get_mut())
      }
      Self::Brotli(encoder) => {
        encoder.write_all(chunk).expect("writing to a Vec cannot fail");
        std::mem::take(encoder.get_mut())
      }
    }
  }

  /// Flushes and finalizes the compressed stream.
  pub fn finish(self) -> Vec<u8> {
    match self {
      Self::Gzip(encoder) => encoder.finish().expect("finishing into a Vec cannot fail"),
      Self::Zstd(encoder) => encoder.finish().expect("finishing into a Vec cannot fail"),
      Self::Brotli(encoder) => encoder.into_inner(),
    }
  }
}

/// The level-1 gzip form of *data*. The output is deterministic for equal input, with the gzip header's mtime
/// field zeroed.
pub fn gzip_level_one(data: &[u8]) -> Vec<u8> {
  LEVEL_ONE_BYTES_DEFLATED.fetch_add(data.len() as u64, Ordering::Relaxed);
  compress(data, 1)
}

/// The level-4 gzip form, used by the events window of a gzip client and the history form.
///
/// Level 1 keeps the fastest deflate, but its short hash chain misses the long matches of a large body built from
/// near-identical rows. Its output can then run well past the level-9 form's. Level 4 recovers that size for a small
/// fraction of the level-9 cost.
pub fn gzip_level_four(data: &[u8]) -> Vec<u8> {
  compress(data, 4)
}

/// The gzip levels a memoized body deflates at. The smaller form is the one the memo keeps.
///
/// Level 9 is not the smaller form of every body with this backend. On the 14,451-row status answer of the mock home,
/// level 9 produces 352,154 bytes where level 8 produces 308,813 (14.03% more). On that answer, level 8 takes 18 ms
/// and level 9 takes 24 ms. On the chat page body the level-9 form is 287 bytes smaller than the level-8 one (0.3%).
/// The level a body prefers depends on the body, so a memoized body deflates at both and keeps the smaller form.
const MEMOIZED_LEVELS: [u32; 2] = [9, 8];

/// The smallest gzip form of a body a memo serves on every repeat request.
///
/// The memo keeps the output, so the deflates pay once per body version, and every repeat request reads the smaller
/// bytes. On the 14,451-session mock home's chat page, the level-1 form is 143,335 bytes and the memoized form is
/// 98,761 (31.1% smaller). The second deflate costs the level-8 form's own time once per version, which the repeat
/// requests do not pay.
pub fn gzip_memoized_body(data: &[u8]) -> Vec<u8> {
  let mut forms = MEMOIZED_LEVELS.iter().map(|level| compress(data, *level));
  let first = forms.next().expect("MEMOIZED_LEVELS is not empty");
  forms.fold(first, |smallest, form| if form.len() < smallest.len() { form } else { smallest })
}

/// The zstd level of a large or unmemoized body compressed at request time.
pub const ZSTD_FAST_LEVEL: i32 = 3;

/// The level-3 zstd form of a large or unmemoized body.
pub fn zstd_fast_body(data: &[u8]) -> Vec<u8> {
  zstd::encode_all(data, ZSTD_FAST_LEVEL).expect("compressing into a Vec cannot fail")
}

/// The zstd level of a dynamic API body a memo keeps: the session listings (whole and compact) and the search and tree
/// answers. Each of them sets its own `Content-Encoding`, so the transport memo passes it through rather than
/// compressing it again. The status answer takes gzip, and the events tail takes brotli (`brotli_form::memo_body`) or
/// gzip level four.
pub const ZSTD_DYNAMIC_LEVEL: i32 = 9;

/// The level-9 zstd form of a dynamic API body.
pub fn zstd_dynamic_body(data: &[u8]) -> Vec<u8> {
  zstd::encode_all(data, ZSTD_DYNAMIC_LEVEL).expect("compressing into a Vec cannot fail")
}

/// The zstd level of a bootstrap payload and a concurrency history body that a request builds.
///
/// At this level both bodies are smaller than the gzip forms the parent served. The events tail does not use this
/// level: it takes brotli or gzip level four (see `gzip_level_four`).
pub const ZSTD_REQUEST_LEVEL: i32 = 6;

/// The [`ZSTD_REQUEST_LEVEL`] zstd form of a body a request builds.
pub fn zstd_request_body(data: &[u8]) -> Vec<u8> {
  zstd::encode_all(data, ZSTD_REQUEST_LEVEL).expect("compressing into a Vec cannot fail")
}

/// The zstd level for every memoized body whose cache key is session or data: the transport memo's bodies (`gzip.rs`),
/// whole and tail page bodies (`routes/pages.rs` and [`PageTail`]), and templated page bodies
/// (`templating/page_compression.rs`). Level 19 is reserved for release-keyed bodies; this code has none.
///
/// A transport memo body is a complete `200` body that names its ETag and fits the memo's input bound, whatever its
/// content type. The transport checks neither the method nor the content type. The ETag layer (`etag.rs`) tags only
/// `GET` answers, so a response of another method takes this level only when its handler names an ETag itself.
///
/// Such a body compresses again whenever its data changes, so its level has to stay cheap for each change. The
/// transport memo's ETag names a body's data version, and a page body's key holds the data it was built from. On host3
/// a 256 KiB body has a median of 1.07 ms at this level. Of the levels measured there (1, 3, 6, 9, 12, 15 and
/// 19), this is the highest whose median is at most 2.0 ms: levels 12, 15 and 19 take 11.62, 19.26 and 73.37 ms.
pub const DATA_MEMO_LEVEL: i32 = 9;

/// The [`DATA_MEMO_LEVEL`] zstd form of a memoized body whose cache key is session or data.
pub fn zstd_data_memo_body(data: &[u8]) -> Vec<u8> {
  zstd::encode_all(data, DATA_MEMO_LEVEL).expect("compressing into a Vec cannot fail")
}

/// The zstd level of a page head, the part of a body that changes with the request.
///
/// The head is deflated on every request that serves it, so its level pays per request. On the mock home's
/// 80,772-byte chat page head (version 2) level 19 takes 45.9 ms and saves 743 bytes over level 9, which takes
/// 1.1 ms. Levels 12 and 15 already cost 11.0 and 18.5 ms for the smaller form.
const ZSTD_HEAD_LEVEL: i32 = 9;

/// The gzip level of a page head, the part of a body that a request builds.
///
/// A head deflates on every request that builds a body, so its level pays per request, while the bytes it saves reach
/// a client once per body. On the mock home's 80,772-byte chat page head (version 2) level 9 spends about 0.3 ms more
/// than level 6 for 87 fewer bytes. The head therefore takes level 6.
const GZIP_HEAD_LEVEL: u32 = 6;

/// The gzip level of a page tail: the bytes every body of a page version ends with.
///
/// The tail's deflate is built once per page version and appended to every body that version serves, so it takes the
/// smallest form. On the mock home's 316 KB chat page tail level 9 spends 2.5 ms once for 239 fewer bytes than level 6.
const GZIP_TAIL_LEVEL: u32 = 9;

/// The ten bytes of a gzip member's header: no name, comment or extra field, no modification time, no compression flag,
/// and an unknown operating system. A member's head and its tail deflate at different levels, so one flag cannot name
/// both.
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff];

/// The compressed forms of a page's static tail: the bytes a page's bodies end with in common.
///
/// The tail is the same bytes in every body a page serves, so its deflate is built once and appended to the form of
/// the head that request built. A gzip member cannot be continued after its end: Chrome and curl stop at the first
/// member's end and drop the rest. The head's stream therefore ends with a full flush, which resets the deflate
/// history and ends the block. The tail's deflate — built from a fresh deflator — decodes after it in the same
/// member. A zstd stream carries frames, and a decoder reads the frames in turn, so the tail travels as its own
/// frame. A brotli decoder stops at the first end marker, so the head and the tail join into one stream. The
/// boundary costs the matches that crossed it. On the mock home's chat page (version 2) a 371,088-byte
/// body's gzip form grows from 93,988 to 94,881 bytes when the tail splits off.
pub struct PageTail {
  tail: Vec<u8>,
  deflate: Vec<u8>,
  crc: Crc,
  zstd: Option<Vec<u8>>,
  brotli: Option<Vec<u8>>,
}

impl PageTail {
  /// The compressed forms of `tail`'s bytes, with zstd built on first use and brotli by [`PageTail::build_brotli`].
  pub fn new(tail: &[u8]) -> PageTail {
    let mut crc = Crc::new();
    crc.update(tail);
    PageTail {
      tail: tail.to_vec(),
      deflate: deflate_of(tail, GZIP_TAIL_LEVEL),
      crc,
      zstd: None,
      brotli: None,
    }
  }

  /// Whether this entry holds the forms of `tail`'s bytes.
  pub fn holds(&self, tail: &[u8]) -> bool {
    self.tail == tail
  }

  /// The tail's bytes.
  pub fn bytes(&self) -> &[u8] {
    &self.tail
  }

  /// The tail's length in bytes.
  pub fn len(&self) -> usize {
    self.tail.len()
  }

  /// Whether the tail holds no bytes.
  pub fn is_empty(&self) -> bool {
    self.tail.is_empty()
  }

  /// The gzip member carrying `head` and this tail.
  pub fn gzip(&self, head: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(GZIP_HEADER.len() + head.len() / 5 + self.deflate.len() + 8);
    out.extend_from_slice(&GZIP_HEADER);
    deflate_head_into(&mut out, head);
    out.extend_from_slice(&self.deflate);
    let mut crc = Crc::new();
    crc.update(head);
    crc.combine(&self.crc);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(&((head.len() + self.tail.len()) as u32).to_le_bytes());
    out
  }

  /// The zstd stream carrying `head` in its first frame and this tail in its second.
  pub fn zstd(&mut self, head: &[u8]) -> Vec<u8> {
    let tail = self.zstd.get_or_insert_with(|| zstd_data_memo_body(&self.tail));
    let mut out = zstd::encode_all(head, ZSTD_HEAD_LEVEL).expect("a zstd frame builds");
    out.extend_from_slice(tail);
    out
  }

  /// Builds the tail's brotli form. It takes hundreds of milliseconds on a chat page tail, so call it outside any
  /// lock a request takes.
  pub fn build_brotli(&mut self) {
    self.brotli = Some(brotli_form::page_tail(&self.tail));
  }

  /// The brotli stream carrying `head` and this tail, `None` until [`PageTail::build_brotli`] has run. The two travel
  /// in one stream, because a decoder stops at its first end marker.
  pub fn brotli(&self, head: &[u8]) -> Option<Vec<u8>> {
    let tail = self.brotli.as_ref()?;
    let mut out = brotli_form::page_head(head);
    out.extend_from_slice(tail);
    Some(out)
  }
}

/// The raw deflate form of `data`, an ended stream a page tail can be appended after a full flush.
fn deflate_of(data: &[u8], level: u32) -> Vec<u8> {
  let mut encoder = DeflateEncoder::new(Vec::new(), DeflateLevel::new(level));
  encoder.write_all(data).expect("writing to a Vec cannot fail");
  encoder.finish().expect("finishing into a Vec cannot fail")
}

/// Append `head`'s deflate to `out`, ending it with a full flush so a tail deflates from a fresh history after it.
///
/// A full flush reports `Ok` while its output still fills the chunk, so the flush has completed only when a call
/// leaves room in the chunk. Breaking on the first `Ok` cut the head's stream short at 8 KiB.
fn deflate_head_into(out: &mut Vec<u8>, head: &[u8]) {
  let mut compressor = Compress::new(DeflateLevel::new(GZIP_HEAD_LEVEL), false);
  let mut chunk = [0u8; 8192];
  let mut consumed = 0;
  loop {
    let flush = if consumed < head.len() { FlushCompress::None } else { FlushCompress::Full };
    let before_in = compressor.total_in();
    let before_out = compressor.total_out();
    let status = compressor
      .compress(&head[consumed..], &mut chunk, flush)
      .expect("compressing into a Vec cannot fail");
    consumed += (compressor.total_in() - before_in) as usize;
    let produced = (compressor.total_out() - before_out) as usize;
    out.extend_from_slice(&chunk[..produced]);
    if status == Status::BufError || (flush == FlushCompress::Full && produced == chunk.len()) {
      continue;
    }
    if flush == FlushCompress::Full {
      break;
    }
  }
}

fn compress(data: &[u8], level: u32) -> Vec<u8> {
  let mut encoder = GzEncoder::new(Vec::new(), DeflateLevel::new(level));
  encoder.write_all(data).expect("writing to a Vec cannot fail");
  encoder.finish().expect("finishing into a Vec cannot fail")
}

/// The request-path bytes fed to the level-1 deflator since server start.
pub fn level_one_bytes_deflated() -> u64 {
  LEVEL_ONE_BYTES_DEFLATED.load(Ordering::Relaxed)
}

/// The calls [`entity_tag`] has made since process start, for the test that counts an answer path's hashes.
#[cfg(feature = "hash-count")]
#[doc(hidden)]
pub fn entity_tag_hashes() -> u64 {
  ENTITY_TAG_HASHES.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
  use std::io::Read;

  use flate2::read::GzDecoder;
  use http::HeaderValue;

  use super::*;

  #[test]
  fn a_request_negotiates_response_encoding_by_weight_with_brotli_then_zstd_on_ties() {
    let headers = |value: &'static str| {
      let mut headers = HeaderMap::new();
      if !value.is_empty() {
        headers.insert(header::ACCEPT_ENCODING, value.parse().unwrap());
      }
      headers
    };
    assert_eq!(ResponseEncoding::for_request(&headers("")), ResponseEncoding::Identity);
    assert_eq!(ResponseEncoding::for_request(&headers("br, deflate")), ResponseEncoding::Brotli);
    assert_eq!(ResponseEncoding::for_request(&headers("gzip, deflate")), ResponseEncoding::Gzip);
    assert_eq!(
      ResponseEncoding::for_request(&headers("gzip, deflate, br, zstd")),
      ResponseEncoding::Brotli
    );
    assert_eq!(ResponseEncoding::for_request(&headers("gzip, zstd, br")), ResponseEncoding::Brotli);
    assert_eq!(ResponseEncoding::for_request(&headers("br;q=0.5, zstd")), ResponseEncoding::Zstd);
    assert_eq!(
      ResponseEncoding::for_request(&headers("zstd;q=0.5, gzip;q=1")),
      ResponseEncoding::Gzip
    );
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=0, zstd")), ResponseEncoding::Zstd);
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=0")), ResponseEncoding::Identity);
    assert_eq!(
      ResponseEncoding::for_request(&headers("zstd;q=0, gzip;q=0.2")),
      ResponseEncoding::Gzip
    );
  }

  #[test]
  fn a_malformed_weight_refuses_its_coding_and_every_field_line_is_read() {
    let headers = |value: &'static str| {
      let mut headers = HeaderMap::new();
      headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
      headers
    };
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=x")), ResponseEncoding::Identity);
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=x, zstd")), ResponseEncoding::Zstd);
    for malformed in
      ["gzip;q=1.5", "gzip;q=inf", "gzip;q=NaN", "gzip;q=1.001", "gzip;q=0.1234", "gzip;q=+1"]
    {
      assert_eq!(
        ResponseEncoding::for_request(&headers(malformed)),
        ResponseEncoding::Identity,
        "{malformed}"
      );
    }
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=1.000")), ResponseEncoding::Gzip);
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;q=0.001")), ResponseEncoding::Gzip);
    assert_eq!(ResponseEncoding::for_request(&headers("gzip;Q=0.5")), ResponseEncoding::Gzip);
    assert_eq!(
      ResponseEncoding::for_request(&headers("gzip; q=0.5")),
      ResponseEncoding::Gzip,
      "OWS after the ; is valid"
    );
    for spaced in ["gzip;q =0.5", "gzip;q = 0.5", "gzip;q =0", "gzip;Q =1"] {
      assert_eq!(
        ResponseEncoding::for_request(&headers(spaced)),
        ResponseEncoding::Identity,
        "{spaced}"
      );
    }
    assert_eq!(
      ResponseEncoding::for_request(&headers("gzip;q=x, gzip")),
      ResponseEncoding::Gzip,
      "a later form sets the weight"
    );
    assert_eq!(
      ResponseEncoding::for_request(&headers("gzip, gzip;q=1.5")),
      ResponseEncoding::Identity,
      "a later malformed weight refuses"
    );
    let mut lines = HeaderMap::new();
    lines.append(header::ACCEPT_ENCODING, HeaderValue::from_static("deflate"));
    lines.append(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
    assert_eq!(ResponseEncoding::for_request(&lines), ResponseEncoding::Gzip);
    let mut not_ascii = HeaderMap::new();
    not_ascii.append(header::ACCEPT_ENCODING, HeaderValue::from_bytes(b"gzip\xff").unwrap());
    assert_eq!(ResponseEncoding::for_request(&not_ascii), ResponseEncoding::Identity);
  }

  #[test]
  fn a_stream_compressor_round_trips_both_gzip_and_zstd() {
    let chunks: [&[u8]; 3] = [b"alpha ", b"beta ", b"gamma"];
    let mut gzip = StreamCompressor::new(CompressedEncoding::Gzip);
    let mut gzip_bytes = Vec::new();
    for chunk in chunks {
      gzip_bytes.extend_from_slice(&gzip.push(chunk));
    }
    gzip_bytes.extend_from_slice(&gzip.finish());
    let mut decoded_gzip = String::new();
    GzDecoder::new(gzip_bytes.as_slice()).read_to_string(&mut decoded_gzip).unwrap();
    assert_eq!(decoded_gzip, "alpha beta gamma");

    let mut zstd = StreamCompressor::new(CompressedEncoding::Zstd);
    let mut zstd_bytes = Vec::new();
    for chunk in chunks {
      zstd_bytes.extend_from_slice(&zstd.push(chunk));
    }
    zstd_bytes.extend_from_slice(&zstd.finish());
    let decoded_zstd = zstd::decode_all(zstd_bytes.as_slice()).unwrap();
    assert_eq!(decoded_zstd, b"alpha beta gamma");
  }

  #[test]
  fn an_etag_names_each_coding_of_one_body() {
    assert_eq!(coded_entity_tag("\"abc\"", CompressedEncoding::Gzip), "\"abc-gzip\"");
    assert_eq!(coded_entity_tag("\"abc\"", CompressedEncoding::Zstd), "\"abc-zstd\"");
  }

  #[test]
  fn each_call_charges_its_input_bytes() {
    let body = b"synthetic body for the deflated byte count".repeat(50);
    let before = level_one_bytes_deflated();
    let compressed = gzip_level_one(&body);
    assert_eq!(level_one_bytes_deflated() - before, body.len() as u64);
    let before = level_one_bytes_deflated();
    let again = gzip_level_one(&body);
    assert_eq!(level_one_bytes_deflated() - before, body.len() as u64);
    assert_eq!(compressed, again, "equal input deflates to equal bytes");
  }

  #[test]
  fn the_zstd_form_decodes_to_its_body_and_is_smaller_than_the_gzip_form() {
    let body = b"<div class=\"page\"><script>const answer = 42;</script></div>\n".repeat(200);
    let zstd = zstd_data_memo_body(&body);
    let decoded = zstd::decode_all(zstd.as_slice()).expect("the zstd form decodes");
    assert_eq!(decoded, body, "the zstd form decodes to the body it compressed");
    assert!(
      zstd.len() < gzip_memoized_body(&body).len(),
      "the memo's zstd form is smaller than its gzip form"
    );
  }

  #[test]
  fn a_memoized_body_takes_the_smaller_of_the_two_levels() {
    // A body of near-identical Han-heavy rows has the shape of a status answer. On such a body this backend's
    // level 9 runs past its level 8, so the memoized form is the smaller of the two, not the level-9 form alone.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut body = String::new();
    for index in 0..200 {
      let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        char::from_u32(0x4E00 + (state % 0x5000) as u32).expect("the Han block holds scalar values")
      };
      let goal: String = std::iter::repeat_with(&mut next).take(160).collect();
      body.push_str(&format!("{{\"id\":\"{index:08x}\",\"goal\":\"{goal}\"}}\n"));
    }
    let smallest = [8u32, 9]
      .map(|level| compress(body.as_bytes(), level))
      .into_iter()
      .min_by_key(Vec::len)
      .expect("two forms");
    let memoized = gzip_memoized_body(body.as_bytes());
    assert_eq!(memoized, smallest, "the memoized form is the smaller of the two levels'");
    let mut decoded = String::new();
    GzDecoder::new(memoized.as_slice()).read_to_string(&mut decoded).unwrap();
    assert_eq!(decoded, body, "the memoized form decodes to the body it compressed");
  }

  /// The static tail every body of the synthetic page carries.
  const PAGE_TAIL: &str =
    "<script>const tail = 1;</script><style>.page { color: #333; }</style></article></body></html>";

  /// A head whose deflate runs past the output chunk, as a served page's head does.
  fn large_head() -> Vec<u8> {
    let mut state = 0x1234_5678u32;
    (0..120_000)
      .map(|_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
      })
      .collect()
  }

  #[test]
  fn a_page_tail_rides_after_a_head_in_one_gzip_member() {
    let tail = PageTail::new(PAGE_TAIL.as_bytes());
    for head in [b"<html><body><article data-session=\"one\">".to_vec(), large_head()] {
      let member = tail.gzip(&head);
      let mut decoded = Vec::new();
      GzDecoder::new(member.as_slice())
        .read_to_end(&mut decoded)
        .expect("a gzip member carrying a head and a tail decodes");
      assert_eq!(decoded, [head.as_slice(), PAGE_TAIL.as_bytes()].concat());
      assert_eq!(tail.gzip(&head), member, "the same head and tail build the same member");
    }
  }

  #[test]
  fn the_tail_form_does_not_depend_on_the_head_it_follows() {
    // Two heads of different lengths and bytes. The full flush ends the head's stream, so both members carry the
    // tail's own deflate and each decodes to its head plus the same tail.
    let tail = PageTail::new(PAGE_TAIL.as_bytes());
    let heads: [&[u8]; 2] = [
      b"<html><body>",
      b"<html><body><article data-session=\"another session with a longer name\">",
    ];
    let deflate = deflate_of(PAGE_TAIL.as_bytes(), GZIP_TAIL_LEVEL);
    for head in heads {
      let member = tail.gzip(head);
      assert!(
        member.windows(deflate.len()).any(|window| window == deflate.as_slice()),
        "the member carries the tail's one deflate"
      );
      let mut decoded = String::new();
      GzDecoder::new(member.as_slice()).read_to_string(&mut decoded).expect("the member decodes");
      assert_eq!(decoded.as_bytes(), [head, PAGE_TAIL.as_bytes()].concat());
    }
  }

  #[test]
  fn a_brotli_tail_decodes_after_different_heads_in_one_stream() {
    let mut tail = PageTail::new(PAGE_TAIL.as_bytes());
    tail.build_brotli();
    for head in [Vec::new(), b"<html><body>".to_vec(), large_head()] {
      let stream = tail.brotli(&head).expect("the form is built");
      let mut decoded = Vec::new();
      brotli::BrotliDecompress(&mut stream.as_slice(), &mut decoded).expect("one stream decodes");
      assert_eq!(decoded, [head.as_slice(), PAGE_TAIL.as_bytes()].concat());
    }
  }

  #[test]
  fn a_page_tail_rides_after_a_head_in_the_next_zstd_frame() {
    let mut tail = PageTail::new(PAGE_TAIL.as_bytes());
    let head = b"<html><body><article data-session=\"one\">";
    let stream = tail.zstd(head);
    let decoded =
      zstd::decode_all(stream.as_slice()).expect("a zstd stream carrying two frames decodes");
    assert_eq!(decoded, [head.as_slice(), PAGE_TAIL.as_bytes()].concat());
  }
}
