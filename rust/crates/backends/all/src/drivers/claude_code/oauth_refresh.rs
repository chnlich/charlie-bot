//! The Claude OAuth token refresh that every login's usage read shares.
//!
//! A refresh rotates the login's refresh token, and the Claude CLI and the quota reads of that login share one credentials
//! file. So a refresh holds an exclusive `flock` on the lock file beside that file, taken on a blocking thread, and a caller
//! that waited re-reads the file before it refreshes. The refresh endpoint is shared by every login: a 429 from it records
//! one backoff in the quota ledger under `endpoint:claude:oauth_refresh`, and every login's refresh checks that bucket before
//! it calls the endpoint.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_agents::quota_ledger::{CooldownReason, QuotaLedger};
use charliebot_core::fsutil;
use charliebot_core::fsutil::ExclusiveLock;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::oauth::{
  ACCESS_TOKEN_FIELD, CLIENT_ID_FIELD, EXPIRES_IN_FIELD, GRANT_TYPE_FIELD, REFRESH_TOKEN_FIELD, REFRESH_TOKEN_GRANT,
};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use reqwest::header::{RETRY_AFTER, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const PROVIDER: &str = "claude";
const ENDPOINT: &str = "oauth_refresh";
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
/// The lock file beside the credentials file. Every refresh of that login takes its `flock`.
const REFRESH_LOCK_FILE: &str = ".credentials.json.refresh.lock";
/// The reason a refresh that the endpoint answered with 429 records. A stale reading shows it.
const REFUSED_429: &str = "refresh 429";
/// The backoff of the first 429 that states no `Retry-After`. Each 429 of the same streak doubles it, up to the cap.
const FIRST_BACKOFF: Duration = Duration::from_secs(60);
const BACKOFF_CAP: Duration = Duration::from_secs(30 * 60);

/// The ledger bucket that holds the refresh endpoint's backoff.
fn backoff_bucket() -> QuotaBucketKey {
  QuotaBucketKey::Endpoint { provider: PROVIDER.to_string(), endpoint: ENDPOINT.to_string() }
}

/// The consecutive 429s that the refresh endpoint has answered since its last successful refresh. It lives in the process,
/// not in the ledger: the ledger drops an expired backoff row on its next write, and the streak must outlive that row.
#[derive(Default)]
pub(super) struct RefreshStreak(Mutex<u32>);

impl RefreshStreak {
  /// Count one more 429 and return the length of the streak it ends.
  fn record_429(&self) -> u32 {
    let mut count = self.0.lock().expect("the refresh streak lock is never poisoned");
    *count = count.saturating_add(1);
    *count
  }

  fn reset(&self) {
    *self.0.lock().expect("the refresh streak lock is never poisoned") = 0;
  }
}

/// The exclusive lock that serializes one login's refreshes: `flock` on the lock file beside `credentials`, taken on a
/// blocking thread so that no Tokio worker waits on it.
pub(super) async fn lock(credentials: &Path) -> anyhow::Result<ExclusiveLock> {
  let lock_path = credentials.with_file_name(REFRESH_LOCK_FILE);
  tokio::task::spawn_blocking(move || fsutil::lock_exclusive(&lock_path))
    .await
    .context("the refresh lock task failed")?
    .with_context(|| format!("locking the refresh of {}", credentials.display()))
}

/// The outcome of one refresh.
#[derive(Debug, PartialEq)]
pub(super) enum Renewal {
  /// The endpoint renewed the access token, and the credentials file now holds it.
  Renewed(String),
  /// The endpoint did not renew the token. The reason is the short text that a stale reading shows.
  Refused(String),
}

/// Renew the access token of the login whose credentials file is `credentials`, with its `refresh_token`. The caller
/// holds the login's refresh lock. An active backoff of the endpoint answers without a request.
#[allow(clippy::too_many_arguments)]
pub(super) async fn renew(
  client: &Client,
  token_url: &str,
  ledger: &QuotaLedger,
  streak: &RefreshStreak,
  credentials: &Path,
  refresh_token: &str,
  user_agent: &str,
  now: UtcDateTime,
) -> anyhow::Result<Renewal> {
  if let Some(backoff) = ledger.active(&backoff_bucket(), now)? {
    return Ok(Renewal::Refused(backoff.detail));
  }
  let response = match client
    .post(token_url)
    .json(&json!({
      (GRANT_TYPE_FIELD): REFRESH_TOKEN_GRANT,
      (REFRESH_TOKEN_FIELD): refresh_token,
      (CLIENT_ID_FIELD): CLIENT_ID
    }))
    .header(USER_AGENT, user_agent)
    .timeout(REFRESH_TIMEOUT)
    .send()
    .await
  {
    Ok(response) => response,
    Err(error) => {
      tracing::error!(
        target: AGENTS_LOG_TARGET,
        path = %credentials.display(),
        error = %error,
        "ext_usage_token_refresh_failed"
      );
      return Ok(Renewal::Refused("refresh failed".to_string()));
    }
  };
  let status = response.status();
  if status == StatusCode::TOO_MANY_REQUESTS {
    let header = response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok());
    let streak_length = streak.record_429();
    let wait = retry_after(header, now.into_inner()).unwrap_or_else(|| fallback_backoff(streak_length));
    let until =
      UtcDateTime::from(now.into_inner() + time::Duration::try_from(wait).context("the backoff is in range")?);
    ledger.record(backoff_bucket(), CooldownReason::QuotaError, REFUSED_429, Some(until), now)?;
    tracing::warn!(target: AGENTS_LOG_TARGET, backoff_seconds = wait.as_secs(), "ext_usage_token_refresh_rate_limited");
    return Ok(Renewal::Refused(REFUSED_429.to_string()));
  }
  if status.is_client_error() || status.is_server_error() {
    let body = response.text().await.context("reading the token refusal")?;
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      path = %credentials.display(),
      status_code = status.as_u16(),
      body = %body.chars().take(200).collect::<String>(),
      "ext_usage_token_refresh_failed"
    );
    return Ok(Renewal::Refused(format!("refresh {}", status.as_u16())));
  }
  let token: Value = response.json().await.context("the token response is not JSON")?;
  let token = token.as_object().context("the token response is not a JSON object")?;
  let access_token = token
    .get(ACCESS_TOKEN_FIELD)
    .and_then(Value::as_str)
    .context("the token response names no access_token")?
    .to_string();
  let refresh_value = match token.get(REFRESH_TOKEN_FIELD) {
    Some(value) => value.clone(),
    None => json!(refresh_token),
  };
  let expires_at = expires_at_ms(token);
  if expires_at.is_none() {
    tracing::warn!(target: AGENTS_LOG_TARGET, path = %credentials.display(), "ext_usage_renewal_without_expiry");
  }
  let path = credentials.to_path_buf();
  let written = access_token.clone();
  tokio::task::spawn_blocking(move || write_renewed_credentials(&path, &written, refresh_value, expires_at))
    .await
    .context("the credentials write task failed")??;
  streak.reset();
  tracing::info!(target: AGENTS_LOG_TARGET, path = %credentials.display(), "ext_usage_token_refreshed");
  Ok(Renewal::Renewed(access_token))
}

/// The wait a `Retry-After` header names: delta-seconds, or an HTTP date in its RFC 2822 form, which a date already past
/// makes zero. `None` when the header is absent or names neither form.
pub(super) fn retry_after(value: Option<&str>, now: OffsetDateTime) -> Option<Duration> {
  let value = value?.trim();
  if let Ok(seconds) = value.parse::<u64>() {
    return Some(Duration::from_secs(seconds));
  }
  let moment = OffsetDateTime::parse(value, &Rfc2822).ok()?;
  Some(Duration::try_from(moment - now).unwrap_or_default())
}

/// The backoff of a 429 that states no `Retry-After` and ends a streak of `streak_length` consecutive 429s. The first waits
/// [`FIRST_BACKOFF`], each later one doubles it, and the wait stops at [`BACKOFF_CAP`].
fn fallback_backoff(streak_length: u32) -> Duration {
  let doublings = 2u32.saturating_pow(streak_length.saturating_sub(1));
  FIRST_BACKOFF.saturating_mul(doublings).min(BACKOFF_CAP)
}

/// The renewed token's expiry as the millisecond stamp the CLI's file uses. An absolute `expires_at` may be in seconds.
/// Otherwise `expires_in` is relative to now. Nothing reads the stamp back.
fn expires_at_ms(token: &Map<String, Value>) -> Option<i64> {
  if let Some(absolute) = token.get("expires_at").and_then(Value::as_f64) {
    return Some(if absolute > 1e11 { absolute as i64 } else { (absolute * 1000.0) as i64 });
  }
  let now = OffsetDateTime::now_utc().unix_timestamp() as f64;
  token.get(EXPIRES_IN_FIELD).and_then(Value::as_f64).map(|relative| ((now + relative) * 1000.0) as i64)
}

/// Replaces the renewed tokens in a credentials file. The file is read again and its other keys are kept in place. The
/// new file replaces the old in one step.
fn write_renewed_credentials(
  path: &Path,
  access_token: &str,
  refresh_token: Value,
  expires_at: Option<i64>,
) -> anyhow::Result<()> {
  let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
  let mut data: Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
  let Some(oauth) = data.get_mut("claudeAiOauth").and_then(Value::as_object_mut) else {
    bail!("{} holds no claudeAiOauth object", path.display());
  };
  oauth.insert("accessToken".to_string(), json!(access_token));
  oauth.insert("refreshToken".to_string(), refresh_token);
  if let Some(expires_at) = expires_at {
    oauth.insert("expiresAt".to_string(), json!(expires_at));
  }
  let text = serde_json::to_string_pretty(&data).context("serializing the renewed credentials")?;
  // The token never sits at its final path readable by anyone but the owner.
  fsutil::atomic_write_mode(path, text.as_bytes(), 0o600).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::PermissionsExt;

  use super::*;

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  /// A server that answers the next request with `status`, the `Retry-After` header line unless `retry_after` is empty,
  /// and `body`. It returns the URL.
  fn one_shot_server(status: u16, retry_after: &str, body: &str) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let retry_line = if retry_after.is_empty() { String::new() } else { format!("Retry-After: {retry_after}\r\n") };
    let body = body.to_string();
    std::thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      let mut reader = BufReader::new(stream.try_clone().unwrap());
      let mut length = 0;
      loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim_end().is_empty() {
          break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
          length = value.trim().parse().unwrap();
        }
      }
      reader.read_exact(&mut vec![0; length]).unwrap();
      let response = format!(
        "HTTP/1.1 {status} scripted\r\n{retry_line}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      stream.write_all(response.as_bytes()).unwrap();
    });
    url
  }

  async fn renew_against(
    url: &str,
    ledger: &QuotaLedger,
    streak: &RefreshStreak,
    credentials: &Path,
    now: UtcDateTime,
  ) -> Renewal {
    let client = charliebot_compat::http_client::client(&charliebot_compat::http_client::Settings::default()).unwrap();
    renew(&client, url, ledger, streak, credentials, "ref", "claude-code/test", now).await.unwrap()
  }

  #[tokio::test]
  async fn a_429_records_its_retry_after_seconds_on_the_endpoint_bucket_and_then_skips_the_call() {
    let root = tempfile::tempdir().unwrap();
    let credentials = root.path().join(".credentials.json");
    let ledger = QuotaLedger::open(root.path());
    let now = at("2026-12-04T10:00:00Z");

    let streak = RefreshStreak::default();

    let renewal = renew_against(&one_shot_server(429, "120", ""), &ledger, &streak, &credentials, now).await;

    assert_eq!(renewal, Renewal::Refused(REFUSED_429.to_string()));
    let held = ledger.stored(&backoff_bucket()).unwrap().unwrap();
    assert_eq!(held.out_until.into_inner() - now.into_inner(), time::Duration::seconds(120));
    // The backoff holds at the endpoint, so the next refresh answers without a request.
    let unreachable = "http://127.0.0.1:9/token";
    let held_renewal = renew_against(unreachable, &ledger, &streak, &credentials, now).await;
    assert_eq!(held_renewal, Renewal::Refused(REFUSED_429.to_string()));
  }

  #[tokio::test]
  async fn a_429_with_an_rfc_2822_retry_after_waits_until_that_date() {
    let root = tempfile::tempdir().unwrap();
    let credentials = root.path().join(".credentials.json");
    let ledger = QuotaLedger::open(root.path());
    let now = at("2026-12-04T10:00:00Z");
    let date = (now.into_inner() + time::Duration::minutes(5)).format(&Rfc2822).unwrap();

    renew_against(&one_shot_server(429, &date, ""), &ledger, &RefreshStreak::default(), &credentials, now).await;

    let held = ledger.stored(&backoff_bucket()).unwrap().unwrap();
    assert_eq!(held.out_until.into_inner() - now.into_inner(), time::Duration::minutes(5));
  }

  #[tokio::test]
  async fn the_refresh_lock_admits_one_holder_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    let credentials = root.path().join(".credentials.json");
    let first = lock(&credentials).await.unwrap();
    let waiter = {
      let credentials = credentials.clone();
      tokio::spawn(async move { lock(&credentials).await.unwrap() })
    };

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiter.is_finished(), "a second refresh waits for the first to release the lock");

    drop(first);
    drop(waiter.await.unwrap());
  }

  #[test]
  fn renewed_credentials_publish_privately_in_one_step() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".credentials.json");
    std::fs::write(&path, r#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"r","expiresAt":1},"kept":true}"#)
      .unwrap();

    write_renewed_credentials(&path, "new-access", Value::String("new-refresh".to_string()), Some(42)).unwrap();

    let published: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(published["claudeAiOauth"]["accessToken"], "new-access");
    assert_eq!(published["claudeAiOauth"]["refreshToken"], "new-refresh");
    assert_eq!(published["claudeAiOauth"]["expiresAt"], 42);
    assert_eq!(published["kept"], true);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    // No staged sibling survives the swap.
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
  }

  #[test]
  fn a_renewed_expiry_reads_absolute_seconds_milliseconds_or_a_relative_span() {
    let seconds: Map<String, Value> = serde_json::from_str(r#"{"expires_at": 1700000000}"#).unwrap();
    assert_eq!(expires_at_ms(&seconds), Some(1_700_000_000_000));
    let millis: Map<String, Value> = serde_json::from_str(r#"{"expires_at": 1700000000000}"#).unwrap();
    assert_eq!(expires_at_ms(&millis), Some(1_700_000_000_000));
    let flag: Map<String, Value> = serde_json::from_str(r#"{"expires_at": true}"#).unwrap();
    assert_eq!(expires_at_ms(&flag), None);
    let relative: Map<String, Value> = serde_json::from_str(r#"{"expires_in": 3600}"#).unwrap();
    let stamp = expires_at_ms(&relative).unwrap() as f64;
    let expected = (OffsetDateTime::now_utc().unix_timestamp() as f64 + 3600.0) * 1000.0;
    assert!((stamp - expected).abs() < 60_000.0);
  }

  #[test]
  fn retry_after_reads_delta_seconds_and_an_rfc_2822_date() {
    let now = OffsetDateTime::parse("2026-12-04T10:00:00Z", &time::format_description::well_known::Rfc3339).unwrap();
    assert_eq!(retry_after(Some("120"), now), Some(Duration::from_secs(120)));
    assert_eq!(retry_after(Some(" 60 "), now), Some(Duration::from_secs(60)));
    assert_eq!(retry_after(Some("Fri, 04 Dec 2026 10:30:00 GMT"), now), Some(Duration::from_secs(1800)));
    assert_eq!(
      retry_after(Some("Fri, 04 Dec 2026 09:00:00 GMT"), now),
      Some(Duration::ZERO),
      "a past date waits nothing"
    );
    assert_eq!(retry_after(Some("soon"), now), None, "a value of neither form is absent");
    assert_eq!(retry_after(None, now), None);
  }

  #[tokio::test]
  async fn consecutive_429s_without_retry_after_escalate_past_expired_rows_and_reset_on_success() {
    let root = tempfile::tempdir().unwrap();
    let credentials = root.path().join(".credentials.json");
    let ledger = QuotaLedger::open(root.path());
    let streak = RefreshStreak::default();
    let mut now = at("2026-12-04T10:00:00Z");
    let mut waits = Vec::new();
    for _ in 0..7 {
      let renewal = renew_against(&one_shot_server(429, "", ""), &ledger, &streak, &credentials, now).await;
      assert_eq!(renewal, Renewal::Refused(REFUSED_429.to_string()));
      let held = ledger.stored(&backoff_bucket()).unwrap().unwrap();
      waits.push((held.out_until.into_inner() - now.into_inner()).whole_seconds());
      now = held.out_until;
      // An unrelated write at the expiry prunes the expired endpoint row, as a write of any bucket does.
      let other = QuotaBucketKey::Option { option_id: "payg".to_string() };
      let other_until = UtcDateTime::from(now.into_inner() + time::Duration::hours(1));
      ledger.record(other, CooldownReason::QuotaError, "other", Some(other_until), now).unwrap();
      assert!(ledger.stored(&backoff_bucket()).unwrap().is_none(), "the expired row is pruned");
    }
    assert_eq!(waits, [60, 120, 240, 480, 960, 1800, 1800], "the wait doubles and stops at the cap");

    std::fs::write(&credentials, r#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"r"}}"#).unwrap();
    let success = one_shot_server(200, "", r#"{"access_token": "fresh", "expires_in": 3600}"#);
    assert_eq!(
      renew_against(&success, &ledger, &streak, &credentials, now).await,
      Renewal::Renewed("fresh".to_string())
    );

    renew_against(&one_shot_server(429, "", ""), &ledger, &streak, &credentials, now).await;
    let restarted = ledger.stored(&backoff_bucket()).unwrap().unwrap();
    assert_eq!(restarted.out_until.into_inner() - now.into_inner(), time::Duration::seconds(60), "a success resets");
  }

  #[test]
  fn the_fallback_backoff_doubles_per_429_of_a_streak_and_stops_at_the_cap() {
    let waits: Vec<u64> = (1..=8).map(|streak| fallback_backoff(streak).as_secs()).collect();
    assert_eq!(waits, [60, 120, 240, 480, 960, 1800, 1800, 1800]);
    assert_eq!(fallback_backoff(u32::MAX), BACKOFF_CAP);
  }
}
