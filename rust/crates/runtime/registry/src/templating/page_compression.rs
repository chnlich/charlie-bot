//! The compressed form one page body keeps for the clients that negotiate it.
//!
//! A page load compresses its body on every request the transport encodes, and compressing costs far more than
//! comparing a body with the one served last. The bodies a page serves in a burst repeat, so the first request of
//! a body builds its compressed form and the next ones reuse those bytes.

use std::sync::Mutex;

use charliebot_compat::compression::{CompressedEncoding, gzip_memoized_body, zstd_memoized_body};

/// One page's finished body and its kept compressed form.
///
/// A page load compresses its body on every request the transport encodes, and compressing costs far more than
/// comparing a body with the one served last. The bodies a page serves in a burst repeat, so the first request of
/// a body builds its compressed form and the next ones reuse those bytes.
pub(super) struct PageCompressed {
  name: String,
  html: Vec<u8>,
  encoding: CompressedEncoding,
  bytes: Vec<u8>,
}

/// How many page bodies the compressed forms are kept for. A new body past this count drops the body deflated
/// first, whether or not the requests since then served it again.
const PAGE_GZIP_ENTRIES: usize = 8;

/// The compressed form of one page body for `coding`: the bytes kept for this body, or a fresh compression kept for
/// the next request of it.
pub(super) fn page_compressed(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
) -> Vec<u8> {
  let mut kept = kept.lock().expect("the page gzip mutex is not poisoned");
  if let Some(entry) = kept.iter_mut().find(|entry| entry.name == name && entry.html == html) {
    if entry.encoding == coding {
      return entry.bytes.clone();
    }
    entry.encoding = coding;
    entry.bytes = compress_page(html, coding);
    return entry.bytes.clone();
  }
  let bytes = compress_page(html, coding);
  kept.push(PageCompressed { name: name.to_string(), html: html.to_vec(), encoding: coding, bytes: bytes.clone() });
  if kept.len() > PAGE_GZIP_ENTRIES {
    kept.remove(0);
  }
  bytes
}

fn compress_page(html: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(html),
    CompressedEncoding::Zstd => zstd_memoized_body(html),
  }
}
