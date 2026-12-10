//! The quota-panel accounts of the drivers. A round-based account implements [`QuotaRound`]; [`PanelAccount`] serves the
//! round to the panel as a `QuotaAccount`. Usage endpoints are read through [`usage_client`] and [`send_usage`].

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use charliebot_compat::http_client::{self, Policy};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::usage::{DEFAULT_ACCOUNT_LABEL, QuotaAccount};
use futures_util::future::BoxFuture;
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Map, Value};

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

  /// The entry as one emit shows it at `now`, without writing into `entry`. The default shows the stored entry.
  fn mark_expired(&self, entry: &Map<String, Value>, _now: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
    Ok(entry.clone())
  }

  /// Sets or clears the `login_required` flag after each fetch. The default changes nothing.
  fn mark_login_required(&self, _entry: &mut Map<String, Value>, _now: UtcDateTime) -> anyhow::Result<()> {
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

  fn mark_login_required(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
    self.0.mark_login_required(entry, now)
  }

  fn mark_expired(&self, entry: &Map<String, Value>, now: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
    self.0.mark_expired(entry, now)
  }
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
  let response = request.timeout(Duration::from_secs(30)).send().await.map_err(|_| anyhow!("{what} request failed"))?;
  if !response.status().is_success() {
    bail!("{what} returned HTTP {}", response.status());
  }
  Ok(response)
}
