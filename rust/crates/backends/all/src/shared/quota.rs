//! The quota-panel accounts of the drivers. A round-based account implements [`QuotaRound`]; [`PanelAccount`] serves the
//! round to the panel as a `QuotaAccount`. Usage endpoints are read through [`usage_client`] and [`send_usage`].

use charliebot_core::accounts::DEFAULT_ACCOUNT_LABEL;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use charliebot_compat::http_client::{self, Policy};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::usage::{FetchOutcome, PANEL_WINDOWS, QuotaAccount};
use futures_util::future::BoxFuture;
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Map, Value};
use tokio::sync::Notify;

/// One panel round of a quota account. The round records its own failure, which `last_error` reads back.
pub trait QuotaRound: Send + Sync + 'static {
  const PROVIDER: &'static str;
  const PROVIDER_LABEL: &'static str;

  fn label(&self) -> &str {
    DEFAULT_ACCOUNT_LABEL
  }

  fn last_error(&self) -> String;

  /// One round: the panel entry it reads, or `None` when it reads none.
  fn fetch_round(&self) -> BoxFuture<'_, anyhow::Result<Option<Map<String, Value>>>>;

  /// One round's outcome. The default reads through `fetch_round`, where `None` is a failure.
  fn fetch_outcome(&self) -> BoxFuture<'_, anyhow::Result<FetchOutcome>> {
    Box::pin(async move {
      Ok(self.fetch_round().await?.map_or(FetchOutcome::Failed, FetchOutcome::Reading))
    })
  }

  /// `QuotaAccount::restore`. The default keeps nothing.
  fn restore(&self, _entry: &Map<String, Value>) -> anyhow::Result<()> {
    Ok(())
  }

  /// Whether a round is followed by the pace gap. The default is true.
  fn needs_pace_gap(&self) -> bool {
    true
  }

  /// The notifier that the round's live state wakes. The default has none.
  fn change_notifier(&self) -> Option<Arc<Notify>> {
    None
  }

  /// Marks one emitted copy of the stored entry at `now`, without writing into the stored entry. The default marks
  /// nothing.
  fn annotate(&self, _entry: &mut Map<String, Value>, _now: UtcDateTime) -> anyhow::Result<()> {
    Ok(())
  }
}

/// A round served to the quota panel as an account.
pub struct PanelAccount<R>(pub R);

impl<R: QuotaRound> QuotaAccount for PanelAccount<R> {
  fn provider(&self) -> &str {
    R::PROVIDER
  }

  fn provider_label(&self) -> &str {
    R::PROVIDER_LABEL
  }

  fn label(&self) -> &str {
    self.0.label()
  }

  fn last_error(&self) -> String {
    self.0.last_error()
  }

  fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>> {
    self.0.fetch_round()
  }

  fn fetch_outcome<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<FetchOutcome>> {
    self.0.fetch_outcome()
  }

  fn restore(&self, entry: &Map<String, Value>) -> anyhow::Result<()> {
    self.0.restore(entry)
  }

  fn needs_pace_gap(&self) -> bool {
    self.0.needs_pace_gap()
  }

  fn change_notifier(&self) -> Option<Arc<Notify>> {
    self.0.change_notifier()
  }

  fn annotate(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
    self.0.annotate(entry, now)
  }
}

/// Refuses a stored entry without a window list, which a pool reader of a restored reading requires.
pub fn ensure_windows(entry: &Map<String, Value>) -> anyhow::Result<()> {
  anyhow::ensure!(
    entry.get(PANEL_WINDOWS).is_some_and(Value::is_array),
    "the stored reading has no window list"
  );
  Ok(())
}

/// What a round-based account keeps between rounds: the message of its last failed round, and its reading.
#[derive(Default)]
pub struct CachedQuota<T> {
  pub last_error: String,
  pub reading: T,
}

/// The state that a round and its pool-member readers share.
#[derive(Default)]
pub struct CachedQuotaState<T>(Mutex<CachedQuota<T>>);

impl<T> CachedQuotaState<T> {
  pub fn lock(&self) -> MutexGuard<'_, CachedQuota<T>> {
    self.0.lock().expect("the quota state is not poisoned")
  }

  pub fn last_error(&self) -> String {
    self.lock().last_error.clone()
  }
}

/// The client of one usage read, which follows redirects. `what` names the read in the error.
pub fn usage_client(what: &str) -> anyhow::Result<Client> {
  http_client::client_with(Policy::Reqwest { follow_redirects: true })
    .with_context(|| format!("building the {what} HTTP client"))
}

/// Sends a usage request with a 30-second limit, and returns its response when the status is a success. `what` names
/// the read in each refusal.
pub async fn send_usage(request: RequestBuilder, what: &str) -> anyhow::Result<Response> {
  let response = request
    .timeout(Duration::from_secs(30))
    .send()
    .await
    .map_err(|_| anyhow!("{what} request failed"))?;
  if !response.status().is_success() {
    bail!("{what} returned HTTP {}", response.status());
  }
  Ok(response)
}
