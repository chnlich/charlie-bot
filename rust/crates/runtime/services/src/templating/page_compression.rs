//! The compressed forms one page body keeps for the clients that negotiate them.
//!
//! A page load compresses its body on every request the transport encodes, and compressing costs far more than
//! comparing a body with the one served last. The bodies a page serves in a burst repeat, so the first request of
//! a body in a coding builds that form and its entity tag, and the next ones reuse both. A client that alternates gzip
//! and zstd keeps both forms, one entry per coding.

use std::cell::Cell;
use std::sync::Mutex;

use bytes::Bytes;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  CompressedEncoding, coded_body_tag, gzip_memoized_body, zstd_data_memo_body,
};
use charliebot_compat::kept_form;

/// One page body's compressed form in one coding, with the entity tag that names the form.
pub(super) struct PageCompressed {
  name: String,
  html: Vec<u8>,
  encoding: CompressedEncoding,
  bytes: Bytes,
  tag: String,
}

/// How many compressed forms are kept, across page bodies and codings. A new form past this count drops the oldest one,
/// whether or not the requests since then served it again.
const PAGE_COMPRESSED_ENTRIES: usize = 8;

/// The compressed form of one page body for `coding`, and the entity tag that names it: the bytes and tag kept for
/// this body in this coding, or a fresh compression kept for the next request of it. The tag is hashed once, when the
/// form is first built.
///
/// The mutex covers only the lookup and the insert. The compression runs outside it, so two first requests for one
/// body may both compress. The insert keeps the form that landed first, and both requests serve its bytes and tag.
pub(super) fn page_compressed(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
) -> (Bytes, String) {
  page_compressed_with(kept, name, html, coding, compress_page)
}

/// [`page_compressed`] with its compression supplied, so a test can count the compressions and hold one open.
fn page_compressed_with(
  kept: &Mutex<Vec<PageCompressed>>,
  name: &str,
  html: &[u8],
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8], CompressedEncoding) -> Vec<u8>,
) -> (Bytes, String) {
  let tag = Cell::new(String::new());
  let form = kept_form::serve(
    kept,
    PageKey { name, html, coding },
    |entries, key| {
      let entry = kept_entry(entries, key)?;
      tag.set(entry.tag.clone());
      Some(entry.bytes.clone())
    },
    |key| {
      tag.set(coded_body_tag(key.html, key.coding));
      compress(key.html, key.coding)
    },
    |entries, key, bytes| {
      let (served, coded_tag) = insert(entries, key, tag.take(), bytes);
      tag.set(coded_tag);
      served
    },
  );
  (form, tag.into_inner())
}

/// The identity of one page form: the page's name, the page body, and the coding.
struct PageKey<'a> {
  name: &'a str,
  html: &'a [u8],
  coding: CompressedEncoding,
}

/// The entry that holds the form of `key`: this body, in this coding, under this name.
fn kept_entry<'e>(entries: &'e [PageCompressed], key: &PageKey) -> Option<&'e PageCompressed> {
  entries
    .iter()
    .find(|entry| entry.name == key.name && entry.encoding == key.coding && entry.html == key.html)
}

/// Keeps `bytes` and `tag`, the form of `key`, and returns the bytes and tag to serve.
///
/// An entry that already holds this body in this coding keeps its bytes and tag, so the first form stored wins. A new
/// entry evicts the oldest one past `PAGE_COMPRESSED_ENTRIES`.
fn insert(
  entries: &mut Vec<PageCompressed>,
  key: PageKey,
  tag: String,
  bytes: Bytes,
) -> (Bytes, String) {
  if let Some(entry) = kept_entry(entries, &key) {
    return (entry.bytes.clone(), entry.tag.clone());
  }
  entries.push(PageCompressed {
    name: key.name.to_string(),
    html: key.html.to_vec(),
    encoding: key.coding,
    bytes: bytes.clone(),
    tag: tag.clone(),
  });
  if entries.len() > PAGE_COMPRESSED_ENTRIES {
    entries.remove(0);
  }
  (bytes, tag)
}

fn compress_page(html: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(html),
    CompressedEncoding::Zstd => zstd_data_memo_body(html),
    CompressedEncoding::Brotli => brotli_form::memo_body(html),
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::{Duration, Instant};

  use bytes::Bytes;
  use charliebot_compat::compression::{
    CompressedEncoding, coded_body_tag, gzip_memoized_body, zstd_data_memo_body,
  };

  use super::{PageCompressed, compress_page, page_compressed_with};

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
    let (gzip, gzip_tag) =
      page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, counted);
    let (zstd, zstd_tag) =
      page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Zstd, counted);
    let reused = |_: &[u8], _: CompressedEncoding| -> Vec<u8> {
      panic!("a kept form answers its repeat request")
    };
    for _ in 0..3 {
      let gzip_repeat =
        page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, reused);
      let zstd_repeat =
        page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Zstd, reused);
      assert_eq!(gzip_repeat, (gzip.clone(), gzip_tag.clone()));
      assert_eq!(zstd_repeat, (zstd.clone(), zstd_tag.clone()));
    }
    assert_eq!(compressions.load(Ordering::SeqCst), 2, "each coding compresses once");
    assert_eq!(gzip, gzip_memoized_body(html.as_bytes()));
    assert_eq!(zstd, zstd_data_memo_body(html.as_bytes()));
    assert_eq!(gzip_tag, coded_body_tag(html.as_bytes(), CompressedEncoding::Gzip));
    assert_eq!(zstd_tag, coded_body_tag(html.as_bytes(), CompressedEncoding::Zstd));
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
        while entered.load(Ordering::SeqCst) < 2
          || !kept.try_lock().is_ok_and(|kept| !kept.is_empty())
        {
          assert!(
            Instant::now() < deadline,
            "the memo was not read and written while this compression ran"
          );
          std::thread::sleep(Duration::from_millis(1));
        }
      }
      compress_page(bytes, coding)
    };
    let (first, second) = std::thread::scope(|scope| {
      let a = scope.spawn(|| {
        page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, compress)
      });
      let b = scope.spawn(|| {
        page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, compress)
      });
      (
        a.join().expect("the first request completes"),
        b.join().expect("the second request completes"),
      )
    });
    let wanted = gzip_memoized_body(html.as_bytes());
    let wanted_tag = coded_body_tag(html.as_bytes(), CompressedEncoding::Gzip);
    assert_eq!(first, (Bytes::from(wanted.clone()), wanted_tag.clone()));
    assert_eq!(second, (Bytes::from(wanted), wanted_tag));
    assert_eq!(kept.lock().expect("the test holds the only lock").len(), 1);
  }

  #[test]
  fn the_first_form_stored_for_a_body_and_coding_wins() {
    let kept = Mutex::new(Vec::<PageCompressed>::new());
    let html = page_html();
    let (first, first_tag) =
      page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, |_, _| {
        b"first".to_vec()
      });
    let (second, second_tag) =
      page_compressed_with(&kept, "page", html.as_bytes(), CompressedEncoding::Gzip, |_, _| {
        b"second".to_vec()
      });
    assert_eq!(first, b"first".to_vec());
    assert_eq!(first_tag, coded_body_tag(html.as_bytes(), CompressedEncoding::Gzip));
    assert_eq!(
      (second, second_tag),
      (Bytes::from_static(b"first"), first_tag),
      "the second insert serves the form that landed first"
    );
    let kept = kept.lock().expect("the test holds the only lock");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].bytes, b"first".to_vec());
  }
}
