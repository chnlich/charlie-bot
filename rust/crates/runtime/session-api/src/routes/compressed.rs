//! The compressed forms of the search and tree answers: one body memo per route, kept by body, so a repeat request of
//! the same body reads the bytes compressed for it. The compression runs with the memo's lock released.

use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::{
  CachedEncoding, CompressedEncoding, ResponseEncoding, gzip_memoized_body, zstd_dynamic_body,
};
use lru::LruCache;

use crate::routes::json_response::json_bytes_response;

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

/// One compressed response from a per-route body memo, keeping the latest coding requested per body version.
fn compressed_response(request: &Request<Body>, body: Vec<u8>, memo: &'static CompressedBodyCache) -> Response {
  let Some(coding) = ResponseEncoding::for_request(request.headers()).compressed() else {
    return json_bytes_response(Bytes::from(body), None);
  };
  let held = memo
    .lock()
    .expect("compressed body memo mutex is not poisoned")
    .get(&body)
    .filter(|cached| cached.encoding == coding)
    .map(|cached| cached.bytes.clone());
  let compressed = match held {
    Some(bytes) => bytes,
    None => {
      // The compression runs with the memo's lock released; the form stored first for this body and coding is served.
      let encoded = Bytes::from(compress_dynamic(&body, coding));
      let mut cache = memo.lock().expect("compressed body memo mutex is not poisoned");
      let kept = cache.get(&body).filter(|cached| cached.encoding == coding).map(|cached| cached.bytes.clone());
      match kept {
        Some(bytes) => bytes,
        None => {
          cache.put(body, CachedEncoding { encoding: coding, bytes: encoded.clone() });
          encoded
        }
      }
    }
  };
  json_bytes_response(compressed, Some(coding))
}

fn compress_dynamic(plain: &[u8], coding: CompressedEncoding) -> Vec<u8> {
  match coding {
    CompressedEncoding::Gzip => gzip_memoized_body(plain),
    CompressedEncoding::Zstd => zstd_dynamic_body(plain),
  }
}
