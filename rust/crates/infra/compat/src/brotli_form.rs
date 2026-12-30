//! The brotli forms of a dynamic response body, for a client whose `Accept-Encoding` names `br`.
//!
//! A memoized body compresses once per body version at [`MEMO_QUALITY`], and every repeat request reads the stored
//! bytes. A body built per request, or streamed, compresses at [`FAST_QUALITY`]. The chat page keeps that quality for
//! its live data. Once a page's shared tail is compressed, only a page's head needs a fresh encoder.
//!
//! The qualities were measured with Node's brotli encoder (libbrotli 1.0.9, window 2^22) on the saved bodies of the
//! mock home survey (DATA_VERSION 14):
//!
//! - the chat document, 376,322 bytes: quality 9 gives 88,154 bytes in 17 ms, quality 10 gives 83,122 bytes in 113 ms,
//!   and quality 11 gives 81,789 bytes in 294 ms;
//! - the search sidebar, 52,501 bytes: quality 6 gives 9,216 bytes in 0.7 ms, quality 10 gives 8,477 bytes in 7 ms, and
//!   quality 11 gives 8,376 bytes in 20 ms.
//!
//! Quality 11 saves 1,333 bytes over quality 10 on the chat document and costs 181 ms more per body version. The bench
//! link carries about 12.5 KB per second, so those bytes save about 107 ms on it.

use brotli::CompressorWriter;
use brotli::enc::BrotliEncoderParams;

/// The brotli quality of a memoized body, paid once per body version.
pub const MEMO_QUALITY: u32 = 10;

/// The brotli quality of a body built or streamed on each request.
pub const FAST_QUALITY: u32 = 6;

/// The quality of a page's shared tail. The scripts survive many changes of session, so the cost of the smallest form
/// is paid once: 0.6 s on a 509 KB chat page tail, for 8 KB less than the page compressed whole at [`FAST_QUALITY`].
const TAIL_QUALITY: u32 = 11;

/// The brotli window, in bits: 2^22 bytes, the size the library uses by default.
const LGWIN: u32 = 22;

/// The output buffer of a streaming compressor, in bytes.
const STREAM_BUFFER_BYTES: usize = 4096;

/// The brotli form of a memoized body, at [`MEMO_QUALITY`].
pub fn memo_body(data: &[u8]) -> Vec<u8> {
  with_quality(data, MEMO_QUALITY)
}

/// The brotli form of a body built on each request, at [`FAST_QUALITY`].
pub fn fast_body(data: &[u8]) -> Vec<u8> {
  with_quality(data, FAST_QUALITY)
}

/// A streaming brotli compressor at [`FAST_QUALITY`]. Its bytes are read with `get_mut` as they are produced, and
/// `into_inner` ends the stream.
pub fn stream_writer() -> CompressorWriter<Vec<u8>> {
  CompressorWriter::new(Vec::new(), STREAM_BUFFER_BYTES, FAST_QUALITY, LGWIN)
}

/// The brotli form of `data` at `quality`, at the window every form in this module uses. The output is deterministic
/// for equal input and quality, so a test recompresses a served body at its table quality to check it.
pub fn with_quality(data: &[u8], quality: u32) -> Vec<u8> {
  compress(data, parameters(data, quality))
}

/// A bare, appendable head writes the window header and stops on a byte boundary before the final block.
pub(super) fn page_head(data: &[u8]) -> Vec<u8> {
  let mut params = parameters(data, FAST_QUALITY);
  params.appendable = true;
  params.bare_stream = true;
  compress(data, params)
}

/// A bare, catable tail omits the header and makes no references to the preceding head's history.
pub(super) fn page_tail(data: &[u8]) -> Vec<u8> {
  let mut params = parameters(data, TAIL_QUALITY);
  params.catable = true;
  params.bare_stream = true;
  let mut tail = compress(data, params);
  // Both bare streams omit the final block. ISLAST and ISLASTEMPTY close the joined stream.
  tail.push(0x03);
  tail
}

fn parameters(data: &[u8], quality: u32) -> BrotliEncoderParams {
  BrotliEncoderParams {
    quality: quality as i32,
    lgwin: LGWIN as i32,
    size_hint: data.len(),
    ..Default::default()
  }
}

fn compress(data: &[u8], params: BrotliEncoderParams) -> Vec<u8> {
  let mut out = Vec::new();
  brotli::BrotliCompress(&mut &data[..], &mut out, &params)
    .expect("compressing into a Vec cannot fail");
  out
}

#[cfg(test)]
mod tests {
  use std::io::Write;
  use std::path::{Path, PathBuf};

  use super::*;

  /// The brotli copies under `directory`, at any depth.
  fn brotli_copies_under(directory: &Path, copies: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).expect("the web tree reads") {
      let path = entry.expect("a directory entry reads").path();
      if path.is_dir() {
        brotli_copies_under(&path, copies);
      } else if path.extension().is_some_and(|extension| extension == "br") {
        copies.push(path);
      }
    }
  }

  /// Every brotli copy under the web app's static trees decodes to the file beside it. The static file route serves a
  /// copy to a client that takes brotli, so a copy that an edit left behind would serve the old bytes. The copies are
  /// written by `dev/static-brotli.mjs`.
  #[test]
  fn every_static_brotli_copy_decodes_to_its_file() {
    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../web");
    let mut copies = Vec::new();
    for tree in ["static", "features"] {
      brotli_copies_under(&web.join(tree), &mut copies);
    }
    assert!(!copies.is_empty(), "the web trees hold brotli copies");
    for copy in copies {
      let file = copy.with_extension("");
      let compressed = std::fs::read(&copy).expect("a brotli copy reads");
      let original = std::fs::read(&file).expect("the file beside a brotli copy reads");
      let mut decoded = Vec::new();
      brotli::BrotliDecompress(&mut compressed.as_slice(), &mut decoded)
        .expect("a brotli copy decodes");
      assert!(
        decoded == original,
        "{} is not the brotli form of {}: run node dev/static-brotli.mjs",
        copy.display(),
        file.display()
      );
    }
  }

  #[test]
  fn memo_and_stream_forms_decode_to_their_input() {
    let body: Vec<u8> = (0..400u32)
      .flat_map(|index| format!("row {index} {}\n", "x".repeat(index as usize % 40)).into_bytes())
      .collect();
    let mut decoded = Vec::new();
    brotli::BrotliDecompress(&mut memo_body(&body).as_slice(), &mut decoded)
      .expect("the memo form decodes");
    assert_eq!(decoded, body);

    let mut stream = stream_writer();
    stream.write_all(&body[..body.len() / 2]).expect("writing to a Vec cannot fail");
    let mut streamed = std::mem::take(stream.get_mut());
    stream.write_all(&body[body.len() / 2..]).expect("writing to a Vec cannot fail");
    streamed.extend(stream.into_inner());
    let mut decoded_stream = Vec::new();
    brotli::BrotliDecompress(&mut streamed.as_slice(), &mut decoded_stream)
      .expect("the streamed form decodes");
    assert_eq!(decoded_stream, body);
  }
}
