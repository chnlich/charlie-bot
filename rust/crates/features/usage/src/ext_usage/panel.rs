//! The quota panel's cache, keyed `<provider>:<label>`, and what its poll loop reads from outside.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use charliebot_services::usage::{
  PANEL_BAR_TONE, PANEL_EXPIRED, PANEL_PROVIDER, PANEL_PROVIDER_LABEL, PANEL_RESETS_AT,
  PANEL_UTILIZATION, PANEL_WINDOWS, QuotaAccount, bar_tone,
};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

/// The sleep after each paced fetch, and the sleep of a round that fetched nothing or had no accounts.
pub const EXT_USAGE_ROUND_GAP: Duration = Duration::from_secs(60);

/// What one round reads from outside the loop: the accounts the live config derives, the clock that judges expiry, and
/// the sidebar broadcast.
pub trait PollHost: Send + Sync {
  /// The quota accounts of the live config, in panel order.
  fn quota_accounts(&self) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>>;
  /// The time an emit judges expiry at.
  fn now(&self) -> UtcDateTime;
  /// A frame on the sidebar channel.
  fn broadcast_sidebar(&self, frame: Value) -> BoxFuture<'_, anyhow::Result<()>>;
  /// Replaces the stored readings, keyed like the panel's entries.
  fn store_readings(&self, readings: &Map<String, Value>) -> anyhow::Result<()>;
}

/// The cache of entries keyed `<provider>:<label>`, and the accounts of the latest round.
#[derive(Default)]
pub struct Panel {
  state: Mutex<PanelState>,
  /// Signalled at each round's start, when the accounts (and so the change notifiers) may have changed.
  pub(super) accounts_listed: Notify,
}

#[derive(Default)]
pub(super) struct PanelState {
  /// Entries in the latest round's account order, which is the order of the broadcast and of the route body.
  pub(super) cached: Map<String, Value>,
  /// The latest round's accounts by cache key. Every cached key has one.
  pub(super) accounts: HashMap<String, Arc<dyn QuotaAccount>>,
}

impl Panel {
  pub(super) fn lock(&self) -> MutexGuard<'_, PanelState> {
    self.state.lock().expect("the panel lock is never poisoned")
  }

  /// The start of one round: the round's accounts adopted, and the cache rebuilt in derivation order. Each kept account
  /// keeps its entry, a pending marker is seeded for each account not yet read, and the entries of dropped accounts
  /// are pruned.
  pub(crate) fn begin_round(&self, cycle: &[Arc<dyn QuotaAccount>]) {
    let mut state = self.lock();
    let PanelState { cached, accounts } = &mut *state;
    *accounts =
      cycle.iter().map(|account| (cache_key(account.as_ref()), Arc::clone(account))).collect();
    let mut previous = std::mem::take(cached);
    for account in cycle {
      let key = cache_key(account.as_ref());
      let entry = previous.remove(&key).unwrap_or_else(
        || json!({PANEL_PROVIDER: account.provider(), "account": account.label(), "pending": true}),
      );
      cached.entry(key).or_insert(entry);
    }
    drop(state);
    // A stored permit, not a notification to current waiters: the change loop may not be waiting at this instant.
    self.accounts_listed.notify_one();
  }

  /// One fetch's outcome, written into the panel. A reading replaces the entry. A failed fetch (`None`) keeps a real
  /// reading, and otherwise writes the error entry. The live fields are not stored: [`Panel::annotated`] adds them.
  pub(crate) fn record_fetch(
    &self,
    account: &dyn QuotaAccount,
    reading: Option<Map<String, Value>>,
  ) {
    let key = cache_key(account);
    let mut state = self.lock();
    let cached = &mut state.cached;
    match reading {
      Some(mut reading) => {
        reading.insert("account".to_string(), Value::String(account.label().to_string()));
        cached.insert(key, Value::Object(reading));
      }
      None => {
        if !cached.get(&key).is_some_and(is_reading) {
          cached.insert(
            key,
            json!({PANEL_PROVIDER: account.provider(), "account": account.label(), "error": account.last_error()}),
          );
        }
      }
    }
  }

  /// The entries as one emit shows them at `now`. Each emitted copy is annotated by its account, then gets the bar tone
  /// of each live window and its provider's display label. Nothing is written back into the cache.
  pub fn annotated(&self, now: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
    let state = self.lock();
    state
      .cached
      .iter()
      .map(|(key, entry)| {
        let account = state.accounts.get(key).expect("every cached key has its round's account");
        let mut marked = entry.as_object().expect("a cache entry is an object").clone();
        account.annotate(&mut marked, now)?;
        mark_bar_tones(&mut marked, now);
        marked.insert(
          PANEL_PROVIDER_LABEL.to_string(),
          Value::String(account.provider_label().to_string()),
        );
        Ok((key.clone(), Value::Object(marked)))
      })
      .collect()
  }

  /// The change notifiers of the latest round's accounts, each shared notifier once.
  pub(super) fn change_notifiers(&self) -> Vec<Arc<Notify>> {
    let state = self.lock();
    let mut notifiers: Vec<Arc<Notify>> = Vec::new();
    for notifier in state.accounts.values().filter_map(|account| account.change_notifier()) {
      if !notifiers.iter().any(|known| Arc::ptr_eq(known, &notifier)) {
        notifiers.push(notifier);
      }
    }
    notifiers
  }

  pub(super) fn cache_keys(&self) -> Vec<String> {
    self.lock().cached.keys().cloned().collect()
  }
}

/// Sets `bar_tone` on each window of an emitted entry that carries a number and has not expired, judged at `now`.
fn mark_bar_tones(entry: &mut Map<String, Value>, now: UtcDateTime) {
  let Some(Value::Array(windows)) = entry.get_mut(PANEL_WINDOWS) else {
    return;
  };
  for window in windows.iter_mut().filter_map(Value::as_object_mut) {
    if window.get(PANEL_EXPIRED) == Some(&Value::Bool(true)) {
      continue;
    }
    let Some(utilization) = window.get(PANEL_UTILIZATION).and_then(Value::as_f64) else {
      continue;
    };
    let resets_at = window
      .get(PANEL_RESETS_AT)
      .and_then(Value::as_str)
      .and_then(|text| UtcDateTime::parse(text).ok())
      .map(UtcDateTime::into_inner);
    let tone = bar_tone(utilization, resets_at, now.into_inner());
    window.insert(PANEL_BAR_TONE.to_string(), json!(tone.as_str()));
  }
}

pub(super) fn cache_key(account: &dyn QuotaAccount) -> String {
  format!("{}:{}", account.provider(), account.label())
}

/// Whether a cache entry is a reading, and neither the pending marker nor an error.
pub(super) fn is_reading(entry: &Value) -> bool {
  entry.get("error").is_none() && entry.get("pending").is_none()
}
