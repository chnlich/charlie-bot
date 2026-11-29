//! The compressed forms one page body keeps for the clients that negotiate them.
//!
//! A page load compresses its body on every request the transport encodes, and compressing costs far more than
//! comparing a body with the one served last. The bodies a page serves in a burst repeat, so the first request of
//! a body in a coding builds that form and the next ones reuse its bytes. A client that alternates gzip and zstd keeps
//! both forms, one entry per coding.

use std::sync::Mutex;

use charliebot_compat::compression::{CompressedEncoding, gzip_memoized_body, zstd_data_memo_body};

/// One page body's compressed form in one coding.
pub(super) struct PageCompressed {
  name: String,
  html: Vec<u8>,
  encoding: CompressedEncoding,
  bytes: Vec<u8>,
}

/// How many compressed forms are kept, across page bodies and codings. A new form past this count drops the oldest one,
/// whether or not the requests since then served it again.
const PAGE_COMPRESSED_ENTRIES: usize = 8;

/// The compressed form of one page body for `coding`: the bytes kept for this body in this coding, or a fresh
/// compression kept for the next request of it.
///
/// The mutex covers only the lookup and the insert. The compression runs outside it, so two first requests for one
/// body may both compress. The insert keeps the form that landed first, and both requests serve its bytes.
pub(super) fn page_compressed(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
) -> Vec<u8> {
  page_compressed_with(kept, name, html, coding, compress_page)
}

/// [`page_compressed`] with its compression supplied, so a test can count the compressions and hold one open.
fn page_compressed_with(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8], CompressedEncoding) -> Vec<u8>,
) -> Vec<u8> {
  if let Some(bytes) = kept_bytes(kept, name, html, coding) {
    return bytes;
  }
  insert(kept, name, html, coding, compress(html, coding))
}

/// The kept bytes of `html` under `name` in `coding`, or `None` when no entry holds that form.
fn kept_bytes(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
) -> Option<Vec<u8>> {
  let kept = kept.lock().expect("the page compressed-form mutex is not poisoned");
  kept
    .iter()
    .find(|entry| entry.name == name && entry.encoding == coding && entry.html == html)
    .map(|entry| entry.bytes.clone())
}

/// Keeps `bytes`, the `coding` form of `html` under `name`, and returns the bytes to serve.
///
/// An entry that already holds this body in this coding keeps its bytes, so the first form stored wins. A new entry
/// evicts the oldest one past `PAGE_COMPRESSED_ENTRIES`.
fn insert(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
  bytes: Vec<u8>,
) -> Vec<u8> {
  let mut kept = kept.lock().expect("the page compressed-form mutex is not poisoned");
  if let Some(entry) = kept.iter().find(|entry| entry.name == name && entry.encoding == coding && entry.html == html) {
    return entry.bytes.clone();
  }
  kept.push(PageCompressed { name: name.to_string(), html: html.to_vec(), encoding: coding, bytes: bytes.clone() });
  if kept.len() > PAGE_COMPRESSED_ENTRIES {
    kept.remove(0);
  }
  bytes
}

fn compress_page(html: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(html),
    CompressedEncoding::Zstd => zstd_data_memo_body(html),
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::{Duration, Instant};

  use charliebot_compat::compression::{CompressedEncoding, gzip_memoized_body, zstd_data_memo_body};

  use super::{PageCompressed, compress_page, insert, page_compressed_with};

  fn page_html() -> String {
    format!("<main>{}</main>", "<p>a row of the page</p>".repeat(120))
  }

  #[test]
  fn alternating_codings_of_one_body_compress_each_coding_once() {
    let kept = Mutex::new(Vec::<PageCompressed>::new());
    let html = page_html();
    let compressions = AtomicUsize::new(0);
    let counted = |bytes: &[u8], coding| {
      compressions.fetch_add(1, Ordering::SeqCst);
      compress_page(bytes, coding)
    };
    let gzip = page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, counted);
    let zstd = page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Zstd, counted);
    let reused = |_: &[u8], _: CompressedEncoding| -> Vec<u8> { panic!("a kept form answers its repeat request") };
    for _ in 0..3 {
      assert_eq!(page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, reused), gzip);
      assert_eq!(page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Zstd, reused), zstd);
    }
    assert_eq!(compressions.load(Ordering::SeqCst), 2, "each coding compresses once");
    assert_eq!(gzip, gzip_memoized_body(html.as_bytes()));
    assert_eq!(zstd, zstd_data_memo_body(html.as_bytes()));
    assert_eq!(kept.lock().expect("the test holds the only lock").len(), 2, "one entry per coding");
  }

  #[test]
  fn compression_runs_outside_the_memo_lock() {
    // The first request to compress waits until a second request has compressed too, which it can only do after reading
    // the memo, and until that request's form is stored. Under the lock, the second request would wait for the first, and
    // the first's wait would time out.
    let kept = Mutex::new(Vec::<PageCompressed>::new());
    let html = page_html();
    let entered = AtomicUsize::new(0);
    let compress = |bytes: &[u8], coding| {
      if entered.fetch_add(1, Ordering::SeqCst) == 0 {
        let deadline = Instant::now() + Duration::from_secs(10);
        while entered.load(Ordering::SeqCst) < 2 || !kept.try_lock().is_ok_and(|kept| !kept.is_empty()) {
          assert!(Instant::now() < deadline, "the memo was not read and written while this compression ran");
          std::thread::sleep(Duration::from_millis(1));
        }
      }
      compress_page(bytes, coding)
    };
    let (first, second) = std::thread::scope(|scope| {
      let a = scope.spawn(|| page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, compress));
      let b = scope.spawn(|| page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, compress));
      (a.join().expect("the first request completes"), b.join().expect("the second request completes"))
    });
    let wanted = gzip_memoized_body(html.as_bytes());
    assert_eq!(first, wanted);
    assert_eq!(second, wanted);
    assert_eq!(kept.lock().expect("the test holds the only lock").len(), 1);
  }

  #[test]
  fn the_first_form_stored_for_a_body_and_coding_wins() {
    let kept = Mutex::new(Vec::<PageCompressed>::new());
    let html = page_html();
    let first = insert(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, b"first".to_vec());
    let second = insert(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, b"second".to_vec());
    assert_eq!(first, b"first".to_vec());
    assert_eq!(second, b"first".to_vec(), "the second insert serves the form that landed first");
    let kept = kept.lock().expect("the test holds the only lock");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].bytes, b"first".to_vec());
  }
}
