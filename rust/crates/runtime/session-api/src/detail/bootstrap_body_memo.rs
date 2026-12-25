//! The bootstrap route's body memo: one session's JSON body, its kept compressed form per coding, and the wire size of
//! the untrimmed payload. The payload build and the compression run with the memo's lock released, so one session's slow
//! build holds no other session's request.

use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use bytes::Bytes;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  CompressedEncoding, ResponseEncoding, entity_tag, gzip_level_one, zstd_request_body,
};
use charliebot_compat::kept_form::{self, CachedEncoding, is_same_body};
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{Store, StoreResult};

use crate::detail::bootstrap_payload::{
  PageBootstrapKey, build_bootstrap_payload, page_bootstrap_inputs,
};
use crate::detail::live_state::LiveState;
use crate::page_phases::PagePhases;

/// One body-memo entry: the payload key, the JSON body and its entity tag, its kept compressed form when built, and the
/// wire bytes the untrimmed payload takes.
struct BodyMemoEntry {
  key: PageBootstrapKey,
  body: Bytes,
  tag: String,
  compressed: Option<CachedEncoding>,
  untrimmed: usize,
}

/// The bootstrap route's JSON body one request built last, with its kept compressed form when a request asked for one
/// and the wire bytes the untrimmed payload takes.
///
/// The body carries the session's message tail: the largest session's is about a hundred megabytes, and building and
/// serializing it takes about two hundred milliseconds. A repeat request whose payload inputs still hold their value
/// serves the bytes already built. The key is the page bootstrap's, so a page and this route memoize the same payload
/// under the same inputs. One entry holds one session, as the page's memo does.
#[derive(Default)]
struct BootstrapBodyMemo {
  entry: Mutex<Option<BodyMemoEntry>>,
}

static BOOTSTRAP_BODY_MEMO: LazyLock<BootstrapBodyMemo> = LazyLock::new(BootstrapBodyMemo::default);

/// The bootstrap payload's response bytes for `meta`, the selected content coding, the untrimmed wire size, and the
/// identity body's entity tag, from this module's memo when every payload input still holds its value.
pub(super) fn cached_bootstrap_body(
  store: &Store,
  hooks: &RuntimeHooks,
  cfg: &Arc<CharlieBotConfig>,
  meta: &SessionMetadata,
  encoding: ResponseEncoding,
  live: &LiveState,
  mut phases: Option<&mut PagePhases>,
) -> StoreResult<(Bytes, Option<CompressedEncoding>, usize, String)> {
  let memo = &BOOTSTRAP_BODY_MEMO;
  let inputs_started = Instant::now();
  let inputs = page_bootstrap_inputs(store, hooks, cfg, meta, live);
  PagePhases::record_lap(phases.as_deref_mut(), inputs_started, |p| &mut p.bootstrap_inputs_ms);
  let inputs = inputs?;
  let wait_started = Instant::now();
  let mut entry = memo.entry.lock().expect("the bootstrap body memo mutex is not poisoned");
  PagePhases::record_lap(phases.as_deref_mut(), wait_started, |p| &mut p.bootstrap_memo_wait_ms);
  let matches_cached = match (&inputs, entry.as_ref()) {
    (Some(inputs), Some(cached)) => cached.key.matches(inputs),
    _ => false,
  };
  if inputs.is_some() {
    PagePhases::note(phases.as_deref_mut(), |p| p.bootstrap_memo_hit = Some(matches_cached));
  }
  let (plain, untrimmed, tag, held) = if matches_cached {
    let cached = entry.as_ref().expect("matched entry exists");
    (cached.body.clone(), cached.untrimmed, cached.tag.clone(), true)
  } else {
    drop(entry);
    let build_started = Instant::now();
    let payload = build_bootstrap_payload(store, hooks, cfg, meta);
    PagePhases::record_lap(phases.as_deref_mut(), build_started, |p| &mut p.bootstrap_build_ms);
    let mut payload = payload?;
    let body_started = Instant::now();
    // The live state follows the trim: it is state, not message tail, so the message budget does not count it.
    live.insert_into(payload.value.as_object_mut().expect("the bootstrap payload is an object"));
    let body = Bytes::from(charliebot_compat::json::fast_json_bytes(&payload.value));
    let untrimmed = payload.untrimmed_wire_bytes;
    let tag = entity_tag(&body);
    PagePhases::record_lap(phases.as_deref_mut(), body_started, |p| &mut p.bootstrap_body_ms);
    let held = inputs.is_some();
    entry = memo.entry.lock().expect("the bootstrap body memo mutex is not poisoned");
    if let Some(inputs) = &inputs {
      *entry = Some(BodyMemoEntry {
        key: PageBootstrapKey::from_inputs(inputs),
        body: body.clone(),
        tag: tag.clone(),
        compressed: None,
        untrimmed,
      });
    }
    (body, untrimmed, tag, held)
  };
  PagePhases::note(phases.as_deref_mut(), |p| {
    p.bootstrap_bytes = Some(plain.len() as u64);
    p.identity_bytes = Some(plain.len() as u64);
  });
  let Some(coding) = encoding.compressed() else {
    PagePhases::note(phases, |p| p.encoding = Some("identity"));
    return Ok((plain, None, untrimmed, tag));
  };
  let compress_started = Instant::now();
  let bytes = kept_bootstrap_form(memo, entry, &plain, coding, held, |body| match coding {
    CompressedEncoding::Gzip => gzip_level_one(body),
    CompressedEncoding::Zstd => zstd_request_body(body),
    CompressedEncoding::Brotli => brotli_form::fast_body(body),
  });
  PagePhases::record_lap(phases.as_deref_mut(), compress_started, |p| &mut p.compression_ms);
  PagePhases::note(phases, |p| {
    p.encoding = Some(coding.content_encoding());
    p.compressed_bytes = Some(bytes.len() as u64);
  });
  Ok((bytes, Some(coding), untrimmed, tag))
}

/// The compressed form of one bootstrap body: the form the memo holds for `plain`, or `compress`'s output. The output
/// is kept when `held` says the memo keeps this body. The compression runs with the memo's lock released; the form is
/// kept only while the memo still holds `plain`.
fn kept_bootstrap_form(
  memo: &BootstrapBodyMemo,
  entry: MutexGuard<'_, Option<BodyMemoEntry>>,
  plain: &Bytes,
  coding: CompressedEncoding,
  held: bool,
  compress: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Bytes {
  if !held {
    drop(entry);
    return Bytes::from(compress(&plain[..]));
  }
  kept_form::serve_locked(
    &memo.entry,
    entry,
    plain.clone(),
    |slot, plain| {
      slot
        .as_ref()
        .filter(|cached| is_same_body(&cached.body, plain))
        .and_then(|cached| CachedEncoding::held(&cached.compressed, coding))
    },
    |plain| compress(&plain[..]),
    |slot, plain, bytes| match slot.as_mut().filter(|cached| is_same_body(&cached.body, &plain)) {
      Some(cached) => CachedEncoding::keep(&mut cached.compressed, coding, bytes),
      None => bytes,
    },
  )
}

#[cfg(test)]
mod tests {
  use bytes::Bytes;
  use charliebot_compat::compression::{CompressedEncoding, gzip_level_one};

  use super::{BootstrapBodyMemo, kept_bootstrap_form};

  #[test]
  fn the_bootstrap_form_compresses_with_the_memo_unlocked() {
    let memo = BootstrapBodyMemo::default();
    let plain = Bytes::from_static(b"{\"session\":\"a\"}");
    let form = kept_bootstrap_form(
      &memo,
      memo.entry.lock().expect("the test holds the only lock"),
      &plain,
      CompressedEncoding::Gzip,
      false,
      |body| {
        assert!(memo.entry.try_lock().is_ok(), "the memo lock is free while the form compresses");
        gzip_level_one(body)
      },
    );
    assert_eq!(form.as_ref(), gzip_level_one(&plain).as_slice());
  }
}
