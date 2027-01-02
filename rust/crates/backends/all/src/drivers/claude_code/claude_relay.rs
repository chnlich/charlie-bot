//! Event decisions for Claude account relays: the per-process watch that reads each rate-limit and authentication
//! event, and the refusals a relay or a keyed round ends with.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_scoring::Tier;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::accounts::{CONFIG_DIR_FIELD, ClaudeAccount};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{
  API_ERROR_STATUS, ASSISTANT, IS_API_ERROR_MESSAGE, IS_ERROR, MESSAGE_CONTENT_POINTER,
  RATE_LIMIT_EVENT, RATE_LIMIT_INFO, RATE_LIMIT_RESETS_AT, RATE_LIMIT_STATUS,
  RATE_LIMIT_STATUS_ALLOWED_WARNING, RATE_LIMIT_STATUS_REJECTED, RESULT, TOOL_RESULT, USER,
};
use charliebot_services::backend::{
  IMPROVE_TOKEN_MIN_SECONDS, LaunchRefused, LaunchWatch as LaunchWatchTrait, MemberFailure,
};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use tokio::sync::RwLock;

use super::claude_accounts::{ClaudeAccountState, ShortTokenLogin};
use super::claude_pool;
use super::{claude_accounts, event_types};

pub const MAX_RELAYS_PER_TURN: usize = 3;
pub const RELAY_MIN_RESET_AHEAD: Duration =
  charliebot_services::usage::NEAR_EXHAUSTION_RESET_HORIZON;
pub const CONTINUATION_PROMPT: &str = "The previous process was interrupted right after a tool call completed. Continue from where it stopped; do not redo the steps that are already done.";
pub const RELAY_REJECTED: &str = "rejected";
pub const RELAY_WARNING: &str = "warning";
pub const LOGIN_FAILED: &str = "login_failed";
pub const LOGIN_REASON_AUTH_FAILED: &str = "auth_failed";
pub const LOGIN_REASON_EMPTY_CREDENTIALS: &str = "empty_credentials";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
  Rejected,
  Warning,
  LoginFailed,
}

impl Decision {
  fn as_str(self) -> &'static str {
    match self {
      Self::Rejected => RELAY_REJECTED,
      Self::Warning => RELAY_WARNING,
      Self::LoginFailed => LOGIN_FAILED,
    }
  }
}

/// Per-process quota and authentication watch. A keyed round's watch records the readings, the rejections and the
/// decision. It never arms the warning relay: the round's token lives on its improve host, so no second login can take
/// the round over. A process whose last result reports no error and is followed by no assistant or user event ended
/// cleanly: it is not relayed, whatever its exit code.
pub struct RelayWatch {
  label: String,
  option: BackendOption,
  cfg: Arc<CharlieBotConfig>,
  pool: Arc<BackendPool>,
  state: Arc<ClaudeAccountState>,
  used: HashSet<String>,
  now: Option<UtcDateTime>,
  reason: Option<Decision>,
  armed: bool,
  auth_failed: bool,
  clean_end: bool,
  held_logged: bool,
  decision: Arc<Mutex<Option<String>>>,
  keyed: bool,
}

impl RelayWatch {
  #[allow(clippy::too_many_arguments)]
  pub fn new(
    label: String,
    option: BackendOption,
    cfg: Arc<CharlieBotConfig>,
    pool: Arc<BackendPool>,
    state: Arc<ClaudeAccountState>,
    decision: Arc<Mutex<Option<String>>>,
    used: HashSet<String>,
    keyed: bool,
  ) -> Self {
    Self {
      label,
      option,
      cfg,
      pool,
      state,
      used,
      now: None,
      reason: None,
      armed: false,
      auth_failed: false,
      clean_end: false,
      held_logged: false,
      decision,
      keyed,
    }
  }

  /// The relay decision for a process that exited with `exit_code`. A clean end has no decision, whatever the exit code:
  /// the run's work is done, and nothing is left to move.
  fn decision(&self, exit_code: i32) -> Option<Decision> {
    if self.clean_end {
      None
    } else if exit_code != 0 && self.auth_failed {
      Some(Decision::LoginFailed)
    } else {
      self.reason
    }
  }
}

impl LaunchWatchTrait for RelayWatch {
  fn spawn_lock(&self) -> Option<Arc<RwLock<()>>> {
    Some(self.state.renewal_locks.of(&self.label))
  }

  fn observe(&mut self, event: &Value) -> bool {
    let event_type = event.get("type").and_then(Value::as_str);
    if matches!(event_type, Some(ASSISTANT | USER)) {
      self.clean_end = false;
    }
    match event_type {
      Some(RESULT) => {
        self.clean_end = event.get(IS_ERROR).and_then(Value::as_bool) == Some(false);
        false
      }
      Some(RATE_LIMIT_EVENT) => {
        let Some(info) = event.get(RATE_LIMIT_INFO).filter(|value| value.is_object()) else {
          return false;
        };
        let moment = claude_accounts::now_or(self.now);
        let model = Some(self.option.model.as_str());
        let reading =
          claude_accounts::observe_rate_limit(&self.state, &self.label, info, Some(moment));
        if let Some(rejection) = claude_accounts::rejection_of(info, model) {
          claude_pool::record_rejection(
            &self.pool,
            &self.cfg,
            &self.option,
            &self.label,
            &rejection,
            "rate limit rejected",
            moment,
          )
          .expect("the quota ledger records a login's rejection");
          self.state.changed.notify_one();
        }
        match info.get(RATE_LIMIT_STATUS).and_then(Value::as_str) {
          Some(RATE_LIMIT_STATUS_REJECTED) => {
            self.reason = Some(Decision::Rejected);
            self.armed = false;
          }
          Some(RATE_LIMIT_STATUS_ALLOWED_WARNING)
            if !self.keyed
              && reading.is_some_and(|reading| {
                reading.utilization >= claude_accounts::WARNING_UTILIZATION
              })
              && reset_far_enough(info, moment) =>
          {
            self.armed = true;
          }
          _ => {}
        }
        false
      }
      Some(ASSISTANT) if is_lost_login_event(event) => {
        self.auth_failed = true;
        false
      }
      _ if self.armed && self.reason.is_none() && is_tool_result_event(event) => {
        let moment = claude_accounts::now_or(self.now);
        // A warning relay's destination is a login a usage reading has measured, below the line.
        let destination = claude_pool::relay_destination_tier(
          &self.pool,
          &self.cfg,
          &self.option,
          &self.used,
          moment,
          true,
        )
        .expect("validated Claude logins remain readable during a process");
        if destination != Some(Tier::Healthy) {
          // No measured login is below the line after the reservations: the run holds here instead of relaying.
          if !self.held_logged {
            self.held_logged = true;
            tracing::warn!(
              target: AGENTS_LOG_TARGET,
              account = %self.label,
              outcome = "relay_held",
              "claude_login_reserved"
            );
          }
          return false;
        }
        self.reason = Some(Decision::Warning);
        true
      }
      _ => false,
    }
  }

  fn wants_next(&self, exit_code: i32, _stderr: &str) -> bool {
    let decision = self.decision(exit_code).map(Decision::as_str).map(str::to_string);
    *self.decision.lock().expect("Claude relay decision is not poisoned") = decision.clone();
    decision.is_some()
  }

  fn decided_relay(&self) -> bool {
    self.reason.is_some() || self.auth_failed
  }
}

fn is_tool_result_event(event: &Value) -> bool {
  event.get("type").and_then(Value::as_str) == Some(USER)
    && event.pointer(MESSAGE_CONTENT_POINTER).and_then(Value::as_array).is_some_and(|blocks| {
      blocks.iter().any(|block| block.get("type").and_then(Value::as_str) == Some(TOOL_RESULT))
    })
}

fn is_lost_login_event(event: &Value) -> bool {
  if event.get("type").and_then(Value::as_str) != Some(ASSISTANT)
    || event.get(IS_API_ERROR_MESSAGE).and_then(Value::as_bool) != Some(true)
    || event.get("error").and_then(Value::as_str) != Some("authentication_failed")
  {
    return false;
  }
  match event.get(API_ERROR_STATUS) {
    None | Some(Value::Null) => true,
    Some(Value::Number(status)) => status.as_u64() == Some(401),
    Some(_) => false,
  }
}

fn reset_far_enough(info: &Value, now: UtcDateTime) -> bool {
  let Some(seconds) = info.get(RATE_LIMIT_RESETS_AT).and_then(Value::as_f64) else {
    return true;
  };
  let reset = timestamp(seconds);
  reset.into_inner() - now.into_inner() > RELAY_MIN_RESET_AHEAD
}

fn timestamp(value: f64) -> UtcDateTime {
  let seconds = value.floor() as i64;
  let nanos = ((value - seconds as f64) * 1_000_000_000.0) as i64;
  let date = OffsetDateTime::from_unix_timestamp(seconds)
    .expect("rate-limit reset timestamp is in range")
    + Duration::nanoseconds(nanos);
  let text = date.format(&Rfc3339).expect("timestamp formats as RFC3339");
  UtcDateTime::parse(&text).expect("RFC3339 timestamp parses")
}

/// What a short login means for this round. Each short login's token is renewed before a keyed placement, so a login
/// listed here either has no usable expiry or failed its renewal; the server log names the cause.
fn token_renewal_clause() -> String {
  "each short login was renewed before this round, and a login listed here has no usable expiry or failed its \
   renewal (the server log names the cause)"
    .to_string()
}

/// What a short login held by a live keyed round means: the renewal left it out, so it stays short
/// for this round. Empty when no short login is held.
fn held_clause(held: &[String]) -> String {
  if held.is_empty() {
    return String::new();
  }
  format!("; left out of renewal because a live keyed round uses them: {}", held.join(", "))
}

/// The refusal of a keyed round that no login can start on, because access-token life excludes
/// every login of the pool. It names each excluded login with its token's expiry, and each excluded
/// login that a live keyed round uses.
pub fn token_short_message(short: &[ShortTokenLogin], held: &[String], now: UtcDateTime) -> String {
  format!(
    "no login of the pool has {IMPROVE_TOKEN_MIN_SECONDS} seconds of access-token life for this round; short: {}; {}{}.",
    claude_accounts::short_token_clause(short, now),
    token_renewal_clause(),
    held_clause(held)
  )
}

/// The refusal of a keyed round that access-token life and a spent quota both hold out. It names
/// each login that access-token life excludes, with its token's expiry, each excluded login that a
/// live keyed round uses, and the selection's own exhaustion.
pub fn keyed_pool_exhausted_message(
  exhaustion: &str,
  short: &[ShortTokenLogin],
  held: &[String],
  now: UtcDateTime,
) -> String {
  format!(
    "{exhaustion}; access-token life short for this round: {}; {}{}.",
    claude_accounts::short_token_clause(short, now),
    token_renewal_clause(),
    held_clause(held)
  )
}

/// The message a relay that the cap stops ends with.
pub fn relay_limit_message(cap: usize, exhaustion: &str) -> String {
  format!(
    "Claude account relay limit reached ({cap} relays in one run; {exhaustion}); this run did not complete."
  )
}

/// The relay count at which the cap refuses the next relay for `decision`. A quota rejection walks the logins once, so
/// its cap is the login count. The warning and login-failure decisions keep [`MAX_RELAYS_PER_TURN`].
fn relay_cap(cfg: &CharlieBotConfig, decision: &str) -> anyhow::Result<usize> {
  if decision == RELAY_REJECTED {
    Ok(claude_accounts::pool(cfg)?.len())
  } else {
    Ok(MAX_RELAYS_PER_TURN)
  }
}

/// The refusal the relay cap produces, or `None` when the cap does not stop this relay. A warning whose turn still has
/// an unused, measured login strictly below the warning line relays past the cap: each such relay takes a login the turn
/// has not used, so the relays stay bounded by the pool. Every other decision at the cap refuses the launch. A rejection
/// with no unused login of any tier marks the option's quota exhausted. A warning or an authentication failure does not.
pub fn relay_cap_refusal(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  relays: usize,
  decision: &str,
  used: &HashSet<String>,
  now: UtcDateTime,
) -> anyhow::Result<Option<LaunchRefused>> {
  let cap = relay_cap(cfg, decision)?;
  if relays < cap {
    return Ok(None);
  }
  let warning = decision == RELAY_WARNING;
  let destination = claude_pool::raw_relay_destination_tier(pool, cfg, option, used, now, warning)?;
  if warning && destination == Some(Tier::Healthy) {
    return Ok(None);
  }
  let exhausted = decision == RELAY_REJECTED && destination.is_none();
  let selector = pool.selector(cfg);
  // The run already has `option`: these reads are of its logins.
  let logins = SelectionContext::new(now).admitting_manager_turns_only(true);
  let detail = selector.exhausted_message(&option.id, &logins)?;
  Ok(Some(LaunchRefused {
    message: relay_limit_message(cap, &detail),
    failure: if exhausted { MemberFailure::Quota } else { MemberFailure::Other },
    resets_at: if exhausted { selector.cooling_until(&option.id, &logins)? } else { None },
  }))
}

/// The refusal that ends a keyed round on its relay decision. The round's token reached its improve host once, at launch,
/// so the round cannot move to another login. A spent quota ends it as a quota failure with the option's earliest reset,
/// so the pool moves the round to its next member. A lost login ends it as a token shortage: the next member is tried
/// without recording any member out.
pub fn keyed_round_refusal(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  label: &str,
  decision: &str,
  now: UtcDateTime,
) -> anyhow::Result<LaunchRefused> {
  match decision {
    RELAY_REJECTED => Ok(LaunchRefused {
      message: "a keyed round's login rejected a request on quota; its token is forwarded once, so the round ends here"
        .to_string(),
      failure: MemberFailure::Quota,
      resets_at: claude_pool::login_recovery(pool, cfg, option, label, now)?,
    }),
    LOGIN_FAILED => Ok(LaunchRefused {
      message: "a keyed round's login was refused; its token is forwarded once, so the round ends here".to_string(),
      failure: MemberFailure::TokenShort,
      resets_at: None,
    }),
    other => anyhow::bail!("a keyed round has no launch for the relay decision {other}"),
  }
}

/// The refusal of a run that a lost login ends: its message names the login's account and `reason=auth_failed`, so the
/// run record says why the run ended. Any other decision passes the refusal through unchanged.
pub fn lost_login_refusal(decision: &str, account: &str, refusal: LaunchRefused) -> LaunchRefused {
  if decision != LOGIN_FAILED {
    return refusal;
  }
  LaunchRefused {
    message: format!("account={account} reason={LOGIN_REASON_AUTH_FAILED}: {}", refusal.message),
    ..refusal
  }
}

pub fn login_required_event(account: &ClaudeAccount, reason: &str) -> Value {
  json!({
    "type": event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED,
    "account": account.label,
    (CONFIG_DIR_FIELD): account.config_dir,
    "reason": reason
  })
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;

  use charliebot_core::config::BackendOption;
  use charliebot_services::account_usage::ALL_MODELS;

  use crate::drivers::claude_code::login_dirs;
  use crate::drivers::claude_code::login_windows::account_bucket;
  use crate::drivers::claude_code::test_support::PoolFixture;

  use super::*;

  /// The owners of a Claude home whose logins are `accounts`, over the `fable` option.
  fn owners(home: &Path, accounts: &[(&str, &Path)]) -> PoolFixture {
    crate::drivers::claude_code::test_support::pool_fixture(
      home,
      &crate::drivers::claude_code::test_support::claude_config(accounts),
    )
    .unwrap()
  }

  /// The option of the fixture's first backend option.
  fn option_of(fixture: &PoolFixture) -> BackendOption {
    fixture.cfg.backends.options[0].clone()
  }

  /// A relay watch of the `fable` login `synthetic`, over the fixture's pool and observation state.
  fn watch(fixture: &PoolFixture, keyed: bool, decision: Arc<Mutex<Option<String>>>) -> RelayWatch {
    RelayWatch::new(
      "synthetic".to_string(),
      option_of(fixture),
      Arc::clone(&fixture.cfg),
      Arc::clone(&fixture.pool),
      Arc::clone(&fixture.state),
      decision,
      HashSet::new(),
      keyed,
    )
  }
  #[test]
  fn login_loss_requires_structured_api_error_fields_and_a_missing_or_401_status() {
    let cloudflare_403 = json!({
      "type":"assistant",
      "message":{"model":"<synthetic>","content":[{"type":"text","text":"Failed to authenticate. API Error: 403 Attention Required! | Cloudflare"}]},
      "error":"authentication_failed",
      "is_api_error_message":true,
      "api_error_status":403,
      "api_error_origin":"first_party"
    });
    assert!(!is_lost_login_event(&cloudflare_403));

    let mut unauthorized = cloudflare_403.clone();
    unauthorized["api_error_status"] = json!(401);
    assert!(is_lost_login_event(&unauthorized));

    let renewal_failure = json!({
      "type":"assistant",
      "message":{"model":"<synthetic>","content":[{"type":"text","text":"Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again, or use `claude setup-token` and set CLAUDE_CODE_OAUTH_TOKEN for unattended jobs"}]},
      "error":"authentication_failed",
      "is_api_error_message":true
    });
    assert!(is_lost_login_event(&renewal_failure));

    for status in [403, 429, 500, 503] {
      let mut api_error = cloudflare_403.clone();
      api_error["api_error_status"] = json!(status);
      assert!(!is_lost_login_event(&api_error), "HTTP {status} is an ordinary API error");
    }

    let model_authored_text = json!({
      "type":"assistant",
      "message":{"model":"claude-fable-5-1","content":[{"type":"text","text":"Failed to authenticate"}]}
    });
    assert!(!is_lost_login_event(&model_authored_text));
  }

  #[test]
  fn a_403_api_error_exit_keeps_the_account_healthy_and_does_not_relay() {
    let home = tempfile::tempdir().unwrap();
    let login = home.path().join("login");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(
      login.join(login_dirs::CREDENTIALS_FILE),
      r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
    )
    .unwrap();
    let fixture = owners(home.path(), &[("synthetic", login.as_path())]);
    let decision = Arc::new(Mutex::new(None));
    let mut watch = watch(&fixture, false, decision.clone());

    assert!(!watch.observe(&json!({
      "type":"assistant",
      "message":{"model":"<synthetic>","content":[{"type":"text","text":"Failed to authenticate. API Error: 403 Attention Required! | Cloudflare"}]},
      "error":"authentication_failed",
      "is_api_error_message":true,
      "api_error_status":403,
      "api_error_origin":"first_party"
    })));
    assert!(!watch.wants_next(1, ""));
    assert_eq!(decision.lock().unwrap().as_deref(), None);
    assert!(
      fixture
        .pool
        .ledger()
        .active(&account_bucket("synthetic", ALL_MODELS), UtcDateTime::now())
        .unwrap()
        .is_none(),
      "a refused request holds no login out"
    );
  }

  fn result_event(is_error: bool) -> Value {
    json!({"type":"result","subtype":"success","is_error":is_error,"result":"done"})
  }

  fn rejected_event() -> Value {
    json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}})
  }

  fn lost_login_event() -> Value {
    json!({
      "type":"assistant",
      "message":{"content":[{"type":"text","text":"Failed to authenticate"}]},
      "error":"authentication_failed",
      "is_api_error_message":true,
      "api_error_status":401,
    })
  }

  fn watch_for(home: &Path, keyed: bool) -> (RelayWatch, Arc<Mutex<Option<String>>>) {
    let fixture = owners(home, &[]);
    let decision = Arc::new(Mutex::new(None));
    (watch(&fixture, keyed, Arc::clone(&decision)), decision)
  }

  /// A rejected process that ends with a clean result is not relayed, at exit 0 or at exit 1: the exit code does not
  /// decide a clean end.
  #[test]
  fn a_rejection_followed_by_a_clean_result_is_not_relayed_at_any_exit_code() {
    let home = tempfile::tempdir().unwrap();
    for exit_code in [0, 1] {
      let (mut watch, decision) = watch_for(home.path(), false);
      assert!(!watch.observe(&rejected_event()));
      assert!(!watch.observe(&result_event(false)));
      assert!(
        !watch.wants_next(exit_code, ""),
        "exit {exit_code} after a clean result is not relayed"
      );
      assert_eq!(decision.lock().unwrap().as_deref(), None);
    }
  }

  #[test]
  fn a_rejection_followed_by_an_errored_result_is_relayed() {
    let home = tempfile::tempdir().unwrap();
    let (mut watch, decision) = watch_for(home.path(), false);
    assert!(!watch.observe(&rejected_event()));
    assert!(!watch.observe(&result_event(true)));
    assert!(watch.wants_next(0, ""));
    assert_eq!(decision.lock().unwrap().as_deref(), Some(RELAY_REJECTED));
  }

  #[test]
  fn a_rejection_after_a_clean_result_and_an_assistant_turn_is_relayed() {
    let home = tempfile::tempdir().unwrap();
    let (mut watch, _decision) = watch_for(home.path(), false);
    assert!(!watch.observe(&result_event(false)));
    assert!(
      !watch.observe(
        &json!({"type":"assistant","message":{"content":[{"type":"text","text":"more"}]}})
      )
    );
    assert!(!watch.observe(&rejected_event()));
    assert!(watch.wants_next(1, ""));
  }

  #[test]
  fn a_rejection_after_a_clean_result_with_no_assistant_or_user_event_is_not_relayed() {
    let home = tempfile::tempdir().unwrap();
    let (mut watch, _decision) = watch_for(home.path(), false);
    assert!(!watch.observe(&result_event(false)));
    assert!(!watch.observe(&rejected_event()));
    assert!(!watch.wants_next(0, ""));
  }

  #[test]
  fn a_warning_that_armed_before_a_clean_result_is_not_relayed() {
    let home = tempfile::tempdir().unwrap();
    let (mut watch, _decision) = watch_for(home.path(), false);
    watch.now = Some(UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap());
    let warning = json!({
      "type":"rate_limit_event",
      "rate_limit_info":{"status":"allowed_warning","resetsAt":4102462800.0,
        "unifiedWindows":{"five_hour":{"utilization":0.92}}}
    });
    assert!(!watch.observe(&warning));
    assert!(!watch.observe(&result_event(false)));
    assert!(!watch.wants_next(0, ""));
  }

  /// A keyed round's clean end is not relayed either: the keyed rule ends a rejected round, a clean round is not rejected.
  #[test]
  fn a_keyed_round_with_a_rejection_and_a_clean_result_is_not_relayed() {
    let home = tempfile::tempdir().unwrap();
    let (mut watch, decision) = watch_for(home.path(), true);
    assert!(!watch.observe(&rejected_event()));
    assert!(!watch.observe(&result_event(false)));
    assert!(!watch.wants_next(1, ""));
    assert_eq!(decision.lock().unwrap().as_deref(), None);
  }

  /// A clean end outranks a lost login on a keyed round too: the round finished, so no login-failed decision moves it.
  #[test]
  fn a_keyed_round_with_a_lost_login_and_a_clean_result_is_not_decided() {
    let home = tempfile::tempdir().unwrap();
    let (mut watch, decision) = watch_for(home.path(), true);
    assert!(!watch.observe(&lost_login_event()));
    assert!(!watch.observe(&result_event(false)));
    assert!(!watch.wants_next(1, ""));
    assert_eq!(decision.lock().unwrap().as_deref(), None);
  }
}
