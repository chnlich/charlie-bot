//! The chat page's session bootstrap and the memo that serves a repeat of it.
//!
//! The payload is the page's largest value, and its text is its whole escaped form, so a page request that
//! rebuilds it serializes the session's message tail from scratch. The memo keeps the last few sessions'
//! bootstraps, each while every payload input still holds its value.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::projection::{EVENT_COUNT_FIELD, PENDING_DRAFT_FIELD};
use charliebot_store::{Store, StoreResult};
use serde_json::Value;

use crate::page_phases::PagePhases;

use super::bootstrap_payload::{PageBootstrapKey, build_bootstrap_payload, page_bootstrap_inputs};
use super::live_state::LiveState;

/// A session page's bootstrap payload as the page carries it.
///
/// The `session` object is the payload's largest value, and the page reads it without changing it. A memo hit
/// therefore hands back the object the memo built instead of copying it.
#[derive(Clone)]
pub struct PageBootstrap {
  /// The payload's Jinja `tojson` text, the value the page's `SESSION_BOOTSTRAP` constant carries.
  pub text: Arc<String>,
  /// The payload's `session` object.
  pub session: Arc<Value>,
  pub pending_draft: Value,
  pub event_count: Value,
}

/// The page bootstraps the last few sessions produced, newest last, each kept while every payload input still holds
/// its value.
///
/// A reader who moves between two sessions asks for a payload the page built a moment ago, and one slot would
/// rebuild it on every switch.
#[derive(Default)]
pub struct PageBootstrapMemo {
  entries: Mutex<Vec<(PageBootstrapKey, PageBootstrap)>>,
}

/// The bootstraps one page keeps: the session it served most recently, and the ones before it a reader comes back to.
const PAGE_BOOTSTRAP_MEMO_ENTRIES: usize = 4;

/// The bootstrap payload of `meta`, with its text taken from `memo` when every payload input still holds its value.
///
/// A memo hit hands back the payload the memo holds, whose `session` object it shares, so a page request serves the
/// largest value the page carries without copying it.
pub fn page_bootstrap(
  memo: &PageBootstrapMemo,
  store: &Store,
  hooks: &RuntimeHooks,
  cfg: &Arc<CharlieBotConfig>,
  meta: &SessionMetadata,
  live: &LiveState,
) -> StoreResult<PageBootstrap> {
  page_bootstrap_timed(memo, store, hooks, cfg, meta, live, None)
}

/// [`page_bootstrap`] recording the inputs lap, the memo wait and hit, and the payload build into `phases`.
pub fn page_bootstrap_timed(
  memo: &PageBootstrapMemo,
  store: &Store,
  hooks: &RuntimeHooks,
  cfg: &Arc<CharlieBotConfig>,
  meta: &SessionMetadata,
  live: &LiveState,
  mut phases: Option<&mut PagePhases>,
) -> StoreResult<PageBootstrap> {
  let inputs_started = Instant::now();
  let inputs = page_bootstrap_inputs(store, hooks, cfg, meta, live);
  PagePhases::record_lap(phases.as_deref_mut(), inputs_started, |p| &mut p.bootstrap_inputs_ms);
  let inputs = inputs?;
  if let Some(inputs) = &inputs {
    let wait_started = Instant::now();
    let mut entries = memo.entries.lock().expect("the page bootstrap memo mutex is not poisoned");
    PagePhases::record_lap(phases.as_deref_mut(), wait_started, |p| &mut p.bootstrap_memo_wait_ms);
    if let Some(at) = entries.iter().position(|(cached_key, _)| cached_key.matches(inputs)) {
      // The session served again is the newest entry, so an eviction takes the one served longest ago.
      let entry = entries.remove(at);
      let bootstrap = entry.1.clone();
      entries.push(entry);
      PagePhases::note(phases.as_deref_mut(), |p| p.bootstrap_memo_hit = Some(true));
      return Ok(bootstrap);
    }
    PagePhases::note(phases.as_deref_mut(), |p| p.bootstrap_memo_hit = Some(false));
  }
  let build_started = Instant::now();
  let payload = build_bootstrap_payload(store, hooks, cfg, meta);
  PagePhases::record_lap(phases, build_started, |p| &mut p.bootstrap_build_ms);
  let mut payload = payload?;
  live.insert_into(payload.value.as_object_mut().expect("the bootstrap payload is an object"));
  let bootstrap = PageBootstrap {
    text: Arc::new(charliebot_compat::jinja::tojson_text(&payload.value)),
    session: Arc::new(payload.value["session"].clone()),
    pending_draft: payload.value[PENDING_DRAFT_FIELD].clone(),
    event_count: payload.value[EVENT_COUNT_FIELD].clone(),
  };
  if let Some(inputs) = inputs {
    let mut entries = memo.entries.lock().expect("the page bootstrap memo mutex is not poisoned");
    entries.push((PageBootstrapKey::from_inputs(&inputs), bootstrap.clone()));
    if entries.len() > PAGE_BOOTSTRAP_MEMO_ENTRIES {
      entries.remove(0);
    }
  }
  Ok(bootstrap)
}
