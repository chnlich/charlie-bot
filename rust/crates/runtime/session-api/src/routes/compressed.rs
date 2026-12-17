//! The compressed forms of the search and tree answers: one body memo per route, kept by body, so a repeat request of
//! the same body reads the bytes compressed for it and the entity tag that names them. The compression runs with the
//! memo's lock released.

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  CompressedEncoding, ResponseEncoding, coded_body_tag, coded_response, gzip_memoized_body,
  json_bytes_response, zstd_dynamic_body,
};
use charliebot_compat::kept_form;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use lru::LruCache;

/// One kept compressed form of a search or tree body, with the entity tag that names the form.
struct KeptCompressedBody {
  encoding: CompressedEncoding,
  bytes: Bytes,
  tag: String,
}

type CompressedBodyCache = Mutex<LruCache<Vec<u8>, KeptCompressedBody>>;

fn compressed_body_memo(limit: usize) -> CompressedBodyCache {
  Mutex::new(LruCache::new(NonZeroUsize::new(limit).expect("the compressed memo limit is nonzero")))
}

static SEARCH_COMPRESSED_MEMO: LazyLock<CompressedBodyCache> =
  LazyLock::new(|| compressed_body_memo(2));
static TREE_COMPRESSED_MEMO: LazyLock<CompressedBodyCache> =
  LazyLock::new(|| compressed_body_memo(4));

/// The search answer's compressed response, from the search body memo.
pub(super) fn search_response(request: &Request<Body>, body: Vec<u8>) -> Response {
  compressed_response(request, body, &SEARCH_COMPRESSED_MEMO)
}

/// The tree answer's compressed response, from the tree body memo.
pub(super) fn tree_response(request: &Request<Body>, body: Vec<u8>) -> Response {
  compressed_response(request, body, &TREE_COMPRESSED_MEMO)
}

/// One compressed response from a per-route body memo, keeping the latest coding requested per body version. The form's
/// tag is the identity body's tag with the coding's name.
fn compressed_response(
  request: &Request<Body>,
  body: Vec<u8>,
  memo: &CompressedBodyCache,
) -> Response {
  let Some(coding) = ResponseEncoding::for_request(request.headers()).compressed() else {
    return json_bytes_response(Bytes::from(body));
  };
  let (compressed, tag) =
    kept_compressed_body(memo, body, coding, |plain| compress_dynamic(plain, coding));
  coded_response(APPLICATION_JSON, compressed, coding, &tag)
}

/// The compressed form of one body from a per-route memo and the entity tag that names it: the form the memo holds
/// for `body` and `coding`, or `compress`'s output kept for the next request. The tag is hashed once, when the form is
/// first built, and kept beside it, so a repeat request reads both without hashing. The compression runs with the
/// memo's lock released; the form stored first for this body and coding is served.
fn kept_compressed_body(
  memo: &CompressedBodyCache,
  body: Vec<u8>,
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8]) -> Vec<u8>,
) -> (Bytes, String) {
  let tag = Cell::new(String::new());
  let form = kept_form::serve(
    memo,
    body,
    |cache, body| {
      let kept = cache.get(body).filter(|kept| kept.encoding == coding)?;
      tag.set(kept.tag.clone());
      Some(kept.bytes.clone())
    },
    |body| {
      tag.set(coded_body_tag(body, coding));
      compress(body)
    },
    |cache, body, bytes| {
      if let Some(kept) = cache.get(&body).filter(|kept| kept.encoding == coding) {
        tag.set(kept.tag.clone());
        return kept.bytes.clone();
      }
      let coded_tag = tag.take();
      cache.put(
        body,
        KeptCompressedBody { encoding: coding, bytes: bytes.clone(), tag: coded_tag.clone() },
      );
      tag.set(coded_tag);
      bytes
    },
  );
  (form, tag.into_inner())
}

fn compress_dynamic(plain: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(plain),
    CompressedEncoding::Zstd => zstd_dynamic_body(plain),
    CompressedEncoding::Brotli => brotli_form::memo_body(plain),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_compat::compression::{CompressedEncoding, coded_body_tag, gzip_memoized_body};

  use super::{compressed_body_memo, kept_compressed_body};

  #[test]
  fn the_search_form_compresses_with_the_memo_unlocked_and_keeps_it() {
    let memo = compressed_body_memo(2);
    let body = b"[{\"id\":1}]".to_vec();
    let (form, tag) =
      kept_compressed_body(&memo, body.clone(), CompressedEncoding::Gzip, |plain| {
        assert!(memo.try_lock().is_ok(), "the memo lock is free while the form compresses");
        gzip_memoized_body(plain)
      });
    assert_eq!(form.as_ref(), gzip_memoized_body(&body).as_slice());
    assert_eq!(tag, coded_body_tag(&body, CompressedEncoding::Gzip));
    let (repeat, repeat_tag) = kept_compressed_body(&memo, body, CompressedEncoding::Gzip, |_| {
      panic!("the kept form answers the repeat without compressing")
    });
    assert_eq!(repeat, form);
    assert_eq!(repeat_tag, tag, "the kept tag answers the repeat without hashing again");
  }
}
