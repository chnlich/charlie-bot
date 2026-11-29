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
///
/// The mutex covers only the lookup and the insert. The compression runs outside it, so two first requests for one
/// body may both compress. The insert keeps the entry that landed first, and both requests serve its bytes.
pub(super) fn page_compressed(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
) -> Vec<u8> {
  if let Some(bytes) = kept_bytes(kept, name, html, coding) {
    return bytes;
  }
  insert(kept, name, html, coding, compress_page(html, coding))
}

/// The kept bytes of `html` under `name` in `coding`, or `None` when no entry holds that form.
fn kept_bytes(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
) -> Option<Vec<u8>> {
  let kept = kept.lock().expect("the page gzip mutex is not poisoned");
  kept
    .iter()
    .find(|entry| entry.name == name && entry.html == html && entry.encoding == coding)
    .map(|entry| entry.bytes.clone())
}

/// Keeps `bytes`, the compressed form of `html` under `name` in `coding`, and returns the bytes to serve.
///
/// An entry that already holds this form keeps its bytes. They equal `bytes`, since the input and level are the same.
/// An entry that holds another coding takes this one. A new entry evicts the oldest one past `PAGE_GZIP_ENTRIES`.
fn insert(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
  bytes: Vec<u8>,
) -> Vec<u8> {
  let mut kept = kept.lock().expect("the page gzip mutex is not poisoned");
  if let Some(entry) = kept.iter_mut().find(|entry| entry.name == name && entry.html == html) {
    if entry.encoding == coding {
      return entry.bytes.clone();
    }
    entry.encoding = coding;
    entry.bytes = bytes.clone();
    return bytes;
  }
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

#[cfg(test)]
mod tests {
  use std::sync::{Barrier, Mutex};

  use charliebot_compat::compression::{CompressedEncoding, gzip_memoized_body, zstd_memoized_body};

  use super::{PageCompressed, page_compressed};

  #[test]
  fn concurrent_first_requests_for_one_body_serve_one_entry() {
    let kept = Mutex::new(Vec::<PageCompressed>::new());
    let html = format!("<main>{}</main>", "<p>a row of the page</p>".repeat(120));
    let wanted = gzip_memoized_body(html.as_bytes());
    let threads = 8;
    let start = Barrier::new(threads);
    std::thread::scope(|scope| {
      let handles: Vec<_> = (0..threads)
        .map(|_| {
          scope.spawn(|| {
            start.wait();
            page_compressed(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip)
          })
        })
        .collect();
      for handle in handles {
        assert_eq!(handle.join().expect("a request thread does not panic"), wanted);
      }
    });
    assert_eq!(kept.lock().expect("the test holds the only lock").len(), 1);

    let zstd = page_compressed(&kept, "page", html.as_bytes(), CompressedEncoding::Zstd);
    assert_eq!(zstd, zstd_memoized_body(html.as_bytes()), "a request in another coding serves that coding");
    let kept = kept.lock().expect("the test holds the only lock");
    assert_eq!(kept.len(), 1, "a request in another coding takes the body's entry");
    assert_eq!(kept[0].encoding, CompressedEncoding::Zstd);
  }
}
