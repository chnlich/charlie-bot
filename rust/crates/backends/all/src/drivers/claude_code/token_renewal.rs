//! Renews a Claude login's access token through the Claude CLI.
//!
//! The CLI owns the login's credentials file, its refresh request and the lock that serializes writes to that file. So a
//! renewal asks the CLI to refresh. The CLI refreshes an expired access token when a request needs one, so a renewal
//! runs one minimal print-mode request. A `claude auth status` run on one login left its expired token unchanged, so a
//! renewal does not use it. A renewal first records the access token as expired, under the CLI's lock, runs that
//! request with the login's config directory, and reads the file back under the lock. When no renewed token is
//! published, the file returns to the bytes it held before the renewal, unless another writer rotated the refresh token
//! meanwhile. A login whose credentials state a refresh-token end that is past is refused before any of this: no request
//! runs for it, and the file is not written.
//!
//! The CLI's lock is the directory `.oauth_refresh.lock` beside the credentials file, created with `mkdir`, and its owner
//! record `.oauth_refresh.lock.owner` beside it; `cli_lock` takes and reclaims it. The renewal holds that lock only for
//! its own two writes. It never holds the lock while the CLI runs, because the CLI takes the same lock to refresh.
//!
//! A keyed placement renews the short logins that no live keyed round uses. A renewal publishes a
//! new access token and revokes the former one, so a login whose token a live keyed round holds is
//! left alone until that round ends. The login of a round's review is not in that set, so a
//! renewal can revoke the review token that a round holds; the round's launcher sends it the new
//! one (`dev/improve/review-login.sh`).
//!
//! While a keyed placement renews a login, it holds that login's lock in [`RenewalLocks`](super::renewal_locks::RenewalLocks). A start
//! that chose the login waits for the lock before it launches its process.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::fsutil;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::utc_datetime::UtcDateTime;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::OwnedMutexGuard;

use super::claude_accounts::{self, LESS_THAN_ROUND_MINIMUM, token_expiry};
use super::cli_lock::{CliLock, Take};
use super::cli_reason;
use super::login_dirs::{self, CREDENTIALS_FILE};
use super::renewal_locks::RenewalLocks;
use super::time_stamps::to_utc_datetime;

/// The program that renews a login: the `claude` on the server's PATH, the binary the login's sessions run.
pub const CLI_PROGRAM: &str = "claude";
/// The print-mode request that makes the CLI refresh an expired token. It asks for one word with no tools, one turn and
/// a budget of five cents, and it keeps no session. Its reply is discarded.
const CLI_ARGS: &[&str] = &[
  "-p",
  "Reply with the word ok.",
  "--model",
  "haiku",
  "--max-turns",
  "1",
  "--tools",
  "",
  "--no-session-persistence",
  "--max-budget-usd",
  "0.05",
];
/// The longest one renewal request may run before the renewal kills it.
const CLI_RUN_LIMIT: Duration = Duration::from_secs(60);
const CLI_POLL: Duration = Duration::from_millis(50);
/// How far before the renewal the access token is recorded as expired, so the CLI sees it as expired.
const MARKED_EXPIRED_SECS: i64 = 3600;

const LOCK_HELD_AFTER: &str = "the Claude CLI's refresh lock was held after the renewal; the credentials stay as the renewal left them";
const NO_TOKEN_PUBLISHED: &str = "the claude request published no renewed token";

/// The outcome of one renewal of a login.
pub enum Renewal {
  /// The CLI published a renewed access token, and the credentials file holds it.
  Renewed(String),
  /// No renewed token was published. The text is the cause, which the log records.
  Refused(String),
}

/// The program that renews a login. Production runs [`CLI_PROGRAM`]; a test names a stub.
pub struct CliRenewal {
  program: OsString,
}

impl Default for CliRenewal {
  fn default() -> Self {
    Self::with_program(CLI_PROGRAM)
  }
}

impl CliRenewal {
  pub fn with_program(program: impl Into<OsString>) -> Self {
    Self { program: program.into() }
  }

  /// Renews the login whose credentials file is `credentials`. Every failure is a `Refused` with its cause; the file is
  /// left holding the access token it held before, or the token the CLI published.
  pub fn renew(&self, credentials: &Path, now: UtcDateTime) -> Renewal {
    match self.try_renew(credentials, now) {
      Ok(renewal) => renewal,
      Err(error) => Renewal::Refused(format!("{error:#}")),
    }
  }

  fn try_renew(&self, credentials: &Path, now: UtcDateTime) -> anyhow::Result<Renewal> {
    let lock = match CliLock::take(credentials)? {
      Take::Taken(lock) => lock,
      Take::Refused(cause) => return Ok(Renewal::Refused(cause)),
    };
    // Read under the lock, so a refresh the CLI made earlier is kept, not written back over.
    let original =
      fs::read(credentials).with_context(|| format!("reading {}", credentials.display()))?;
    let data: Value = serde_json::from_slice(&original)
      .with_context(|| format!("parsing {}", credentials.display()))?;
    let Some(refresh_token) = refresh_token_of(&data).map(str::to_string) else {
      return Ok(Renewal::Refused("the credentials hold no refresh token".to_string()));
    };
    // A login whose stated end is past has no period left to renew in, so the CLI is not run and the file is not written.
    if let Some(end) = stated_login_end(&data).filter(|end| end.into_inner() <= now.into_inner()) {
      return Ok(Renewal::Refused(format!(
        "the login's period ended at {end}, so no renewal request was made"
      )));
    }
    mark_expired(credentials, &data, now)?;
    drop(lock);
    // A run that cannot start is a refused renewal too, so the file below is restored on that path as well.
    let cause = match self.run_cli(credentials) {
      Ok(None) => NO_TOKEN_PUBLISHED.to_string(),
      Ok(Some(cause)) => cause,
      Err(error) => format!("{error:#}"),
    };
    settle(credentials, &original, &refresh_token, now, &cause)
  }

  /// Runs the print-mode request for the login. `None` when it exits 0; otherwise the cause. The request can exit
  /// non-zero and still publish a token, so the caller reads the file rather than this status. A failure's cause is the
  /// CLI's last output line, redacted by `cli_reason`.
  fn run_cli(&self, credentials: &Path) -> anyhow::Result<Option<String>> {
    let config_dir = credentials.parent().context("the credentials path has no directory")?;
    // One anonymous file takes both streams, so a chatty run cannot block on a full pipe.
    let mut output = tempfile::tempfile().context("creating the claude output file")?;
    let mut child = Command::new(&self.program)
      .args(CLI_ARGS)
      .env(login_dirs::CLAUDE_CONFIG_DIR_ENV, config_dir)
      .current_dir(std::env::temp_dir())
      .stdin(Stdio::null())
      .stdout(Stdio::from(output.try_clone().context("sharing the claude output file")?))
      .stderr(Stdio::from(output.try_clone().context("sharing the claude output file")?))
      .spawn()
      .with_context(|| format!("starting {}", self.program.to_string_lossy()))?;
    let started = Instant::now();
    loop {
      if let Some(status) = child.try_wait().context("waiting for the claude request")? {
        if status.success() {
          return Ok(None);
        }
        let printed = read_output(&mut output)?;
        let reason = cli_reason::reason_from(&printed)
          .unwrap_or_else(|| format!("the claude request ended with {status}"));
        return Ok(Some(reason));
      }
      if started.elapsed() >= CLI_RUN_LIMIT {
        child.kill().context("stopping the claude request")?;
        child.wait().context("reaping the claude request")?;
        return Ok(Some(format!(
          "the claude request did not finish within {} seconds",
          CLI_RUN_LIMIT.as_secs()
        )));
      }
      std::thread::sleep(CLI_POLL);
    }
  }
}

/// The claude output that the run wrote, read from its start. Bounded, so a run that prints a lot cannot exhaust memory.
fn read_output(output: &mut File) -> anyhow::Result<String> {
  const OUTPUT_LIMIT: u64 = 64 * 1024;
  output.seek(SeekFrom::Start(0)).context("rewinding the claude output")?;
  let mut bytes = Vec::new();
  output
    .by_ref()
    .take(OUTPUT_LIMIT)
    .read_to_end(&mut bytes)
    .context("reading the claude output")?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn refresh_token_of(data: &Value) -> Option<&str> {
  data
    .pointer("/claudeAiOauth/refreshToken")
    .and_then(Value::as_str)
    .filter(|token| !token.is_empty())
}

/// The end of the login that `data` states in `refreshTokenExpiresAt`, the Unix-millisecond time when the refresh token
/// stops working. `None` when the file states no usable end.
fn stated_login_end(data: &Value) -> Option<UtcDateTime> {
  let end_ms = data.pointer("/claudeAiOauth/refreshTokenExpiresAt")?.as_i64()?;
  let seconds = OffsetDateTime::from_unix_timestamp(end_ms / 1000).ok()?;
  Some(to_utc_datetime(seconds))
}

/// The access token of `data`, when the file holds one that outlives `now`.
fn published_access_token(data: &Value, now: UtcDateTime) -> Option<String> {
  let oauth = data.get("claudeAiOauth")?;
  let access =
    oauth.get("accessToken").and_then(Value::as_str).filter(|token| !token.is_empty())?;
  let expires_at = token_expiry(oauth).ok()?;
  (expires_at.into_inner() > now.into_inner()).then(|| access.to_string())
}

/// Records the access token as expired, so the CLI refreshes it. Every other key is kept. The caller holds the lock.
fn mark_expired(credentials: &Path, data: &Value, now: UtcDateTime) -> anyhow::Result<()> {
  let mut marked = data.clone();
  let oauth = marked
    .get_mut("claudeAiOauth")
    .and_then(Value::as_object_mut)
    .with_context(|| format!("{} holds no claudeAiOauth object", credentials.display()))?;
  let expired_ms = (now.into_inner().unix_timestamp() - MARKED_EXPIRED_SECS) * 1000;
  oauth.insert("expiresAt".to_string(), json!(expired_ms));
  write_json(credentials, &marked)
}

fn write_json(path: &Path, value: &Value) -> anyhow::Result<()> {
  let text = serde_json::to_string_pretty(value).context("serializing the credentials")?;
  // The token never sits at its final path readable by anyone but the owner.
  fsutil::atomic_write_mode(path, text.as_bytes(), 0o600)
    .with_context(|| format!("writing {}", path.display()))
}

fn read_json(path: &Path) -> anyhow::Result<Value> {
  let text = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
  serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Decides the renewal once the CLI has run. A published token is the renewal. Otherwise the original bytes return,
/// unless the refresh token changed under another writer, which leaves the file as it is.
fn settle(
  credentials: &Path,
  original: &[u8],
  refresh_token: &str,
  now: UtcDateTime,
  cause: &str,
) -> anyhow::Result<Renewal> {
  let Take::Taken(_lock) = CliLock::take(credentials)? else {
    let data = read_json(credentials)?;
    return Ok(match published_access_token(&data, now) {
      Some(access) => Renewal::Renewed(access),
      None => Renewal::Refused(LOCK_HELD_AFTER.to_string()),
    });
  };
  let data = read_json(credentials)?;
  if let Some(access) = published_access_token(&data, now) {
    return Ok(Renewal::Renewed(access));
  }
  let rotated = refresh_token_of(&data).is_some_and(|token| token != refresh_token);
  if rotated {
    return Ok(Renewal::Refused(
      "the refresh token changed during the renewal, and the credentials hold no token that outlives now".to_string(),
    ));
  }
  fsutil::atomic_write_mode(credentials, original, 0o600)
    .with_context(|| format!("restoring {}", credentials.display()))?;
  Ok(Renewal::Refused(format!("{cause}; the credentials were restored")))
}

/// Renews each login of the pool whose access token lives less than the round minimum, except the
/// logins in `in_use`, and returns each renewal's outcome. A failed renewal is logged with its
/// cause, and the login stays short for that placement.
pub fn renew_short_logins(
  cfg: &CharlieBotConfig,
  now: UtcDateTime,
  renewal: &CliRenewal,
  locks: &RenewalLocks,
  in_use: &BTreeSet<String>,
) -> anyhow::Result<Vec<(String, Renewal)>> {
  let mut outcomes = Vec::new();
  for short in claude_accounts::short_token_logins(cfg, Some(now))? {
    if short.reason != LESS_THAN_ROUND_MINIMUM {
      continue;
    }
    if in_use.contains(&short.label) {
      tracing::info!(
        target: AGENTS_LOG_TARGET,
        account = %short.label,
        "claude_login_renewal_held_by_live_round"
      );
      continue;
    }
    let account = claude_accounts::account_by_label(cfg, Some(short.label.as_str()))?
      .with_context(|| format!("login {:?} is not in accounts.claude", short.label))?;
    let lock = locks.of(&short.label);
    let renewing = lock.blocking_write();
    let outcome = renewal.renew(&Path::new(&account.config_dir).join(CREDENTIALS_FILE), now);
    drop(renewing);
    match &outcome {
      Renewal::Renewed(_) => {
        tracing::info!(target: AGENTS_LOG_TARGET, account = %short.label, "claude_login_renewed")
      }
      Renewal::Refused(cause) => tracing::warn!(
        target: AGENTS_LOG_TARGET,
        account = %short.label,
        cause = %cause,
        "claude_login_renewal_failed"
      ),
    }
    outcomes.push((short.label, outcome));
  }
  Ok(outcomes)
}

/// Renews the short logins before a keyed placement reads their token life, leaving out the logins
/// that a live keyed round uses (`in_use`). The renewals run on a blocking thread, which holds the
/// caller's keyed-placement guard until they end, also when the caller is dropped, and then returns
/// it.
pub async fn renew_for_keyed_placement(
  renewal: Arc<CliRenewal>,
  locks: Arc<RenewalLocks>,
  cfg: Arc<CharlieBotConfig>,
  in_use: BTreeSet<String>,
  now: UtcDateTime,
  keyed_placement: OwnedMutexGuard<()>,
) -> anyhow::Result<OwnedMutexGuard<()>> {
  tokio::task::spawn_blocking(move || {
    renew_short_logins(&cfg, now, &renewal, &locks, &in_use).map(|_| keyed_placement)
  })
  .await
  .context("the token renewal task failed")?
}

#[cfg(test)]
#[path = "token_renewal_tests.rs"]
mod tests;
