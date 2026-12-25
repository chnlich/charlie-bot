//! The quota panel's cache and poll loop. The loop fetches one account per round-gap
//! sleep, in registration order. Each fetch rewrites that account's entry and broadcasts the whole panel on the sidebar
//! channel. [`restart`] carries the readings over a restart.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use charliebot_services::usage::{FetchOutcome, POLL_ERROR_EVENT};
use serde_json::{Map, Value, json};

use crate::quota_line;

mod panel;
mod restart;
use panel::cache_key;
pub use panel::{EXT_USAGE_ROUND_GAP, Panel, PollHost};
use restart::store_changes;
pub use restart::{Resumed, resume};

/// The wait between a live change and its broadcast. Changes inside the wait share one broadcast.
const CHANGE_BROADCAST_DEBOUNCE: Duration = Duration::from_secs(2);

/// The panel the poller writes and `GET /api/ext-usage` reads. Process-wide, shared by every caller.
static PANEL: LazyLock<Arc<Panel>> = LazyLock::new(Arc::default);

/// The process-wide panel as a handle that a spawned task can own.
pub fn panel_handle() -> Arc<Panel> {
  Arc::clone(&PANEL)
}

/// The process-wide panel that the routes read.
pub fn panel() -> &'static Panel {
  &PANEL
}

/// The poll loop, for its whole life: the rounds, and the debounced broadcasts of live changes. Both branches loop
/// forever, so the loop ends only when its task is cancelled, which drops both at once.
pub async fn poll_loop(panel: Arc<Panel>, host: Arc<dyn PollHost>, resumed: Resumed) {
  tokio::select! {
    () = poll_rounds(&panel, host.as_ref(), resumed) => {}
    () = change_broadcasts(&panel, host.as_ref()) => {}
  }
}

/// The rounds. A round that fails logs once, then sleeps one round gap before the next round.
async fn poll_rounds(panel: &Panel, host: &dyn PollHost, resumed: Resumed) {
  let Resumed { mut stored, first_wait } = resumed;
  tokio::time::sleep(first_wait).await;
  loop {
    if let Err(error) = poll_round(panel, host, &mut stored).await {
      tracing::error!(error = %format!("{error:#}"), "{}", POLL_ERROR_EVENT);
      tokio::time::sleep(EXT_USAGE_ROUND_GAP).await;
    }
  }
}

/// One round: the accounts are derived once, then each is fetched and broadcast in turn. A skipped account is neither
/// broadcast nor paced. A round that paces no account still waits one round gap, so that a round of skipped or local
/// accounts does not spin.
async fn poll_round(
  panel: &Panel,
  host: &dyn PollHost,
  stored: &mut Map<String, Value>,
) -> anyhow::Result<()> {
  let cycle = host.quota_accounts()?;
  panel.begin_round(&cycle);
  // An account that left the config leaves the store.
  store_changes(panel, host, stored);
  if cycle.is_empty() {
    tokio::time::sleep(EXT_USAGE_ROUND_GAP).await;
    return Ok(());
  }
  let mut paced = false;
  for account in &panel.fetch_order(&cycle) {
    let outcome = match account.fetch_outcome().await {
      Ok(outcome) => outcome,
      Err(error) => {
        tracing::error!(
          provider = account.provider(),
          account = account.label(),
          error = %format!("{error:#}"),
          "{}",
          POLL_ERROR_EVENT
        );
        FetchOutcome::Failed
      }
    };
    if matches!(outcome, FetchOutcome::Skipped) {
      continue;
    }
    let reading = match outcome {
      FetchOutcome::Reading(reading) => Some(reading),
      FetchOutcome::Failed | FetchOutcome::Skipped => None,
    };
    panel.record_fetch(account.as_ref(), reading);
    store_changes(panel, host, stored);
    broadcast_panel(panel, host).await?;
    // `providers` lists every cached key, the pending placeholders of the round included; `fetched` names this account.
    tracing::info!(fetched = %cache_key(account.as_ref()), providers = ?panel.cache_keys(), "ext_usage_fetched");
    if account.needs_pace_gap() {
      tokio::time::sleep(EXT_USAGE_ROUND_GAP).await;
      paced = true;
    }
  }
  if !paced {
    tokio::time::sleep(EXT_USAGE_ROUND_GAP).await;
  }
  Ok(())
}

/// The live changes. A change of any account's live state starts a debounce; the panel is broadcast when it ends, and
/// the changes inside it share that one broadcast. The accounts' notifiers are read again after each broadcast. With no
/// notifier there is no change to watch, so the branch waits for the next round to list its accounts, which is the
/// only point at which a notifier can appear. It never polls on a timer.
async fn change_broadcasts(panel: &Panel, host: &dyn PollHost) {
  loop {
    let notifiers = panel.change_notifiers();
    if notifiers.is_empty() {
      panel.accounts_listed.notified().await;
      continue;
    }
    let changes = notifiers.iter().map(|notifier| Box::pin(notifier.notified()));
    futures_util::future::select_all(changes).await;
    tokio::time::sleep(CHANGE_BROADCAST_DEBOUNCE).await;
    if let Err(error) = broadcast_panel(panel, host).await {
      tracing::error!(error = %format!("{error:#}"), "{}", POLL_ERROR_EVENT);
    }
  }
}

/// One broadcast of the whole panel, as it shows at the host's clock.
async fn broadcast_panel(panel: &Panel, host: &dyn PollHost) -> anyhow::Result<()> {
  let now = host.now();
  let providers = panel.annotated(now)?;
  let quota = quota_line::emitted(&providers, now)?;
  host.broadcast_sidebar(json!({"type": "ext_usage", "providers": providers, "quota": quota})).await
}

#[cfg(test)]
pub(super) mod tests {
  use std::collections::VecDeque;
  use std::future::Future;
  use std::pin::Pin;
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicUsize, Ordering};

  use charliebot_services::usage::QuotaAccount;
  use charliebot_services::usage::{PANEL_EXPIRED, PANEL_RESETS_AT, PANEL_WINDOWS};
  use charliebot_store::metadata::UtcDateTime;
  use futures_util::future::BoxFuture;
  use tokio::sync::Notify;
  use tokio::time::Instant;

  use super::*;

  type Outcome = Result<Option<Map<String, Value>>, String>;

  /// A quota account whose fetches follow a script. A skipping account reports `Skipped` and reads nothing. Its
  /// `annotate` marks each window whose reset has passed.
  struct StubAccount {
    provider: &'static str,
    provider_label: &'static str,
    label: &'static str,
    last_error: &'static str,
    script: Mutex<VecDeque<Outcome>>,
    skipping: bool,
    changed: Option<Arc<Notify>>,
  }

  impl QuotaAccount for StubAccount {
    fn provider(&self) -> &str {
      self.provider
    }

    fn provider_label(&self) -> &str {
      self.provider_label
    }

    fn label(&self) -> &str {
      self.label
    }

    fn last_error(&self) -> String {
      self.last_error.to_string()
    }

    fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>> {
      let outcome = self.script.lock().unwrap().pop_front().expect("the script covers every fetch");
      Box::pin(async move { outcome.map_err(anyhow::Error::msg) })
    }

    fn fetch_outcome<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<FetchOutcome>> {
      if self.skipping {
        return Box::pin(async { Ok(FetchOutcome::Skipped) });
      }
      Box::pin(async move {
        Ok(self.fetch().await?.map_or(FetchOutcome::Failed, FetchOutcome::Reading))
      })
    }

    fn change_notifier(&self) -> Option<Arc<Notify>> {
      self.changed.clone()
    }

    fn annotate(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
      if let Some(Value::Array(windows)) = entry.get_mut(PANEL_WINDOWS) {
        for window in windows {
          let resets_at =
            window.get(PANEL_RESETS_AT).and_then(Value::as_str).filter(|reset| !reset.is_empty());
          if resets_at.is_some_and(|reset| UtcDateTime::parse(reset).unwrap() <= now) {
            window.as_object_mut().unwrap().insert(PANEL_EXPIRED.to_string(), Value::Bool(true));
          }
        }
      }
      Ok(())
    }
  }

  fn stub(
    provider: &'static str,
    provider_label: &'static str,
    label: &'static str,
    last_error: &'static str,
    script: Vec<Outcome>,
  ) -> StubAccount {
    StubAccount {
      provider,
      provider_label,
      label,
      last_error,
      script: Mutex::new(script.into()),
      skipping: false,
      changed: None,
    }
  }

  pub(super) fn account(
    provider: &'static str,
    provider_label: &'static str,
    label: &'static str,
    last_error: &'static str,
    script: Vec<Outcome>,
  ) -> Arc<dyn QuotaAccount> {
    Arc::new(stub(provider, provider_label, label, last_error, script))
  }

  /// An account whose every round is skipped, and whose live changes wake `changed`.
  fn skipping_account(changed: Option<Arc<Notify>>) -> Arc<dyn QuotaAccount> {
    Arc::new(StubAccount {
      skipping: true,
      changed,
      ..stub("claude", "Claude", "main", "no data", Vec::new())
    })
  }

  pub(super) fn reading(utilization: f64, resets_at: &str) -> Outcome {
    let window = json!({"window_minutes": 300, "utilization": utilization, "resets_at": resets_at});
    Ok(Some(
      json!({"windows": [window], "fetched_at": "2026-01-01T00:00:00+00:00", "provider": "claude"})
        .as_object()
        .unwrap()
        .clone(),
    ))
  }

  type Derive = dyn Fn(usize) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> + Send + Sync;

  /// The poll host: accounts from a function of the round's index, a settable clock, and the frames it received.
  pub(super) struct StubHost {
    derive: Box<Derive>,
    derivations: AtomicUsize,
    now: Mutex<UtcDateTime>,
    frames: Mutex<Vec<Value>>,
    pub(super) stored: Mutex<Map<String, Value>>,
  }

  impl StubHost {
    pub(super) fn new(
      derive: impl Fn(usize) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> + Send + Sync + 'static,
      now: &str,
    ) -> Arc<Self> {
      Arc::new(Self {
        derive: Box::new(derive),
        derivations: AtomicUsize::new(0),
        now: Mutex::new(UtcDateTime::parse(now).unwrap()),
        frames: Mutex::new(Vec::new()),
        stored: Mutex::new(Map::new()),
      })
    }

    fn frames(&self) -> Vec<Value> {
      self.frames.lock().unwrap().clone()
    }

    fn derivations(&self) -> usize {
      self.derivations.load(Ordering::SeqCst)
    }
  }

  impl PollHost for StubHost {
    fn quota_accounts(&self) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
      let round = self.derivations.fetch_add(1, Ordering::SeqCst);
      (self.derive)(round)
    }

    fn now(&self) -> UtcDateTime {
      *self.now.lock().unwrap()
    }

    fn broadcast_sidebar(&self, frame: Value) -> BoxFuture<'_, anyhow::Result<()>> {
      self.frames.lock().unwrap().push(frame);
      Box::pin(async { Ok(()) })
    }

    fn store_readings(&self, readings: &Map<String, Value>) -> anyhow::Result<()> {
      *self.stored.lock().unwrap() = readings.clone();
      Ok(())
    }
  }

  pub(super) type PollFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

  /// The loop, not yet started. Each `run_until` advances it to one instant on the paused clock.
  fn start_loop(panel: &Arc<Panel>, host: &Arc<StubHost>) -> PollFuture {
    let host = Arc::clone(host) as Arc<dyn PollHost>;
    Box::pin(poll_loop(Arc::clone(panel), host, Resumed::fresh()))
  }

  /// The loop, run until `at` after `start`. The loop never ends, so the timeout must fire.
  pub(super) async fn run_until(poll: &mut PollFuture, start: Instant, at: Duration) {
    let remaining = (start + at).saturating_duration_since(Instant::now());
    assert!(
      tokio::time::timeout(remaining, poll.as_mut()).await.is_err(),
      "the poll loop never ends"
    );
  }

  fn providers(frame: &Value) -> &Map<String, Value> {
    frame["providers"].as_object().expect("a frame carries the providers map")
  }

  pub(super) fn keys(map: &Map<String, Value>) -> Vec<&str> {
    map.keys().map(String::as_str).collect()
  }

  #[tokio::test(start_paused = true)]
  async fn a_round_seeds_pending_markers_in_derivation_order_and_broadcasts_each_fetch() {
    let main = account("claude", "Claude", "main", "no data", vec![reading(1.0, "")]);
    let ext = account("claude", "Claude", "ext-1", "credentials not found", vec![Ok(None)]);
    let codex = account(
      "codex",
      "Codex",
      "main",
      "no data",
      vec![Ok(Some(json!({"provider": "codex"}).as_object().unwrap().clone()))],
    );
    let host = StubHost::new(
      move |_| Ok(vec![Arc::clone(&main), Arc::clone(&ext), Arc::clone(&codex)]),
      "2026-01-01T00:00:00Z",
    );
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(150)).await;

    let frames = host.frames();
    assert_eq!(frames.len(), 3);
    for frame in &frames {
      assert_eq!(keys(frame.as_object().unwrap()), ["type", "providers", "quota"]);
      assert_eq!(frame["type"], "ext_usage");
    }
    assert_eq!(keys(providers(&frames[0])), ["claude:main", "claude:ext-1", "codex:main"]);
    assert_eq!(
      providers(&frames[0])["claude:ext-1"],
      json!({"provider": "claude", "account": "ext-1", "pending": true, "provider_label": "Claude"})
    );
    assert_eq!(
      providers(&frames[0])["codex:main"],
      json!({"provider": "codex", "account": "main", "pending": true, "provider_label": "Codex"})
    );
    assert_eq!(
      providers(&frames[1])["claude:ext-1"],
      json!({"provider": "claude", "account": "ext-1", "error": "credentials not found", "provider_label": "Claude"})
    );
    assert_eq!(keys(providers(&frames[2])), ["claude:main", "claude:ext-1", "codex:main"]);
    assert_eq!(providers(&frames[2])["codex:main"]["account"], "main");
  }

  #[tokio::test(start_paused = true)]
  async fn a_dropped_account_is_pruned_when_the_next_round_no_longer_lists_it() {
    let main =
      account("claude", "Claude", "main", "no data", vec![reading(1.0, ""), reading(3.0, "")]);
    let gone = account("claude", "Claude", "gone", "no data", vec![reading(2.0, "")]);
    let host = StubHost::new(
      move |round| {
        Ok(if round == 0 {
          vec![Arc::clone(&main), Arc::clone(&gone)]
        } else {
          vec![Arc::clone(&main)]
        })
      },
      "2026-01-01T00:00:00Z",
    );
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(150)).await;

    assert_eq!(keys(&panel.lock().cached), ["claude:main"]);
    assert_eq!(keys(providers(&host.frames()[2])), ["claude:main"]);
  }

  #[tokio::test(start_paused = true)]
  async fn an_account_the_config_inserts_takes_its_position_at_the_next_round() {
    let main =
      account("claude", "Claude", "main", "no data", vec![reading(1.0, ""), reading(1.0, "")]);
    let ext_1 =
      account("claude", "Claude", "ext-1", "no data", vec![reading(2.0, ""), reading(2.0, "")]);
    let ext_5 = account("claude", "Claude", "ext-5", "no data", vec![reading(5.0, "")]);
    let dataset =
      account("claude", "Claude", "dataset", "no data", vec![reading(3.0, ""), reading(3.0, "")]);
    let host = StubHost::new(
      move |round| match round {
        0 => Ok(vec![Arc::clone(&main), Arc::clone(&ext_1), Arc::clone(&dataset)]),
        _ => {
          Ok(vec![Arc::clone(&main), Arc::clone(&ext_1), Arc::clone(&ext_5), Arc::clone(&dataset)])
        }
      },
      "2026-01-01T00:00:00Z",
    );
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(370)).await;

    let frames = host.frames();
    assert_eq!(frames.len(), 7);
    assert_eq!(keys(providers(&frames[2])), ["claude:main", "claude:ext-1", "claude:dataset"]);
    for frame in &frames[3..] {
      assert_eq!(
        keys(providers(frame)),
        ["claude:main", "claude:ext-1", "claude:ext-5", "claude:dataset"]
      );
    }
    assert_eq!(providers(&frames[6])["claude:dataset"]["windows"][0]["utilization"], 3.0);
    let body = panel.annotated(UtcDateTime::now()).unwrap();
    assert_eq!(keys(&body), ["claude:main", "claude:ext-1", "claude:ext-5", "claude:dataset"]);
  }

  #[tokio::test(start_paused = true)]
  async fn a_failed_fetch_after_a_real_reading_keeps_the_reading() {
    let main =
      account("claude", "Claude", "main", "rate limited", vec![reading(42.0, ""), Ok(None)]);
    let host = StubHost::new(move |_| Ok(vec![Arc::clone(&main)]), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(90)).await;

    let frames = host.frames();
    assert_eq!(frames.len(), 2);
    let state = panel.lock();
    let kept = &state.cached["claude:main"];
    assert_eq!(kept["windows"][0]["utilization"], 42.0);
    assert_eq!(kept["account"], "main");
    assert!(kept.get("error").is_none());
    assert_eq!(providers(&frames[1])["claude:main"]["windows"][0]["utilization"], 42.0);
  }

  #[tokio::test(start_paused = true)]
  async fn a_5xx_error_after_a_real_reading_keeps_the_reading() {
    let outage =
      "Server error '503 Service Unavailable' for url 'https://api.anthropic.com/api/oauth/usage'";
    let main = account(
      "claude",
      "Claude",
      "main",
      "no data",
      vec![reading(42.0, ""), Err(outage.to_string())],
    );
    let host = StubHost::new(move |_| Ok(vec![Arc::clone(&main)]), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(90)).await;

    let frames = host.frames();
    assert_eq!(frames.len(), 2);
    let state = panel.lock();
    let kept = &state.cached["claude:main"];
    assert_eq!(kept["windows"][0]["utilization"], 42.0);
    assert!(kept.get("error").is_none());
    assert_eq!(providers(&frames[1])["claude:main"]["windows"][0]["utilization"], 42.0);
  }

  #[tokio::test(start_paused = true)]
  async fn a_failed_fetch_after_a_pending_marker_writes_the_error_entry() {
    let main = account("claude", "Claude", "main", "no data", vec![reading(1.0, "")]);
    let ext = account("claude", "Claude", "ext-1", "rate limited", vec![Ok(None)]);
    let host =
      StubHost::new(move |_| Ok(vec![Arc::clone(&main), Arc::clone(&ext)]), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(90)).await;

    let frames = host.frames();
    assert_eq!(
      providers(&frames[0])["claude:ext-1"],
      json!({"provider": "claude", "account": "ext-1", "pending": true, "provider_label": "Claude"})
    );
    assert_eq!(
      providers(&frames[1])["claude:ext-1"],
      json!({"provider": "claude", "account": "ext-1", "error": "rate limited", "provider_label": "Claude"})
    );
  }

  #[tokio::test(start_paused = true)]
  async fn a_quota_accounts_error_logs_once_and_sleeps_the_round_gap_before_the_next_round() {
    let main = account("claude", "Claude", "main", "no data", vec![reading(1.0, "")]);
    let host = StubHost::new(
      move |round| match round {
        0 => Err(anyhow::anyhow!("config is unreadable")),
        _ => Ok(vec![Arc::clone(&main)]),
      },
      "2026-01-01T00:00:00Z",
    );
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(30)).await;
    assert_eq!((host.derivations(), host.frames().len()), (1, 0));

    run_until(&mut poll, start, Duration::from_secs(90)).await;
    assert_eq!((host.derivations(), host.frames().len()), (2, 1));
    assert_eq!(keys(&panel.lock().cached), ["claude:main"]);
  }

  #[tokio::test(start_paused = true)]
  async fn a_round_with_no_accounts_sleeps_once_and_broadcasts_nothing() {
    let host = StubHost::new(|_| Ok(Vec::new()), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(30)).await;
    assert_eq!(host.derivations(), 1);

    run_until(&mut poll, start, Duration::from_secs(150)).await;
    assert_eq!(host.derivations(), 3);
    assert!(host.frames().is_empty());
    assert!(panel.annotated(UtcDateTime::now()).unwrap().is_empty());
  }

  #[tokio::test(start_paused = true)]
  async fn expiry_marks_are_judged_at_each_emit_and_never_written_into_the_cache() {
    let main = account(
      "claude",
      "Claude",
      "main",
      "no data",
      vec![reading(1.0, "2026-01-01T03:00:00+00:00"), reading(1.0, "2026-01-01T03:00:00+00:00")],
    );
    let host = StubHost::new(move |_| Ok(vec![Arc::clone(&main)]), "2026-01-01T02:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(30)).await;
    *host.now.lock().unwrap() = UtcDateTime::parse("2026-01-01T04:00:00Z").unwrap();
    run_until(&mut poll, start, Duration::from_secs(90)).await;

    let frames = host.frames();
    assert!(providers(&frames[0])["claude:main"]["windows"][0].get(PANEL_EXPIRED).is_none());
    assert_eq!(providers(&frames[1])["claude:main"]["windows"][0][PANEL_EXPIRED], true);
    assert!(panel.lock().cached["claude:main"]["windows"][0].get(PANEL_EXPIRED).is_none());
  }

  #[tokio::test(start_paused = true)]
  async fn an_all_skipped_round_broadcasts_nothing_and_waits_one_round_gap() {
    let main = skipping_account(None);
    let host = StubHost::new(move |_| Ok(vec![Arc::clone(&main)]), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(30)).await;
    assert_eq!(host.derivations(), 1);

    run_until(&mut poll, start, Duration::from_secs(90)).await;
    assert_eq!(host.derivations(), 2);
    assert!(host.frames().is_empty());
  }

  #[tokio::test(start_paused = true)]
  async fn a_live_change_broadcasts_once_after_the_debounce() {
    let changed = Arc::new(Notify::new());
    let main = skipping_account(Some(Arc::clone(&changed)));
    let host = StubHost::new(move |_| Ok(vec![Arc::clone(&main)]), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    let mut poll = start_loop(&panel, &host);
    let start = Instant::now();

    run_until(&mut poll, start, Duration::from_secs(10)).await;
    changed.notify_one();
    run_until(&mut poll, start, Duration::from_secs(11)).await;
    assert!(host.frames().is_empty(), "the change waits out the debounce");

    run_until(&mut poll, start, Duration::from_secs(13)).await;
    let frames = host.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(keys(frames[0].as_object().unwrap()), ["type", "providers", "quota"]);
  }

  #[tokio::test(start_paused = true)]
  async fn no_change_notifier_waits_for_a_round_without_timer_wakes() {
    // No Claude login is configured, so no round lists an account and no account supplies a notifier.
    let host = StubHost::new(|_| Ok(Vec::new()), "2026-01-01T00:00:00Z");
    let panel = Arc::new(Panel::default());
    assert!(panel.change_notifiers().is_empty());

    let polls = Arc::new(AtomicUsize::new(0));
    let mut changes = Box::pin(change_broadcasts(&panel, host.as_ref()));
    let counted = {
      let polls = Arc::clone(&polls);
      futures_util::future::poll_fn(move |cx| {
        polls.fetch_add(1, Ordering::SeqCst);
        changes.as_mut().poll(cx)
      })
    };

    assert!(
      tokio::time::timeout(Duration::from_secs(600), counted).await.is_err(),
      "the branch never completes"
    );
    // The timeout polls the branch at its start and once more when it fires. A timer-driven loop would poll it every 2 s.
    assert_eq!(
      polls.load(Ordering::SeqCst),
      2,
      "the branch is polled at start and at the deadline, never between"
    );
    assert!(host.frames().is_empty(), "no live change means no broadcast");
  }

  #[test]
  fn annotated_marks_each_live_window_with_its_bar_tone_on_every_provider() {
    let now = UtcDateTime::parse("2026-01-01T00:00:00Z").unwrap();
    let claude = account("claude", "Claude", "main", "no data", Vec::new());
    let codex = account("codex", "Codex", "main", "no data", Vec::new());
    let panel = Panel::default();
    panel.begin_round(&[Arc::clone(&claude), Arc::clone(&codex)]);
    let sample = |utilization| reading(utilization, "").unwrap().unwrap();
    panel.record_fetch(claude.as_ref(), Some(sample(95.0)));
    panel.record_fetch(codex.as_ref(), Some(sample(30.0)));

    let providers = panel.annotated(now).unwrap();

    assert_eq!(providers["claude:main"]["windows"][0]["bar_tone"], "warn");
    assert_eq!(providers["codex:main"]["windows"][0]["bar_tone"], "ok");
  }
}
