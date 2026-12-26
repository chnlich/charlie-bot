//! What the panel takes over a restart. The host stores the readings whenever they change. A new process puts them
//! back before anything reads the panel, and goes on where the old loop stopped.

use std::sync::Arc;
use std::time::Duration;

use charliebot_services::usage::{PANEL_FETCHED_AT, POLL_ERROR_EVENT, QuotaAccount};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Map, Value};

use super::panel::{EXT_USAGE_ROUND_GAP, Panel, PanelState, PollHost, cache_key, is_reading};

/// What a process takes over from the one before it: the readings that one stored.
pub struct Resumed {
  pub(super) stored: Map<String, Value>,
  /// The wait before the first fetch.
  pub(super) first_wait: Duration,
}

impl Resumed {
  /// A start with no earlier process to follow: nothing stored, and no wait.
  pub fn fresh() -> Self {
    Self { stored: Map::new(), first_wait: Duration::ZERO }
  }
}

/// Fills the panel with the stored readings, before anything reads it or fetches. The process that stored them may have
/// sent a request just before it stopped, so the first fetch waits one round gap.
pub fn resume(panel: &Panel, host: &dyn PollHost, stored: Map<String, Value>) -> Resumed {
  match host.quota_accounts() {
    Ok(cycle) => {
      panel.begin_round(&cycle);
      panel.restore(&stored);
    }
    Err(error) => {
      tracing::error!(error = %format!("{error:#}"), "{}", POLL_ERROR_EVENT);
    }
  }
  Resumed { stored, first_wait: EXT_USAGE_ROUND_GAP }
}

/// Stores the panel's readings when they differ from `stored`, the readings last stored. The write runs to its end on
/// this task, so a cancelled loop leaves no write behind for the next process to meet.
pub(super) fn store_changes(panel: &Panel, host: &dyn PollHost, stored: &mut Map<String, Value>) {
  let readings = panel.readings();
  if readings == *stored {
    return;
  }
  match host.store_readings(&readings) {
    Ok(()) => *stored = readings,
    Err(error) => tracing::error!(error = %format!("{error:#}"), "{}", POLL_ERROR_EVENT),
  }
}

impl Panel {
  /// The entries that hold a reading, as the panel holds them.
  fn readings(&self) -> Map<String, Value> {
    let state = self.lock();
    let readings = state.cached.iter().filter(|(_, entry)| is_reading(entry));
    readings.map(|(key, entry)| (key.clone(), entry.clone())).collect()
  }

  /// Puts each stored reading back into its account's entry and hands it to the account. A stored entry whose account
  /// is not listed is left out, and one that the account refuses is logged and left out.
  fn restore(&self, stored: &Map<String, Value>) {
    let mut state = self.lock();
    let PanelState { cached, accounts } = &mut *state;
    for (key, entry) in stored {
      let Some(account) = accounts.get(key) else {
        continue;
      };
      let reading = entry.as_object().expect("a stored reading is an object");
      match account.restore(reading) {
        Ok(()) => {
          cached.insert(key.clone(), entry.clone());
        }
        Err(error) => tracing::error!(
          account = %key,
          error = %format!("{error:#}"),
          "ext_usage_stored_reading_refused"
        ),
      }
    }
  }

  /// The order of one round's fetches: the accounts with no reading, then the oldest reading first. A process that
  /// stops early in a round therefore leaves the rest at the front of the next process's first round.
  pub(super) fn fetch_order(&self, cycle: &[Arc<dyn QuotaAccount>]) -> Vec<Arc<dyn QuotaAccount>> {
    let state = self.lock();
    let mut order = cycle.to_vec();
    order.sort_by_cached_key(|account| {
      let entry = state.cached.get(&cache_key(account.as_ref()));
      let sampled = entry.and_then(|entry| entry.get(PANEL_FETCHED_AT)).and_then(Value::as_str);
      sampled.and_then(|text| UtcDateTime::parse(text).ok())
    });
    order
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;
  use std::sync::Mutex;

  use charliebot_services::usage::PANEL_EXPIRED;
  use futures_util::future::BoxFuture;
  use serde_json::json;
  use tokio::time::Instant;

  use super::super::poll_loop;
  use super::super::tests::{PollFuture, StubHost, account, keys, reading, run_until};
  use super::*;

  #[test]
  fn a_restart_before_the_first_sample_finds_an_empty_map() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("state/quota_readings.json");
    assert_eq!(crate::quota_store::open(&path).unwrap(), None);
    let stored = crate::quota_store::open(&path).unwrap().unwrap();
    assert!(stored.is_empty());
    let host = StubHost::new(|_| Ok(vec![]), "2026-01-01T00:00:00Z");
    let resumed = resume(&Panel::default(), host.as_ref(), stored);
    assert_eq!(resumed.first_wait.as_secs(), 60);
  }

  #[tokio::test(start_paused = true)]
  async fn repeated_short_lived_processes_reach_every_account_at_the_pace() {
    const LABELS: [&str; 13] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m"];
    let fetches = Arc::new(Mutex::new(Vec::<(&'static str, Instant)>::new()));
    let mut stored = None;
    let start = Instant::now();
    for _ in 0..5 {
      let accounts: Vec<Arc<dyn QuotaAccount>> = LABELS
        .iter()
        .map(|&label| Arc::new(TimedAccount { label, fetches: Arc::clone(&fetches), start }) as _)
        .collect();
      let host = StubHost::new(move |_| Ok(accounts.clone()), "2026-01-01T00:00:00Z");
      let panel = Arc::new(Panel::default());
      let resumed = match stored.take() {
        Some(stored) => resume(&panel, host.as_ref(), stored),
        None => Resumed::fresh(),
      };
      let mut poll: PollFuture =
        Box::pin(poll_loop(panel, Arc::clone(&host) as Arc<dyn PollHost>, resumed));
      let before = fetches.lock().unwrap().len();
      while fetches.lock().unwrap().len() < before + 3 {
        run_until(&mut poll, Instant::now(), Duration::from_secs(1)).await;
      }
      stored = Some(host.stored.lock().unwrap().clone());
    }

    let fetches = fetches.lock().unwrap();
    let reached: HashSet<_> = fetches.iter().map(|(label, _)| *label).collect();
    assert_eq!(reached.len(), LABELS.len());
    for pair in fetches.windows(2) {
      assert!(pair[1].1 - pair[0].1 >= EXT_USAGE_ROUND_GAP, "{pair:?}");
    }
  }

  /// An account that logs each fetch and reads a sample stamped with the paused clock's age.
  struct TimedAccount {
    label: &'static str,
    fetches: Arc<Mutex<Vec<(&'static str, Instant)>>>,
    start: Instant,
  }

  impl QuotaAccount for TimedAccount {
    fn provider(&self) -> &str {
      "claude"
    }

    fn provider_label(&self) -> &str {
      "Claude"
    }

    fn label(&self) -> &str {
      self.label
    }

    fn last_error(&self) -> String {
      String::new()
    }

    fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>> {
      let now = Instant::now();
      self.fetches.lock().unwrap().push((self.label, now));
      let seconds = (now - self.start).as_secs();
      let fetched_at = format!("2026-01-01T{:02}:{:02}:00Z", seconds / 3600, seconds / 60 % 60);
      let entry = json!({"provider": "claude", "windows": [], "fetched_at": fetched_at});
      Box::pin(async move { Ok(entry.as_object().cloned()) })
    }
  }

  #[test]
  fn a_restored_panel_shows_what_the_stored_one_showed_and_keeps_it_over_a_failed_fetch() {
    let now = UtcDateTime::parse("2026-01-01T04:00:00Z").unwrap();
    let cycle = || {
      vec![
        account("claude", "Claude", "main", "no data", Vec::new()),
        account("claude", "Claude", "ext-1", "no data", Vec::new()),
      ]
    };
    let before = Panel::default();
    let accounts = cycle();
    before.begin_round(&accounts);
    let sample = reading(42.0, "2026-01-01T03:00:00+00:00").unwrap();
    before.record_fetch(accounts[0].as_ref(), sample);
    before.record_fetch(accounts[1].as_ref(), None);
    let stored = before.readings();
    assert_eq!(keys(&stored), ["claude:main"], "an error entry is not stored");

    let after = Panel::default();
    let host = StubHost::new(move |_| Ok(cycle()), "2026-01-01T04:00:00Z");
    resume(&after, host.as_ref(), stored);
    let shown = after.annotated(now).unwrap();

    assert_eq!(shown["claude:main"], before.annotated(now).unwrap()["claude:main"]);
    assert_eq!(shown["claude:main"]["windows"][0][PANEL_EXPIRED], true);
    assert_eq!(shown["claude:ext-1"]["pending"], true, "no stored reading stays loading");
    after.record_fetch(accounts[0].as_ref(), None);
    assert_eq!(after.annotated(now).unwrap(), shown);
  }

  #[tokio::test(start_paused = true)]
  async fn a_dropped_account_leaves_the_stored_readings() {
    let main = account("claude", "Claude", "main", "no data", vec![reading(1.0, "")]);
    let host = StubHost::new(move |_| Ok(vec![Arc::clone(&main)]), "2026-01-01T00:00:00Z");
    let gone =
      json!({"provider": "claude", "account": "gone", "fetched_at": "2026-01-01T00:00:00Z"});
    let stored = Map::from_iter([("claude:gone".to_string(), gone)]);
    let panel = Arc::new(Panel::default());
    let resumed = resume(&panel, host.as_ref(), stored.clone());
    *host.stored.lock().unwrap() = stored;
    let mut poll: PollFuture =
      Box::pin(poll_loop(panel, Arc::clone(&host) as Arc<dyn PollHost>, resumed));

    run_until(&mut poll, Instant::now(), Duration::from_secs(90)).await;

    assert_eq!(keys(&host.stored.lock().unwrap()), ["claude:main"]);
  }
}
