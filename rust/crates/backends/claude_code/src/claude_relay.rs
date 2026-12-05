//! Event decisions and transcript movement for Claude account relays.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::{
  API_ERROR_STATUS, ASSISTANT, IS_ERROR, MESSAGE_CONTENT_POINTER, RATE_LIMIT_EVENT, RATE_LIMIT_INFO,
  RATE_LIMIT_RESETS_AT, RATE_LIMIT_STATUS, RATE_LIMIT_STATUS_ALLOWED_WARNING, RATE_LIMIT_STATUS_REJECTED, RESULT,
  TOOL_RESULT, USER,
};
use charliebot_registry::backend::{
  IMPROVE_TOKEN_MIN_SECONDS, LaunchRefused, LaunchWatch as LaunchWatchTrait, MemberFailure,
};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};
use time::Duration;

use super::claude_accounts::ShortTokenLogin;
use super::{claude_accounts, event_types};

pub const MAX_RELAYS_PER_TURN: usize = 3;
pub const RELAY_MIN_RESET_AHEAD: Duration = charliebot_registry::usage::NEAR_EXHAUSTION_RESET_HORIZON;
pub const CONTINUATION_PROMPT: &str = "The previous process was interrupted right after a tool call completed. Continue from where it stopped; do not redo the steps that are already done.";
pub const RELAY_REJECTED: &str = "rejected";
pub const RELAY_WARNING: &str = "warning";
pub const LOGIN_FAILED: &str = "login_failed";
pub const LOGIN_REASON_AUTH_FAILED: &str = "auth_failed";
pub const LOGIN_REASON_EMPTY_CREDENTIALS: &str = "empty_credentials";
pub const POOL_EXHAUSTED_PHRASE: &str = "Claude account pool has no available account";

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

/// Per-process quota and authentication watch. A keyed round's watch records the readings and the decision.
/// It never arms the warning relay.
/// The round's token lives on its improve host, so no second login can take the round over.
/// A process whose last result reports no error and is followed by no assistant or user event ended cleanly: it is not
/// relayed, whatever its exit code.
pub struct RelayWatch {
  label: String,
  model: Option<String>,
  cfg: Arc<CharlieBotConfig>,
  state: Arc<claude_accounts::ClaudeAccountState>,
  account_pool: Option<String>,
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
  pub fn new(
    label: String,
    model: Option<String>,
    cfg: Arc<CharlieBotConfig>,
    state: Arc<claude_accounts::ClaudeAccountState>,
    account_pool: Option<String>,
    decision: Arc<Mutex<Option<String>>>,
    keyed: bool,
  ) -> Self {
    Self {
      label,
      model,
      cfg,
      state,
      account_pool,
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
        let reading =
          claude_accounts::observe_rate_limit(&self.state, &self.label, info, Some(moment), self.model.as_deref());
        match info.get(RATE_LIMIT_STATUS).and_then(Value::as_str) {
          Some(RATE_LIMIT_STATUS_REJECTED) => {
            self.reason = Some(Decision::Rejected);
            self.armed = false;
          }
          Some(RATE_LIMIT_STATUS_ALLOWED_WARNING)
            if !self.keyed
              && reading.is_some_and(|reading| reading.utilization >= claude_accounts::WARNING_UTILIZATION)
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
        let destination = claude_accounts::unreserved_cool_destination(
          &self.state,
          &self.cfg,
          self.model.as_deref(),
          self.account_pool.as_deref(),
          Some(moment),
        )
        .expect("validated Claude account pools remain readable during a process");
        if destination.as_ref().is_none_or(|account| account.label == self.label) {
          // The reservations leave no login over the line: the run holds here instead of relaying.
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
    && event
      .pointer(MESSAGE_CONTENT_POINTER)
      .and_then(Value::as_array)
      .is_some_and(|blocks| blocks.iter().any(|block| block.get("type").and_then(Value::as_str) == Some(TOOL_RESULT)))
}

fn is_lost_login_event(event: &Value) -> bool {
  if event.get("type").and_then(Value::as_str) != Some(ASSISTANT)
    || event.get("is_api_error_message").and_then(Value::as_bool) != Some(true)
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
  let date = time::OffsetDateTime::from_unix_timestamp(seconds).expect("rate-limit reset timestamp is in range")
    + Duration::nanoseconds(nanos);
  let text = date.format(&time::format_description::well_known::Rfc3339).expect("timestamp formats as RFC3339");
  UtcDateTime::parse(&text).expect("RFC3339 timestamp parses")
}

fn pool_detail(
  state: &claude_accounts::ClaudeAccountState,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  now: Option<UtcDateTime>,
  account_pool: Option<&str>,
) -> anyhow::Result<String> {
  let detail = if let Some(reset) = claude_accounts::earliest_reset(state, cfg, model, now, account_pool)? {
    format!("earliest reset {}", claude_accounts::clock_text(reset))
  } else {
    claude_accounts::unavailable_detail(state, cfg, now, account_pool)?
  };
  let detail = if detail.is_empty() { "no unavailability recorded" } else { &detail };
  Ok(account_pool.map_or_else(|| detail.to_string(), |pool| format!("pool '{pool}'; {detail}")))
}

pub fn pool_exhausted_message(
  state: &claude_accounts::ClaudeAccountState,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  now: Option<UtcDateTime>,
  account_pool: Option<&str>,
) -> anyhow::Result<String> {
  Ok(format!(
    "{POOL_EXHAUSTED_PHRASE} ({}); this run did not complete.",
    pool_detail(state, cfg, model, now, account_pool)?
  ))
}

/// What a short login needs before a keyed round can start on it again. Only a renewal of its token restores its life,
/// and the server knows no renewal time.
fn token_renewal_clause() -> String {
  format!(
    "each short login regains {IMPROVE_TOKEN_MIN_SECONDS} seconds of access-token life only when its token renews, \
     and no renewal time is known"
  )
}

/// The refusal of a keyed round that no login can start on, because access-token life excludes every login of the pool.
/// It names each excluded login with its token's expiry.
pub fn token_short_message(short: &[ShortTokenLogin], now: UtcDateTime) -> String {
  format!(
    "no login of the pool has {IMPROVE_TOKEN_MIN_SECONDS} seconds of access-token life for this round; short: {}; {}.",
    claude_accounts::short_token_clause(short, now),
    token_renewal_clause()
  )
}

/// The refusal of a keyed round that access-token life and a spent quota both hold out. It names each login that
/// access-token life excludes, with its token's expiry, and the quota reset of each other login that a rejection holds
/// out.
pub fn keyed_pool_exhausted_message(
  state: &claude_accounts::ClaudeAccountState,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  now: UtcDateTime,
  account_pool: Option<&str>,
  short: &[ShortTokenLogin],
) -> anyhow::Result<String> {
  let resets = claude_accounts::quota_reset_clause(state, cfg, model, now, account_pool, short)?;
  let resets = if resets.is_empty() { String::new() } else { format!("; quota reset: {resets}") };
  let pool = account_pool.map_or_else(String::new, |pool| format!("pool '{pool}'; "));
  let short_clause = claude_accounts::short_token_clause(short, now);
  Ok(format!(
    "{POOL_EXHAUSTED_PHRASE} ({pool}access-token life short for this round: {short_clause}{resets}; {}); this run did \
     not complete.",
    token_renewal_clause()
  ))
}

pub fn relay_limit_message(
  state: &claude_accounts::ClaudeAccountState,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  cap: usize,
  account_pool: Option<&str>,
) -> anyhow::Result<String> {
  Ok(format!(
    "Claude account relay limit reached ({cap} relays in one run; {}); this run did not complete.",
    pool_detail(state, cfg, model, None, account_pool)?
  ))
}

/// The relay count at which the cap refuses the next relay for `decision`. A quota rejection walks the pool once, so
/// its cap is the pool's login count. The warning and login-failure decisions keep [`MAX_RELAYS_PER_TURN`].
fn relay_cap(cfg: &CharlieBotConfig, decision: &str, account_pool: Option<&str>) -> anyhow::Result<usize> {
  if decision == RELAY_REJECTED {
    Ok(claude_accounts::pool_accounts(cfg, account_pool)?.len())
  } else {
    Ok(MAX_RELAYS_PER_TURN)
  }
}

/// The refusal the relay cap produces, or `None` when the cap does not stop this relay. A warning decision whose
/// pool still holds a login below the 90% line relays past the cap. Every other decision at the cap refuses the
/// launch. A quota decision with no login below the line marks the pool's quota exhausted, with the earliest reset
/// its rejections stated, so the caller records the member out. With a login below the line the refusal is not a
/// quota fact. An authentication failure is not a quota fact and refuses without the mark.
pub fn relay_cap_refusal(
  state: &ClaudeAccountStateRef,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  relays: usize,
  decision: &str,
  account_pool: Option<&str>,
) -> anyhow::Result<Option<LaunchRefused>> {
  let cap = relay_cap(cfg, decision, account_pool)?;
  if relays < cap {
    return Ok(None);
  }
  let has_cool_destination = claude_accounts::cool_destination(state, cfg, model, account_pool, None)?.is_some();
  if decision == RELAY_WARNING && has_cool_destination {
    return Ok(None);
  }
  let exhausted = decision != LOGIN_FAILED && !has_cool_destination;
  Ok(Some(LaunchRefused {
    message: relay_limit_message(state, cfg, model, cap, account_pool)?,
    failure: if exhausted { MemberFailure::Quota } else { MemberFailure::Other },
    resets_at: if exhausted { claude_accounts::earliest_reset(state, cfg, model, None, account_pool)? } else { None },
  }))
}

/// The refusal that ends a keyed round on its relay decision. The round's token reached its improve host once, at launch,
/// so the round cannot move to another login. A spent quota ends it as a quota failure with the pool's earliest reset, so
/// the pool moves the round to its next member. A lost login ends it as a token shortage: the next member is tried
/// without recording any member out.
pub fn keyed_round_refusal(
  state: &ClaudeAccountStateRef,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  account_pool: Option<&str>,
  decision: &str,
) -> anyhow::Result<LaunchRefused> {
  match decision {
    RELAY_REJECTED => Ok(LaunchRefused {
      message: "a keyed round's login rejected a request on quota; its token is forwarded once, so the round ends here"
        .to_string(),
      failure: MemberFailure::Quota,
      resets_at: claude_accounts::earliest_reset(state, cfg, model, None, account_pool)?,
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

pub fn login_required_event(account: &charliebot_core::accounts::ClaudeAccount, reason: &str) -> Value {
  json!({
    "type": event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED,
    "account": account.label,
    "config_dir": account.config_dir,
    "reason": reason
  })
}

pub struct RelayMove {
  pub account: Option<charliebot_core::accounts::ClaudeAccount>,
  pub error: Option<String>,
  pub refused_holder: Option<charliebot_core::accounts::ClaudeAccount>,
  pub pool_exhausted: bool,
  /// The reservation the pick registered on the login it chose, held by the launch that adopts the move.
  pub handle: Option<Arc<claude_accounts::ReservationHandle>>,
}

/// The move of a run that has launched on no login but `current`.
#[allow(clippy::too_many_arguments)]
pub fn relay_move(
  state: &ClaudeAccountStateRef,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  current: &charliebot_core::accounts::ClaudeAccount,
  session_id: Option<&str>,
  now: Option<UtcDateTime>,
  account_pool: Option<&str>,
  run_id: &str,
) -> anyhow::Result<RelayMove> {
  relay_move_excluding(state, cfg, model, current, &HashSet::new(), session_id, now, account_pool, run_id)
}

/// The move of a run off `current` to a login of its pool. `used` holds the logins the run has launched on.
/// The move never picks one of them, `current` included, so each login serves a run at most once.
#[allow(clippy::too_many_arguments)]
pub fn relay_move_excluding(
  state: &ClaudeAccountStateRef,
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  current: &charliebot_core::accounts::ClaudeAccount,
  used: &HashSet<String>,
  session_id: Option<&str>,
  now: Option<UtcDateTime>,
  account_pool: Option<&str>,
  run_id: &str,
) -> anyhow::Result<RelayMove> {
  let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
    return Ok(RelayMove {
      account: None,
      error: Some("Claude account relay impossible: the run produced no session id to resume.".to_string()),
      refused_holder: None,
      pool_exhausted: false,
      handle: None,
    });
  };
  let mut exclude = used.clone();
  exclude.insert(current.label.clone());
  let reservation = claude_accounts::reserve_pick(state, cfg, model, &exclude, None, now, account_pool, run_id)?;
  let Some(pick) = reservation else {
    return Ok(RelayMove {
      account: None,
      error: Some(pool_exhausted_message(state, cfg, model, now, account_pool)?),
      refused_holder: None,
      pool_exhausted: true,
      handle: None,
    });
  };
  let next = pick.account;
  match claude_accounts::move_transcript(session_id, Path::new(&current.config_dir), Path::new(&next.config_dir)) {
    Ok(_) => Ok(RelayMove {
      account: Some(next),
      error: None,
      refused_holder: None,
      pool_exhausted: false,
      handle: Some(pick.handle),
    }),
    Err(error) => {
      let refused = claude_accounts::is_newer_transcript_refusal(&error);
      Ok(RelayMove {
        account: None,
        error: Some(format!("Claude account relay failed: {error}")),
        refused_holder: refused.then_some(next),
        pool_exhausted: false,
        handle: refused.then_some(pick.handle),
      })
    }
  }
}

pub type ClaudeAccountStateRef = Arc<claude_accounts::ClaudeAccountState>;

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::config::CharlieBotConfig;
  use charliebot_registry::Registry;

  use crate::login_dirs;

  use super::*;

  fn config(home: &std::path::Path) -> Arc<CharlieBotConfig> {
    std::fs::write(
      home.join("config.yaml"),
      "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\naccounts:\n  claude: []\n",
    )
    .unwrap();
    let mut registry = Registry::new();
    registry.register_package("backends.claude_code", crate::register).unwrap();
    Arc::new(registry.load_config(home).unwrap())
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
    std::fs::write(login.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
      .unwrap();
    let cfg = pooled_config(home.path(), &[("synthetic", login.as_path())]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let decision = Arc::new(Mutex::new(None));
    let mut watch = RelayWatch::new(
      "synthetic".to_string(),
      Some("claude-fable-5-1".to_string()),
      Arc::new(cfg.clone()),
      Arc::clone(&state),
      Some("alpha".to_string()),
      decision.clone(),
      false,
    );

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
    let account = claude_accounts::account_by_label(&cfg, Some("synthetic")).unwrap().unwrap();
    assert!(claude_accounts::healthy(&state, &account, None));
  }

  #[test]
  fn watch_relays_a_rejection_after_process_exit() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(home.path());
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let decision = Arc::new(Mutex::new(None));
    let mut watch = RelayWatch::new(
      "synthetic".to_string(),
      Some("claude-fable-5-1".to_string()),
      cfg,
      state,
      None,
      decision.clone(),
      false,
    );
    assert!(!watch.observe(&json!({
      "type":"rate_limit_event", "rate_limit_info":{"status":"rejected"}
    })));
    assert!(watch.wants_next(1, ""));
    assert_eq!(decision.lock().unwrap().as_deref(), Some(RELAY_REJECTED));
  }

  fn pooled_config(home: &std::path::Path, accounts: &[(&str, &std::path::Path)]) -> CharlieBotConfig {
    let mut rows = String::new();
    let mut labels = Vec::new();
    for (label, directory) in accounts {
      rows.push_str(&format!("    - label: {label}\n      config_dir: '{}'\n", directory.display()));
      labels.push(*label);
    }
    std::fs::write(
      home.join("config.yaml"),
      format!(
        "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n      account_pool: alpha\naccounts:\n  claude:\n{rows}  claude_pools:\n    alpha: [{}]\n",
        labels.join(", ")
      ),
    )
    .unwrap();
    let mut registry = Registry::new();
    registry.register_package("backends.claude_code", crate::register).unwrap();
    registry.load_config(home).unwrap()
  }

  #[test]
  fn the_relay_cap_refusal_marks_a_quota_decision_exhausted_but_not_an_auth_failure() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let write_login = |label: &str| -> (String, std::path::PathBuf) {
      let dir = root.path().join(label);
      std::fs::create_dir_all(&dir).unwrap();
      std::fs::write(dir.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
        .unwrap();
      (label.to_string(), dir)
    };
    let spent = write_login("spent");
    let fresh = write_login("fresh");
    let accounts = [(spent.0.as_str(), spent.1.as_path()), (fresh.0.as_str(), fresh.1.as_path())];
    let cfg = pooled_config(&home, &accounts);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let reset = UtcDateTime::parse("2030-01-01T00:00:00Z").unwrap().into_inner().unix_timestamp() as f64;
    let rejected = json!({
      "unifiedWindows": {"five_hour": {"utilization": 1.0}},
      "status": "rejected",
      "resetsAt": reset,
    });
    let below_line = json!({"unifiedWindows":{"five_hour":{"utilization":0.20}}});
    claude_accounts::observe_rate_limit(&state, "spent", &rejected, Some(now), None);
    claude_accounts::observe_rate_limit(&state, "fresh", &below_line, Some(now), None);

    // The cap does not stop a relay while a login below the line can take over. A rejection's cap is the pool's login
    // count, which this pool of two logins sets at two.
    let pool_logins = claude_accounts::pool_accounts(&cfg, None).unwrap().len();
    assert_eq!(pool_logins, 2);
    assert!(
      relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), MAX_RELAYS_PER_TURN, RELAY_WARNING, None)
        .unwrap()
        .is_none()
    );
    assert!(
      relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), pool_logins - 1, RELAY_REJECTED, None)
        .unwrap()
        .is_none()
    );

    // A rejected relay at the pool's login count still refuses, but a login below the line is in the pool, so it is no
    // quota fact.
    let refused_below_line =
      relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), pool_logins, RELAY_REJECTED, None)
        .unwrap()
        .expect("the cap refuses a rejected relay");
    assert_eq!(refused_below_line.failure, MemberFailure::Other);
    assert_eq!(refused_below_line.resets_at, None);

    // With every login at or above the line, a quota decision refuses with the mark and the stated reset.
    claude_accounts::observe_rate_limit(&state, "fresh", &rejected, Some(now), None);
    let refusal = relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), MAX_RELAYS_PER_TURN, RELAY_WARNING, None)
      .unwrap()
      .expect("the cap refuses with no login below the line");
    assert_eq!(refusal.failure, MemberFailure::Quota);
    assert_eq!(refusal.resets_at.map(|value| value.to_str()).as_deref(), Some("2030-01-01T00:00:00Z"));

    let auth_failure =
      relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), MAX_RELAYS_PER_TURN, LOGIN_FAILED, None)
        .unwrap()
        .expect("the cap refuses an auth failure too");
    assert_eq!(auth_failure.failure, MemberFailure::Other);
    assert_eq!(auth_failure.resets_at, None);
  }

  #[test]
  fn relay_move_lands_under_the_line_before_the_tie_rule_applies() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let main = root.path().join("main");
    let ext_1 = root.path().join("ext-1");
    let ext_2 = root.path().join("ext-2");
    for directory in [&main, &ext_1, &ext_2] {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(directory.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
        .unwrap();
    }
    std::fs::create_dir_all(main.join("projects/work")).unwrap();
    std::fs::write(main.join("projects/work/uuid-1.jsonl"), "synthetic transcript\n").unwrap();
    let cfg = pooled_config(&home, &[("main", &main), ("ext-1", &ext_1), ("ext-2", &ext_2)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let older = UtcDateTime::parse("2025-01-01T11:00:00Z").unwrap();
    let window = |utilization: f64| json!({"unifiedWindows":{"five_hour":{"utilization":utilization}}});
    claude_accounts::observe_rate_limit(&state, "ext-1", &window(0.89), Some(now), None);
    claude_accounts::observe_rate_limit(&state, "ext-2", &window(0.905), Some(older), None);
    let current = claude_accounts::account_by_label(&cfg, Some("main")).unwrap().unwrap();

    let movement =
      relay_move(&state, &cfg, Some("claude-fable-5-1"), &current, Some("uuid-1"), Some(now), None, "run-1").unwrap();

    assert_eq!(movement.account.map(|account| account.label), Some("ext-1".to_string()));
  }

  /// A login the run already launched on stays out of the move, though it still has headroom. `b` reads 93%, so its 7%
  /// is the only headroom left, and the run warned on it earlier. Without that history the move takes `b`.
  #[test]
  fn relay_move_excluding_never_picks_a_login_the_run_used() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let a = root.path().join("a");
    let b = root.path().join("b");
    let c = root.path().join("c");
    for directory in [&a, &b, &c] {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(directory.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
        .unwrap();
    }
    std::fs::create_dir_all(a.join("projects/work")).unwrap();
    std::fs::write(a.join("projects/work/uuid-1.jsonl"), "synthetic transcript\n").unwrap();
    let cfg = pooled_config(&home, &[("a", &a), ("b", &b), ("c", &c)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let window = |utilization: f64| json!({"unifiedWindows":{"five_hour":{"utilization":utilization}}});
    let rejected =
      json!({"unifiedWindows":{"five_hour":{"utilization":1.0}},"status":"rejected","resetsAt":4102462800.0});
    claude_accounts::observe_rate_limit(&state, "b", &window(0.93), Some(now), None);
    claude_accounts::observe_rate_limit(&state, "c", &rejected, Some(now), None);
    let current = claude_accounts::account_by_label(&cfg, Some("a")).unwrap().unwrap();
    let used = HashSet::from(["a".to_string(), "b".to_string()]);

    let free =
      relay_move(&state, &cfg, Some("claude-fable-5-1"), &current, Some("uuid-1"), Some(now), None, "run-1").unwrap();
    assert_eq!(free.account.map(|account| account.label), Some("b".to_string()));

    let movement = relay_move_excluding(
      &state,
      &cfg,
      Some("claude-fable-5-1"),
      &current,
      &used,
      Some("uuid-1"),
      Some(now),
      None,
      "run-1",
    )
    .unwrap();
    assert!(movement.account.is_none(), "the run already used b, so no login is left");
    assert!(movement.pool_exhausted);
  }

  /// The warning relay holds while the reservations leave no login over the line, and stops at the next tool result
  /// once reservations free one.
  #[test]
  fn the_warning_relay_holds_while_no_login_has_unreserved_headroom_over_the_line() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let spent = root.path().join("spent");
    let fresh = root.path().join("fresh");
    for directory in [&spent, &fresh] {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(directory.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
        .unwrap();
    }
    let cfg = pooled_config(&home, &[("spent", &spent), ("fresh", &fresh)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    // "fresh" just reset: five-hour 0%. Nineteen runs hold all but 0.05 of its five-hour headroom.
    let mut handles = (0..19)
      .map(|index| claude_accounts::reserve_on(&state, &format!("run-{index}"), "fresh", "reattach", Some(now)))
      .collect::<Vec<_>>();
    let decision = Arc::new(Mutex::new(None));
    let mut watch = RelayWatch::new(
      "spent".to_string(),
      Some("claude-fable-5-1".to_string()),
      Arc::new(cfg),
      Arc::clone(&state),
      Some("alpha".to_string()),
      decision,
      false,
    );
    watch.now = Some(now);
    let warning = json!({
      "type":"rate_limit_event",
      "rate_limit_info":{"status":"allowed_warning","resetsAt":4102462800.0,
        "unifiedWindows":{"five_hour":{"utilization":0.92}}}
    });
    assert!(!watch.observe(&warning));
    assert!(!watch.observe(&tool_result_event()), "no login has unreserved headroom over the line");
    assert!(!watch.wants_next(0, ""), "the run holds instead of relaying");

    handles.pop();
    handles.pop();
    assert!(watch.observe(&tool_result_event()), "the relay stops at the next tool result once two holds end");
    assert!(watch.wants_next(0, ""));
  }

  fn tool_result_event() -> Value {
    json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}})
  }

  /// A relay overflows onto a login whose raw headroom is entirely reserved rather than reporting the pool exhausted.
  #[test]
  fn a_relay_overflows_onto_a_fully_reserved_login_rather_than_refusing() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let spent = root.path().join("spent");
    let fresh = root.path().join("fresh");
    for directory in [&spent, &fresh] {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(directory.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
        .unwrap();
    }
    std::fs::create_dir_all(spent.join("projects/work")).unwrap();
    std::fs::write(spent.join("projects/work/uuid-1.jsonl"), "synthetic transcript\n").unwrap();
    let cfg = pooled_config(&home, &[("spent", &spent), ("fresh", &fresh)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    // "spent" is rejected. "fresh" has 0.40 raw headroom on its weekly reading, and nine runs reserve all of it.
    let rejected = json!({
      "type":"rate_limit_event",
      "rate_limit_info":{"status":"rejected","resetsAt":4102462800.0,
        "unifiedWindows":{"five_hour":{"utilization":1.0}}}
    });
    claude_accounts::observe_rate_limit(&state, "spent", &rejected["rate_limit_info"], Some(now), None);
    claude_accounts::observe_usage_panel(
      &state,
      "fresh",
      &json!({
        "fetched_at":"2025-01-01T11:59:00Z",
        "windows":[{"utilization":60.0,"window_minutes":charliebot_registry::usage::WEEKLY_WINDOW_MINUTES,"resets_at":"2025-01-08T12:00:00Z"}]
      }),
    );
    for index in 0..9 {
      claude_accounts::reserve_on(&state, &format!("run-{index}"), "fresh", "reattach", Some(now));
    }
    let current = claude_accounts::account_by_label(&cfg, Some("spent")).unwrap().unwrap();

    let movement =
      relay_move(&state, &cfg, Some("claude-fable-5-1"), &current, Some("uuid-1"), Some(now), None, "run-1").unwrap();

    assert_eq!(movement.account.as_ref().map(|account| account.label.as_str()), Some("fresh"));
    assert!(!movement.pool_exhausted, "the overflow is not a quota fact");
    assert!(movement.handle.is_some(), "the relay's pick holds a reservation");
  }

  /// The relay cap judges raw headroom.
  /// A login over the line whose headroom is all reserved still relays past the cap.
  /// A rejected decision there is not a quota fact.
  #[test]
  fn the_relay_cap_judges_raw_headroom_not_reservations() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let spent = root.path().join("spent");
    let fresh = root.path().join("fresh");
    for directory in [&spent, &fresh] {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(directory.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
        .unwrap();
    }
    let cfg = pooled_config(&home, &[("spent", &spent), ("fresh", &fresh)]);
    let state = Arc::new(claude_accounts::ClaudeAccountState::new());
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let rejected = json!({
      "unifiedWindows": {"five_hour": {"utilization": 1.0}},
      "status": "rejected",
      "resetsAt": 4102462800.0,
    });
    claude_accounts::observe_rate_limit(&state, "spent", &rejected, Some(now), None);
    claude_accounts::observe_usage_panel(
      &state,
      "fresh",
      &json!({
        "fetched_at":"2025-01-01T11:59:00Z",
        "windows":[{"utilization":50.0,"window_minutes":charliebot_registry::usage::WEEKLY_WINDOW_MINUTES,"resets_at":"2025-01-08T12:00:00Z"}]
      }),
    );
    for index in 0..10 {
      claude_accounts::reserve_on(&state, &format!("run-{index}"), "fresh", "reattach", Some(now));
    }

    assert!(
      relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), MAX_RELAYS_PER_TURN, RELAY_WARNING, None)
        .unwrap()
        .is_none(),
      "raw headroom over the line relays past the cap"
    );
    let refused = relay_cap_refusal(&state, &cfg, Some("claude-fable-5-1"), MAX_RELAYS_PER_TURN, RELAY_REJECTED, None)
      .unwrap()
      .expect("the cap refuses a rejected relay");
    assert_eq!(refused.failure, MemberFailure::Other, "the reserved login is still raw headroom, not a quota fact");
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

  fn watch_for(home: &std::path::Path, keyed: bool) -> (RelayWatch, Arc<Mutex<Option<String>>>) {
    let decision = Arc::new(Mutex::new(None));
    let watch = RelayWatch::new(
      "synthetic".to_string(),
      Some("claude-fable-5-1".to_string()),
      config(home),
      Arc::new(claude_accounts::ClaudeAccountState::new()),
      None,
      decision.clone(),
      keyed,
    );
    (watch, decision)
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
      assert!(!watch.wants_next(exit_code, ""), "exit {exit_code} after a clean result is not relayed");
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
    assert!(!watch.observe(&json!({"type":"assistant","message":{"content":[{"type":"text","text":"more"}]}})));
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
