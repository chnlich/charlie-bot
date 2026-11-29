//! The compressed forms of the search and tree answers: one body memo per route, kept by body, so a repeat request of
//! the same body reads the bytes compressed for it. The compression runs with the memo's lock released.

use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::{
  CompressedEncoding, ResponseEncoding, coded_body_tag, coded_response, gzip_memoized_body, json_bytes_response,
  zstd_dynamic_body,
};
use charliebot_compat::kept_form::{self, CachedEncoding};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use lru::LruCache;

type CompressedBodyCache = Mutex<LruCache<Vec<u8>, CachedEncoding>>;

fn compressed_body_memo(limit: usize) -> CompressedBodyCache {
  Mutex::new(LruCache::new(NonZeroUsize::new(limit).expect("the compressed memo limit is nonzero")))
}

static SEARCH_COMPRESSED_MEMO: LazyLock<CompressedBodyCache> = LazyLock::new(|| compressed_body_memo(2));
static TREE_COMPRESSED_MEMO: LazyLock<CompressedBodyCache> = LazyLock::new(|| compressed_body_memo(4));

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
fn compressed_response(request: &Request<Body>, body: Vec<u8>, memo: &CompressedBodyCache) -> Response {
  let Some(coding) = ResponseEncoding::for_request(request.headers()).compressed() else {
    return json_bytes_response(Bytes::from(body));
  };
  let tag = coded_body_tag(&body, coding);
  let compressed = kept_compressed_body(memo, body, coding, |plain| compress_dynamic(plain, coding));
  coded_response(APPLICATION_JSON, compressed, coding, &tag)
}

/// The compressed form of one body from a per-route memo: the form the memo holds for `body` and `coding`, or
/// `compress`'s output kept for the next request. The compression runs with the memo's lock released; the form stored
/// first for this body and coding is served.
fn kept_compressed_body(
  memo: &CompressedBodyCache,
  body: Vec<u8>,
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Bytes {
  kept_form::serve(
    memo,
    body,
    |cache, body| kept_form::lru_held(cache, body, coding),
    |body| compress(body.as_slice()),
    |cache, body, bytes| kept_form::lru_keep(cache, body, coding, bytes),
  )
}

fn compress_dynamic(plain: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(plain),
    CompressedEncoding::Zstd => zstd_dynamic_body(plain),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_compat::compression::{CompressedEncoding, gzip_memoized_body};

  use super::{compressed_body_memo, kept_compressed_body};

  #[test]
  fn the_search_form_compresses_with_the_memo_unlocked_and_keeps_it() {
    let memo = compressed_body_memo(2);
    let body = b"[{\"id\":1}]".to_vec();
    let form = kept_compressed_body(&memo, body.clone(), CompressedEncoding::Gzip, |plain| {
      assert!(memo.try_lock().is_ok(), "the memo lock is free while the form compresses");
      gzip_memoized_body(plain)
    });
    assert_eq!(form.as_ref(), gzip_memoized_body(&body).as_slice());
    let repeat = kept_compressed_body(&memo, body, CompressedEncoding::Gzip, |_| {
      panic!("the kept form answers the repeat without compressing")
    });
    assert_eq!(repeat, form);
  }
}
