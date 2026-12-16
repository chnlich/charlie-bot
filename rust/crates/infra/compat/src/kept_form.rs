//! The compressed form a memo keeps for one body, and the protocol that serves it.
//!
//! A memo keeps a body's compressed form under the body's key, so a repeat request reads the kept bytes instead of
//! compressing again. Every such memo serves through [`serve`], [`serve_locked`], [`try_serve`] or [`serve_once`]: the
//! lookup runs under the memo's lock, the compression runs with no lock held, and the form is stored under a second
//! lock. The first form stored for a key wins, so two first requests that compress at once serve the same bytes.
//!
//! Each memo keeps its own key, bound and eviction. The helpers here hold the rules of the storage shapes the server
//! uses: one body in one coding slot ([`CachedEncoding`]), a bounded LRU of such slots ([`lru_held`], [`lru_keep`]), a
//! bounded insertion-ordered memo of bodies ([`memo_keep`]), and a once cell ([`serve_once`]).

use std::convert::Infallible;
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, OnceLock};

use bytes::Bytes;
use lru::LruCache;

use crate::body_memo::BodyMemo;
use crate::compression::CompressedEncoding;

/// One cached compressed form of a body, tagged by its coding so switching codings replaces the buffer rather than
/// retaining multiple compressed copies per version.
#[derive(Clone)]
pub struct CachedEncoding {
  pub encoding: CompressedEncoding,
  pub bytes: Bytes,
}

impl CachedEncoding {
  /// The kept form of `slot` in `encoding`, when the slot holds that coding.
  pub fn held(slot: &Option<Self>, encoding: CompressedEncoding) -> Option<Bytes> {
    slot.as_ref().filter(|cached| cached.encoding == encoding).map(|cached| cached.bytes.clone())
  }

  /// Keeps `bytes`, the `encoding` form of a body, in `slot` and returns the bytes to serve. A slot that already holds
  /// that coding keeps its own bytes, so the first form stored wins; a slot that holds another coding takes this one.
  pub fn keep(slot: &mut Option<Self>, encoding: CompressedEncoding, bytes: Bytes) -> Bytes {
    if let Some(held) = Self::held(slot, encoding) {
      return held;
    }
    *slot = Some(Self { encoding, bytes: bytes.clone() });
    bytes
  }
}

/// Whether `a` and `b` are one body: the same bytes at the same address. A memo that compressed a body holds a clone of
/// it, so an equal address names that body alone while the clone lives.
pub fn is_same_body(a: &Bytes, b: &Bytes) -> bool {
  a.len() == b.len() && a.as_ptr() == b.as_ptr()
}

/// Serves the kept form of `key` from `memo`, or compresses the body and keeps the form.
///
/// `held` reads the memo's state under its lock and returns the form it keeps for `key`. `compress` runs with no lock
/// held. `keep` runs under a fresh lock: it stores the form for `key` when the memo still keeps that body, and returns
/// the form to serve, which is the form the memo already holds for `key` when it holds one.
pub fn serve<M, K>(
  memo: &Mutex<M>,
  key: K,
  held: impl FnOnce(&mut M, &K) -> Option<Bytes>,
  compress: impl FnOnce(&K) -> Vec<u8>,
  keep: impl FnOnce(&mut M, K, Bytes) -> Bytes,
) -> Bytes {
  serve_locked(memo, lock(memo), key, held, compress, keep)
}

/// [`serve`] for a caller that holds the memo's lock in `guard` for its own work. The lookup runs under `guard`, and
/// the guard is released before the compression runs.
pub fn serve_locked<'m, M, K>(
  memo: &'m Mutex<M>,
  guard: MutexGuard<'m, M>,
  key: K,
  held: impl FnOnce(&mut M, &K) -> Option<Bytes>,
  compress: impl FnOnce(&K) -> Vec<u8>,
  keep: impl FnOnce(&mut M, K, Bytes) -> Bytes,
) -> Bytes {
  let Ok(form) = serve_core(memo, guard, key, held, |key| Ok::<_, Infallible>(compress(key)), keep);
  form
}

/// [`serve`] for a compression that can fail, such as one that reads the body from a file first. A failure returns
/// before any form is kept.
pub fn try_serve<M, K, E>(
  memo: &Mutex<M>,
  key: K,
  held: impl FnOnce(&mut M, &K) -> Option<Bytes>,
  compress: impl FnOnce(&K) -> Result<Vec<u8>, E>,
  keep: impl FnOnce(&mut M, K, Bytes) -> Bytes,
) -> Result<Bytes, E> {
  serve_core(memo, lock(memo), key, held, compress, keep)
}

fn serve_core<'m, M, K, E>(
  memo: &'m Mutex<M>,
  mut guard: MutexGuard<'m, M>,
  key: K,
  held: impl FnOnce(&mut M, &K) -> Option<Bytes>,
  compress: impl FnOnce(&K) -> Result<Vec<u8>, E>,
  keep: impl FnOnce(&mut M, K, Bytes) -> Bytes,
) -> Result<Bytes, E> {
  if let Some(bytes) = held(&mut *guard, &key) {
    return Ok(bytes);
  }
  drop(guard);
  let compressed = Bytes::from(compress(&key)?);
  let mut guard = lock(memo);
  Ok(keep(&mut *guard, key, compressed))
}

fn lock<M>(memo: &Mutex<M>) -> MutexGuard<'_, M> {
  memo.lock().expect("the kept-form memo mutex is not poisoned")
}

/// The kept form of `key` in an LRU memo of bodies: the form it holds in `coding`, which a lookup refreshes as the
/// memo's own lookups do.
pub fn lru_held<K: Hash + Eq>(
  lru: &mut LruCache<K, CachedEncoding>,
  key: &K,
  coding: CompressedEncoding,
) -> Option<Bytes> {
  lru.get(key).filter(|cached| cached.encoding == coding).map(|cached| cached.bytes.clone())
}

/// Keeps `bytes`, the `coding` form of the body under `key`, in an LRU memo of bodies, and returns the bytes to serve.
/// The form the memo already holds in `coding` wins; a form in another coding is replaced.
pub fn lru_keep<K: Hash + Eq>(
  lru: &mut LruCache<K, CachedEncoding>,
  key: K,
  coding: CompressedEncoding,
  bytes: Bytes,
) -> Bytes {
  if let Some(kept) = lru_held(lru, &key, coding) {
    return kept;
  }
  lru.put(key, CachedEncoding { encoding: coding, bytes: bytes.clone() });
  bytes
}

/// Keeps `bytes` as the form of `key` in a bounded memo of bodies, unless the memo already holds one, and returns the
/// form to serve. A body past the memo's cap is not kept.
pub fn memo_keep<K: Clone + Eq + Hash>(memo: &mut BodyMemo<K>, key: K, bytes: Bytes) -> Bytes {
  if let Some(kept) = memo.get(&key) {
    return kept;
  }
  memo.store(key, bytes.clone());
  bytes
}

/// The kept form in a once cell: the form the cell holds, or `compress`'s output, which the cell keeps when no form was
/// set first. Two first requests that compress at once both return the form that was set first.
pub fn serve_once(cell: &OnceLock<Bytes>, compress: impl FnOnce() -> Vec<u8>) -> Bytes {
  if let Some(kept) = cell.get() {
    return kept.clone();
  }
  let compressed = Bytes::from(compress());
  cell.get_or_init(|| compressed).clone()
}

#[cfg(test)]
mod tests {
  use bytes::Bytes;

  use super::CachedEncoding;
  use crate::compression::CompressedEncoding;

  #[test]
  fn a_kept_form_serves_its_coding_and_a_switch_replaces_the_slot() {
    let mut slot = None;
    assert!(CachedEncoding::held(&slot, CompressedEncoding::Gzip).is_none());
    let gz = CachedEncoding::keep(&mut slot, CompressedEncoding::Gzip, Bytes::from_static(b"gz"));
    assert_eq!(gz.as_ref(), b"gz");
    let gz_again =
      CachedEncoding::keep(&mut slot, CompressedEncoding::Gzip, Bytes::from_static(b"other"));
    assert_eq!(gz_again, gz, "the first form stored for a coding wins");
    let zstd =
      CachedEncoding::keep(&mut slot, CompressedEncoding::Zstd, Bytes::from_static(b"zst"));
    assert_eq!(zstd.as_ref(), b"zst");
    assert_eq!(slot.as_ref().unwrap().encoding, CompressedEncoding::Zstd);
    assert!(
      CachedEncoding::held(&slot, CompressedEncoding::Gzip).is_none(),
      "a switch replaces the kept form"
    );
  }
}
