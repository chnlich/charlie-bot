//! OpenCode Go's quota account and the shared state its Auto member readings use.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use charliebot_compat::http_client::{self, Policy};
use charliebot_core::config::{BackendOption, PoolBilling};
use charliebot_registry::backend::{MemberReading, MemberReadingFn};
use charliebot_registry::usage::{
  DEFAULT_ACCOUNT_LABEL, PANEL_FETCHED_AT, PANEL_PROVIDER, PANEL_RESETS_AT, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES,
  PANEL_WINDOW_NAME, PANEL_WINDOWS, POLL_ERROR_EVENT, QuotaAccount, WEEKLY_WINDOW_MINUTES, member_reading_from_windows,
};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};
use tokio::task;

use crate::sqlite::open_read_only;

const PROVIDER: &str = "opencode";
const PROVIDER_LABEL: &str = "OpenCode Go";
const USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

/// The state shared by the OpenCode panel account and its Auto member reader.
#[derive(Default)]
pub struct OpenCodeQuotaState {
  current: Mutex<QuotaState>,
}

#[derive(Default)]
struct QuotaState {
  last_error: String,
  reading: Option<Map<String, Value>>,
}

/// The read-only credential and usage reader for OpenCode Go.
pub struct OpenCodeQuotaAccount {
  db: PathBuf,
  state: Arc<OpenCodeQuotaState>,
}

impl OpenCodeQuotaAccount {
  pub fn new(db: PathBuf, state: Arc<OpenCodeQuotaState>) -> Self {
    Self { db, state }
  }

  /// The store is absent until OpenCode first runs under this profile, so no credential exists to read. That is a valid
  /// state, and the store is left absent. The panel shows a short note as the account's last error. The full reason
  /// is logged once per outage: a poll that finds the note again logs nothing. A successful read clears the note, so a
  /// later absence logs again.
  fn credential_store_missing(&self) -> Option<Map<String, Value>> {
    let note = "no credential store";
    let mut state = self.state.current.lock().expect("the OpenCode quota state is not poisoned");
    if state.last_error != note {
      let reason = format!("the OpenCode credential store {} does not exist", self.db.display());
      tracing::error!(provider = PROVIDER, account = DEFAULT_ACCOUNT_LABEL, error = %reason, "{}", POLL_ERROR_EVENT);
    }
    state.last_error = note.to_string();
    None
  }

  async fn fetch_round(&self) -> anyhow::Result<Option<Map<String, Value>>> {
    if !self.db.try_exists().context("checking the OpenCode credential store")? {
      return Ok(self.credential_store_missing());
    }
    let db = self.db.clone();
    let access = task::spawn_blocking(move || read_access_token(&db))
      .await
      .context("the OpenCode credential read task failed")??;
    let client = http_client::client_with(Policy::Reqwest { follow_redirects: true })
      .context("building the OpenCode Go usage HTTP client")?;
    let response = client
      .get(USAGE_URL)
      .timeout(Duration::from_secs(30))
      .bearer_auth(access)
      .send()
      .await
      .map_err(|_| anyhow!("OpenCode Go usage request failed"))?;
    if !response.status().is_success() {
      bail!("OpenCode Go usage returned HTTP {}", response.status());
    }
    let data: Value = response.json().await.map_err(|_| anyhow!("OpenCode Go response was not JSON"))?;
    let entry = parse_usage(&data, UtcDateTime::now())?;
    self.state.install_reading(entry.clone());
    Ok(Some(entry))
  }
}

impl QuotaAccount for OpenCodeQuotaAccount {
  fn provider(&self) -> &str {
    PROVIDER
  }

  fn provider_label(&self) -> &str {
    PROVIDER_LABEL
  }

  fn label(&self) -> &str {
    DEFAULT_ACCOUNT_LABEL
  }

  fn last_error(&self) -> String {
    self.state.current.lock().expect("the OpenCode quota state is not poisoned").last_error.clone()
  }

  fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>> {
    Box::pin(async move {
      let result = self.fetch_round().await;
      if let Err(error) = &result {
        self.state.current.lock().expect("the OpenCode quota state is not poisoned").last_error = format!("{error:#}");
      }
      result
    })
  }
}

impl OpenCodeQuotaState {
  /// The Auto member reader backed only by the last official response.
  pub fn member_reading(state: Arc<Self>) -> MemberReadingFn {
    Arc::new(move |_cfg, option, now| read_member(&state, option, now))
  }

  /// Store a successful usage response and clear the last error, as a fetch round does.
  pub(crate) fn install_reading(&self, entry: Map<String, Value>) {
    let mut current = self.current.lock().expect("the OpenCode quota state is not poisoned");
    current.reading = Some(entry);
    current.last_error.clear();
  }
}

/// Whether the option draws on the OpenCode Go plan: a subscription `opencode-go/` model.
pub(crate) fn draws_on_go_plan(option: &BackendOption) -> bool {
  option.billing == Some(PoolBilling::Subscription) && option.model.starts_with("opencode-go/")
}

/// The windows of the last successful usage response for `option`, with the time it was sampled. `None` for an option
/// off the Go plan and before any reading.
pub(crate) fn plan_windows(
  state: &OpenCodeQuotaState,
  option: &BackendOption,
) -> anyhow::Result<Option<(Vec<Value>, UtcDateTime)>> {
  if !draws_on_go_plan(option) {
    return Ok(None);
  }
  let current = state.current.lock().expect("the OpenCode quota state is not poisoned");
  let Some(entry) = current.reading.as_ref() else { return Ok(None) };
  let sampled = entry
    .get(PANEL_FETCHED_AT)
    .and_then(Value::as_str)
    .map(UtcDateTime::parse)
    .transpose()?
    .expect("a successful OpenCode Go reading carries its sample time");
  let windows =
    entry.get(PANEL_WINDOWS).and_then(Value::as_array).expect("a successful OpenCode Go reading carries its windows");
  Ok(Some((windows.clone(), sampled)))
}

fn read_member(
  state: &OpenCodeQuotaState,
  option: &BackendOption,
  now: UtcDateTime,
) -> anyhow::Result<Option<MemberReading>> {
  let Some((windows, sampled)) = plan_windows(state, option)? else { return Ok(None) };
  member_reading_from_windows(&windows, sampled, now)
}

fn read_access_token(db: &std::path::Path) -> anyhow::Result<String> {
  let connection = open_read_only(db).context("opening the OpenCode credential store read-only")?;
  let value = connection
    .query_row("select value from credential where active", [], |row| row.get::<_, String>(0))
    .optional()
    .context("reading the active OpenCode credential")?
    .ok_or_else(|| anyhow!("the active OpenCode credential is missing"))?;
  let credential: Value = serde_json::from_str(&value).context("parsing the active OpenCode credential")?;
  credential
    .get("access")
    .and_then(Value::as_str)
    .filter(|access| !access.is_empty())
    .map(str::to_string)
    .ok_or_else(|| anyhow!("the active OpenCode credential has no access token"))
}

fn parse_usage(data: &Value, fetched_at: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
  let usage =
    data.get("usage").and_then(Value::as_object).ok_or_else(|| anyhow!("OpenCode Go response has no usage object"))?;
  // The calendar month has no fixed length, so it alone carries a name. The fixed windows are named from their minutes.
  let windows = [("rolling", Some(300)), ("weekly", Some(WEEKLY_WINDOW_MINUTES)), ("monthly", None)];
  let windows = windows
    .into_iter()
    .map(|(key, minutes)| {
      let reading =
        usage.get(key).and_then(Value::as_object).ok_or_else(|| anyhow!("OpenCode usage has no {key} window"))?;
      let utilization = reading
        .get("percent")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("OpenCode {key} utilization is not numeric"))?;
      let resets_at = reading
        .get("resetsAt")
        .and_then(Value::as_str)
        .filter(|reset| !reset.is_empty())
        .map(UtcDateTime::parse)
        .transpose()?;
      let mut window = Map::from_iter([(PANEL_UTILIZATION.to_string(), json!(utilization))]);
      match minutes {
        Some(minutes) => {
          window.insert(PANEL_WINDOW_MINUTES.to_string(), Value::Number(minutes.into()));
        }
        None => {
          window.insert(PANEL_WINDOW_NAME.to_string(), Value::String("1mo".to_string()));
        }
      }
      if let Some(reset) = resets_at {
        window.insert(PANEL_RESETS_AT.to_string(), Value::String(reset.to_str()));
      }
      Ok(Value::Object(window))
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
  Ok(Map::from_iter([
    (PANEL_PROVIDER.to_string(), Value::String(PROVIDER.to_string())),
    (PANEL_FETCHED_AT.to_string(), Value::String(fetched_at.to_str())),
    (PANEL_WINDOWS.to_string(), Value::Array(windows)),
  ]))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn parses_the_official_usage_shape_and_keeps_month_length_unspecified() {
    let fetched_at = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap();
    let entry = parse_usage(
      &json!({"usage": {
        "rolling": {"percent": 0, "resetsAt": "2026-11-07T13:19:00Z", "status": "ok"},
        "weekly": {"percent": 3, "resetsAt": "2026-11-14T08:19:00Z", "status": "ok"},
        "monthly": {"percent": 97, "resetsAt": "2026-12-01T08:19:00Z", "status": "ok"}
      }}),
      fetched_at,
    )
    .unwrap();

    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_WINDOW_MINUTES], 300);
    assert!(entry[PANEL_WINDOWS][0].get(PANEL_WINDOW_NAME).is_none());
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_WINDOW_MINUTES], 10080);
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_UTILIZATION], 3.0);
    assert!(entry[PANEL_WINDOWS][2].get(PANEL_WINDOW_MINUTES).is_none());
    assert_eq!(entry[PANEL_WINDOWS][2][PANEL_WINDOW_NAME], "1mo");
  }

  #[tokio::test]
  async fn a_missing_credential_store_is_reported_once_with_its_reason_and_not_created() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("opencode/data/opencode/opencode.db");
    let account = OpenCodeQuotaAccount::new(db.clone(), Arc::new(OpenCodeQuotaState::default()));
    let events = charliebot_core::test_support::RecordedEvents::default();
    let _capture = charliebot_core::test_support::install_events(Arc::new(events.clone()));
    let reports = |events: &charliebot_core::test_support::RecordedEvents| {
      events.events().iter().filter(|event| event.get("message").is_some_and(|text| text == POLL_ERROR_EVENT)).count()
    };

    for _ in 0..3 {
      assert!(account.fetch().await.unwrap().is_none());
    }

    assert_eq!(reports(&events), 1);
    assert_eq!(account.last_error(), "no credential store");
    let logged = events.events();
    assert!(logged[0]["error"].contains(&format!("{} does not exist", db.display())), "the one report names the path");
    assert!(!root.path().join("opencode").exists(), "the missing store is not created");
    // A successful read clears the reason, so the next absence is a new outage and is reported again.
    account.state.current.lock().unwrap().last_error.clear();
    assert!(account.fetch().await.unwrap().is_none());
    assert_eq!(reports(&events), 2);
  }

  #[test]
  fn a_subscription_on_another_provider_does_not_use_go_quota() {
    let now = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap();
    let state = OpenCodeQuotaState::default();
    state.current.lock().unwrap().reading = Some(
      parse_usage(
        &json!({"usage": {
          "rolling": {"percent": 0}, "weekly": {"percent": 3}, "monthly": {"percent": 97}
        }}),
        now,
      )
      .unwrap(),
    );
    let mut option = BackendOption {
      id: "member".into(),
      label: "Member".into(),
      model: "other/model".into(),
      prompt_overlay: None,
      billing: Some(PoolBilling::Subscription),
      backend_type: "opencode".into(),
      type_fields: Default::default(),
      visible: true,
    };
    assert!(read_member(&state, &option, now).unwrap().is_none());
    option.model = "opencode-go/model".into();
    assert!(read_member(&state, &option, now).unwrap().unwrap().near_exhaustion);
  }
}
