//! Usage sources: where each backend's token usage is logged. A backend package registers one source and attributes
//! its backend types to it. A source declares the operations it defines in [`UsageOps`], and the usage package calls
//! only those that the source defines.

use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::{USAGE_CACHE_CREATION, USAGE_EPHEMERAL_1H_INPUT_TOKENS};
use charliebot_core::text_repr::{is_truthy, value_str};
use charliebot_core::timefmt;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use tokio::sync::Notify;

/// Keys of the quota panel payload and of one window in it (`usage_sources.PANEL_*`). The producers, the usage page
/// and the browser share them.
pub const PANEL_WINDOWS: &str = "windows";
pub const PANEL_FETCHED_AT: &str = "fetched_at";
pub const PANEL_PROVIDER: &str = "provider";
pub const PANEL_PROVIDER_LABEL: &str = "provider_label";
/// The plan an account is on, as the provider's event names it. A row shows this string verbatim.
pub const PANEL_PLAN_TYPE: &str = "plan_type";
pub const PANEL_WINDOW_MINUTES: &str = "window_minutes";
pub const PANEL_UTILIZATION: &str = "utilization";
pub const PANEL_RESETS_AT: &str = "resets_at";
pub const PANEL_SCOPE_LABEL: &str = "scope_label";
pub const PANEL_EXPIRED: &str = "expired";
pub const PANEL_WINDOW_NAME: &str = "window_name";
pub const PANEL_STATUS_ROWS: &str = "status_rows";

/// The label a quota source gives the account that its config does not name. The producer's label and its provider
/// form the `<provider>:<label>` cache key of one account.
pub const DEFAULT_ACCOUNT_LABEL: &str = "main";

/// The utilization at and above which a quota account or Auto member is at the warning line.
pub const WARNING_UTILIZATION: f64 = 0.90;

/// A login is near exhaustion when a window at or above the 90% line resets more than this far ahead. A window with no
/// stated reset is never near exhaustion.
pub const NEAR_EXHAUSTION_RESET_HORIZON: time::Duration = time::Duration::minutes(45);

/// The utilization, as a share, at and above which a usage bar turns amber.
pub const BAR_WARN_UTILIZATION: f64 = 0.50;

/// The tone of one usage bar at `now`, from the window's utilization in percent and its reset.
///
/// A bar at 100% is `near_full`. A bar at the warning line is `near_full` while its reset lies more than
/// [`NEAR_EXHAUSTION_RESET_HORIZON`] ahead, `imminent_reset` while the reset lies within it, and `warn` when no reset is
/// stated or the reset has passed. A bar from the amber line to the warning line is `warn`, and a lower bar is `ok`.
pub fn bar_tone(
  utilization_pct: f64,
  resets_at: Option<OffsetDateTime>,
  now: OffsetDateTime,
) -> &'static str {
  if utilization_pct >= 100.0 {
    return "near_full";
  }
  if utilization_pct >= WARNING_UTILIZATION * 100.0 {
    return match resets_at.map(|reset| reset - now) {
      Some(until_reset) if until_reset > NEAR_EXHAUSTION_RESET_HORIZON => "near_full",
      Some(until_reset) if until_reset > time::Duration::ZERO => "imminent_reset",
      Some(_) | None => "warn",
    };
  }
  if utilization_pct >= BAR_WARN_UTILIZATION * 100.0 { "warn" } else { "ok" }
}

/// The length of the weekly quota window, in minutes: the seven-day window each backend's quota panel states with
/// `PANEL_WINDOW_MINUTES`.
pub const WEEKLY_WINDOW_MINUTES: i64 = 10_080;

/// The length of the five-hour quota window, in minutes: the short window each backend's quota panel states with
/// `PANEL_WINDOW_MINUTES`.
pub const FIVE_HOUR_WINDOW_MINUTES: u64 = 300;

/// The reading-limits kind a backend registers when a session's context follows Claude Code's event stream. The
/// usage fold classifies such a session under this kind and looks its limits up.
pub const CLAUDE_READING_KIND: &str = "claude";
/// The reading-limits kind a backend registers when a session's context comes from snapshot events: the usage fold
/// classifies such a session under this kind and looks its limits up.
pub const SNAPSHOT_READING_KIND: &str = "snapshot";

/// The model a snapshot reading names: the backend's model for the turn.
pub const SNAPSHOT_MODEL: &str = "model";
/// The tokens object inside a snapshot reading: the turn's token counts. The backend that emits the reading writes it
/// on the result event's `context_snapshot`, and the usage fold sums the counts from there.
pub const SNAPSHOT_TOKENS: &str = "tokens";
/// The context limit a snapshot reading carries: the provider's model limits, which the fold derives the context size
/// and the compaction point from.
pub const SNAPSHOT_LIMIT: &str = "limit";
/// A snapshot reading's input tokens: the prompt tokens, the cached ones included.
pub const SNAPSHOT_INPUT_TOKENS: &str = "input";
/// A snapshot reading's output tokens.
pub const SNAPSHOT_OUTPUT_TOKENS: &str = "output";
/// A snapshot reading's reasoning tokens.
pub const SNAPSHOT_REASONING_TOKENS: &str = "reasoning";
/// The input tokens a snapshot reading counts as served from the provider's prompt cache.
pub const SNAPSHOT_CACHE_READ_TOKENS: &str = "cache_read";
/// The tokens a snapshot reading counts as written into the provider's prompt cache.
pub const SNAPSHOT_CACHE_WRITE_TOKENS: &str = "cache_write";

/// The codex rollout event that opens a thread: the codex translator reads the run's native session from its
/// `thread_id`, and the usage capture reads the same id from the same line.
pub const CODEX_THREAD_STARTED: &str = "thread.started";
/// The codex rollout event that closes one turn: it carries the turn's `usage` object, which the codex translator
/// translates and the usage capture sums into a fallback record.
pub const CODEX_TURN_COMPLETED: &str = "turn.completed";

/// The log event an external usage reader emits once per limit window it cannot classify. Every reader's alert
/// matches this one name.
pub const UNKNOWN_LIMIT_SHAPE_EVENT: &str = "ext_usage_unknown_limit_shape";

/// The log event that an external usage source emits when one fetch fails. The usage poll loop and each source emit
/// it, so one alert name covers every account.
pub const POLL_ERROR_EVENT: &str = "ext_usage_poll_error";

/// The log event a cold-storage sweep source emits when it cannot list one of its directories.
pub const SWEEP_DIR_SCAN_FAILED_EVENT: &str = "storage_cool_dir_scan_failed";
/// The log event a sweep source emits when it cannot read one file's metadata.
pub const SWEEP_FILE_STAT_FAILED_EVENT: &str = "storage_cool_file_stat_failed";
/// The log event a sweep source emits when it cannot remove one file.
pub const SWEEP_FILE_DELETE_FAILED_EVENT: &str = "storage_cool_file_delete_failed";

/// The cold-storage sweep category a source reports for Claude Code's transcript directories. The usage package looks
/// the category up by this name when it logs the sweep.
pub const CLAUDE_TRANSCRIPTS_CATEGORY: &str = "claude-transcripts";
/// The cold-storage sweep category a source reports for Codex's rollout files.
pub const CODEX_ROLLOUTS_CATEGORY: &str = "codex-rollouts";

/// The utilization a source reports for a window: a percentage, or `None` when the value is absent or not a number.
pub fn as_utilization(value: Option<&Value>) -> Option<f64> {
  match value {
    Some(Value::Number(number)) => number.as_f64(),
    _ => None,
  }
}

/// The `timestamp` field of a usage source's line, as text, or the empty string when the field is missing or falsy.
pub fn timestamp_of(line: &Map<String, Value>) -> String {
  match line.get("timestamp") {
    Some(timestamp) if is_truthy(timestamp) => value_str(timestamp),
    _ => String::new(),
  }
}

/// The UTC time of *seconds*, in ISO 8601 text with microseconds.
pub fn utc_isoformat(seconds: f64) -> anyhow::Result<String> {
  let whole = seconds.floor();
  let mut micros = ((seconds - whole) * 1e6).round_ties_even() as i64;
  let mut instant = OffsetDateTime::from_unix_timestamp(whole as i64)
    .with_context(|| format!("timestamp {seconds} is out of range"))?;
  if micros == 1_000_000 {
    instant += time::Duration::seconds(1);
    micros = 0;
  }
  let instant = instant
    .replace_nanosecond(u32::try_from(micros * 1_000).expect("a microsecond is below one second"))
    .context("the usage timestamp fraction is in range")?;
  Ok(timefmt::isoformat(instant))
}

/// Whether one stored panel window is expired at `now` (`usage_sources.panel_window_expired`). It is expired when its
/// reset passed while the reading's sample time predates it, or when the sample is older than the window is long.
pub fn panel_window_expired(window: &Value, sampled: UtcDateTime, now: UtcDateTime) -> bool {
  let resets_at = window
    .get(PANEL_RESETS_AT)
    .and_then(Value::as_str)
    .and_then(|value| UtcDateTime::parse(value).ok());
  if resets_at.is_some_and(|reset| reset <= now && sampled < reset) {
    return true;
  }
  window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_i64).is_some_and(|minutes| {
    let elapsed = now.into_inner() - sampled.into_inner();
    minutes < 0 || elapsed > std::time::Duration::from_secs(minutes as u64 * 60)
  })
}

/// The entry as one emit shows it at `now` (`usage_sources.mark_expired_windows`): a copy whose expired windows carry
/// `expired: true`. An entry without a sample time, or without a window list, comes back as it is.
pub fn mark_expired_windows(
  entry: &Map<String, Value>,
  sampled: Option<UtcDateTime>,
  now: UtcDateTime,
) -> Map<String, Value> {
  let (Some(windows), Some(sampled)) =
    (entry.get(PANEL_WINDOWS).and_then(Value::as_array), sampled)
  else {
    return entry.clone();
  };
  let annotated = windows
    .iter()
    .map(|window| match window.as_object() {
      Some(object) if panel_window_expired(window, sampled, now) => {
        let mut marked = object.clone();
        marked.insert(PANEL_EXPIRED.to_string(), Value::Bool(true));
        Value::Object(marked)
      }
      _ => window.clone(),
    })
    .collect();
  let mut marked = entry.clone();
  marked.insert(PANEL_WINDOWS.to_string(), Value::Array(annotated));
  marked
}

/// One place usage is logged. `name` is the ledger's source value and the usage page's card title. A config backend
/// id must start with one of `id_prefixes`, unless `ids_by_config` is set: then a config id of this source's types
/// attributes through its config type whatever it spells, and `id_prefixes` attribute only the rows of an option that
/// has left the config. `run_logs_only` means CharlieBot's own run logs are the only source of token usage; the source
/// may still implement quota-panel reads. `native_cache_read` names the result-usage field that holds a run-logs-only
/// source's cache hits. `native_input` and `native_scope` declare its result semantics.
pub struct UsageSource {
  pub name: &'static str,
  pub id_prefixes: &'static [&'static str],
  pub ids_by_config: bool,
  pub run_logs_only: bool,
  pub native_cache_read: NativeCacheRead,
  pub native_input: NativeInput,
  pub native_scope: NativeScope,
  pub implementation: Option<Arc<dyn UsageSourceImpl>>,
}

/// The result-usage field a run-logs-only source reports its cache hits under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeCacheRead {
  /// The charlie-code CLI's `cached_tokens`.
  CachedTokens,
  /// The `cache_read_input_tokens` of a Devin run result.
  CacheReadInputTokens,
}

/// Whether the result input includes cache hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeInput {
  Inclusive,
  Exclusive,
}

/// Whether the result covers one run or the whole native conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeScope {
  PerRun,
  Conversation,
}

/// The operations a source defines. Callers check a declaration before they call the operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageOps {
  pub logs: bool,
  pub read: bool,
  pub live_cli_sessions: bool,
  pub quota_accounts: bool,
  pub sweep: bool,
}

/// The signature a single-file usage source stores for its log: the file's `<mtime_ns>:<size>`.
///
/// A source's `read` returns the signature of the state it read, and the ledger stores it, so the next capture skips
/// a file whose signature still holds. The capture computes the same text from a fresh stat to skip the source's
/// read. A source whose signature covers more than one file, such as opencode's database with its WAL, builds its
/// own form.
pub fn file_signature(metadata: &Metadata) -> String {
  use std::os::unix::fs::MetadataExt;
  format!("{}:{}", timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()), metadata.len())
}

/// A source's implementation. [`UsageSourceImpl::ops`] declares the operations it defines; an undeclared operation
/// is a caller bug and panics.
pub trait UsageSourceImpl: Send + Sync {
  fn ops(&self) -> UsageOps;

  /// The source's log files on this host, each with its account label, read from the loaded config.
  fn logs(&self, _cfg: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>> {
    undeclared("logs")
  }

  /// One log file's records and its new signature. `previous` is the signature the ledger stores for the file.
  fn read(
    &self,
    _path: &Path,
    _account: &str,
    _previous: Option<&str>,
  ) -> anyhow::Result<(String, Vec<UsageRecord>)> {
    undeclared("read")
  }

  /// The CLI session ids whose own logs still exist. A source that declares it is read under the Codex rule.
  fn live_cli_sessions(&self) -> anyhow::Result<HashSet<String>> {
    undeclared("live_cli_sessions")
  }

  /// The source's accounts on the quota panel, derived from the live config on every call. An account that stays in
  /// the config comes back as the same `Arc`, so its state (a 429 backoff, for one) survives between calls.
  fn quota_accounts(&self, _cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    undeclared("quota_accounts")
  }

  /// The source's part of the cold-storage sweep. It runs after the ledger capture.
  fn sweep(&self, _scope: &SweepScope) -> anyhow::Result<SourceSweep> {
    undeclared("sweep")
  }
}

fn undeclared(operation: &str) -> ! {
  panic!("the usage source does not declare {operation}; check ops() before calling it")
}

/// How a usage row was learned: from a CLI-kept log (`Native`), or from a CharlieBot capture whose CLI log may be
/// pruned (`Fallback`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordKind {
  Native,
  Fallback,
}

/// One API call's usage as extracted from a captured file. `ts` is ISO 8601 UTC. `sessions` names the CLI sessions
/// the call's log belongs to; a fallback record must carry at least one, because exclusion is keyed on them.
/// `in_unsplit` is input whose cache hit and miss split was never logged. `cache_write` counts every cache write, and
/// `cache_write_1h` the part of it written with a one-hour duration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageRecord {
  pub record_id: String,
  pub kind: RecordKind,
  pub source: String,
  pub model: String,
  pub account: String,
  pub ts: String,
  pub in_fresh: i64,
  pub cache_write: i64,
  /// The part of `cache_write` written to the 1-hour cache, for a source that splits its cache writes by TTL. `None`
  /// when the split is unknown or the source has no TTL split; the usage page lists such a Claude row as unpriced.
  pub cache_write_1h: Option<i64>,
  pub cache_read: i64,
  pub output: i64,
  pub in_unsplit: i64,
  pub sessions: Vec<String>,
}

impl UsageRecord {
  /// The record, or an error when a fallback record carries no session.
  pub fn checked(self) -> anyhow::Result<UsageRecord> {
    if self.kind == RecordKind::Fallback && self.sessions.is_empty() {
      bail!("fallback record {:?} carries no sessions", self.record_id);
    }
    Ok(self)
  }
}

/// What one fetch of a quota account produced.
#[derive(Debug, PartialEq)]
pub enum FetchOutcome {
  /// A new reading of the account's entry.
  Reading(Map<String, Value>),
  /// The fetch was not made, because the account is backing off. The stored entry stands and nothing changed.
  Skipped,
  /// The fetch read no entry. The account's `last_error` says why.
  Failed,
}

/// The usage source of Claude Code. Its transcripts are the native rows, and its runs without a transcript are split
/// per call by the usage capture.
pub const CLAUDE_CODE_SOURCE: &str = "Claude Code";

/// The 1-hour part of one message's cache writes, from its `cache_creation` split. A message with no cache write has no
/// 1-hour part, so the result is `Some(0)`. A message that writes gives `None` when it carries no split. A split whose
/// 5-minute and 1-hour parts do not add up to `cache_write` fails, naming `record_id`.
pub fn cache_write_1h_split(
  usage: &Map<String, Value>,
  cache_write: i64,
  record_id: &str,
) -> anyhow::Result<Option<i64>> {
  if cache_write == 0 {
    return Ok(Some(0));
  }
  let Some(Value::Object(split)) = usage.get(USAGE_CACHE_CREATION) else {
    return Ok(None);
  };
  let five_minute = split_count(split, "ephemeral_5m_input_tokens")?;
  let one_hour = split_count(split, USAGE_EPHEMERAL_1H_INPUT_TOKENS)?;
  if five_minute + one_hour != cache_write {
    bail!(
      "{record_id}: cache_creation splits {five_minute} + {one_hour} tokens, not the {cache_write} cache-write tokens"
    );
  }
  Ok(Some(one_hour))
}

/// One count of a `cache_creation` split: a missing or falsy value is 0, and a truthy one must be an integer.
fn split_count(split: &Map<String, Value>, key: &str) -> anyhow::Result<i64> {
  match split.get(key) {
    Some(value) if is_truthy(value) => {
      value.as_i64().with_context(|| format!("cache_creation {key} is not an integer: {value}"))
    }
    Some(_) | None => Ok(0),
  }
}

/// One account of a source on the quota panel, kept by the source between rounds (`QuotaAccount`). `provider` and
/// `label` form the cache key `<provider>:<label>`. The poller awaits one fetch at a time.
pub trait QuotaAccount: Send + Sync {
  fn provider(&self) -> &str;
  fn provider_label(&self) -> &str;
  fn label(&self) -> &str;
  /// Why the last `fetch` returned `Ok(None)`.
  fn last_error(&self) -> String;
  fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>>;
  /// One fetch and its outcome. The default reads through `fetch`, where `None` is a failure.
  fn fetch_outcome<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<FetchOutcome>> {
    Box::pin(
      async move { Ok(self.fetch().await?.map_or(FetchOutcome::Failed, FetchOutcome::Reading)) },
    )
  }
  /// Whether the poller waits the pace gap after a fetch of this account. A local source reads no remote endpoint and
  /// waits nothing.
  fn needs_pace_gap(&self) -> bool {
    true
  }
  /// Woken when the account's live state changes between fetches, so the panel can broadcast the change at once.
  fn change_notifier(&self) -> Option<Arc<Notify>> {
    None
  }
  /// Marks one emitted copy of the stored entry at `now`: its expired windows and the live fields that the stored entry
  /// does not hold. Panel emits pass a clone, so the stored entry is never written.
  fn annotate(&self, _entry: &mut Map<String, Value>, _now: UtcDateTime) -> anyhow::Result<()> {
    Ok(())
  }
}

/// One output category of the sweep: what it freed, or what a dry run would free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CategoryResult {
  pub name: &'static str,
  pub unit: &'static str,
  pub count: u64,
  pub bytes: u64,
}

/// The free pages a source's database holds, which a manual vacuum hands back. `name` labels the report line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreelistResult {
  pub name: &'static str,
  pub bytes: u64,
}

/// What one source's `sweep` reports: its categories in report order, and its database's free pages, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceSweep {
  pub categories: Vec<CategoryResult>,
  pub freelist: Option<FreelistResult>,
}

/// The metadata fields of one session that the sweep judges on. `cold` is the cold rule's verdict, and
/// `cc_session_id` is the backend session id the session's metadata references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFacts {
  pub id: String,
  pub cold: bool,
  pub cc_session_id: Option<String>,
}

/// Everything a source's `sweep` reads. `facts` maps a session id to its facts; `references` maps each backend session
/// id that metadata references to the sessions that reference it. A record goes under one rule: every referencing
/// session is cold, or nothing references it and its own idle clock is past `orphan_idle_days`.
pub struct SweepScope {
  pub cfg: Arc<CharlieBotConfig>,
  pub now: UtcDateTime,
  pub dry_run: bool,
  /// The scoped session, or `None` for a whole-host run.
  pub session_id: Option<String>,
  pub facts: HashMap<String, SessionFacts>,
  pub references: HashMap<String, Vec<SessionFacts>>,
  pub orphan_idle_days: i64,
  pub vacuum: bool,
  pub force: bool,
}

impl SweepScope {
  /// The referenced half of the rule: metadata references the record and every referencing session is cold.
  pub fn referenced_and_cold(&self, backend_session: &str) -> bool {
    self
      .references
      .get(backend_session)
      .is_some_and(|owners| !owners.is_empty() && owners.iter().all(|owner| owner.cold))
  }

  /// The orphan half of the rule: the record's own idle clock has passed `orphan_idle_days`.
  pub fn idle_past(&self, idle_since_epoch: f64) -> bool {
    let now = self.now.into_inner().unix_timestamp_nanos() as f64 / 1e9;
    now - idle_since_epoch >= (self.orphan_idle_days * 86400) as f64
  }

  /// Every backend session id the scoped session references. Empty for a whole-host run.
  pub fn scoped_backend_sessions(&self) -> HashSet<String> {
    let Some(session_id) = self.session_id.as_deref() else {
      return HashSet::new();
    };
    let mut backend_sessions: HashSet<String> = self
      .facts
      .get(session_id)
      .and_then(|owner| owner.cc_session_id.clone())
      .into_iter()
      .collect();
    for (backend_session, owners) in &self.references {
      if owners.iter().any(|reference| reference.id == session_id) {
        backend_sessions.insert(backend_session.clone());
      }
    }
    backend_sessions
  }
}

#[cfg(test)]
mod bar_tone_tests {
  use time::macros::datetime;

  use super::*;

  #[test]
  fn a_full_bar_is_near_full_whatever_its_reset() {
    let now = datetime!(2026-12-04 10:00 UTC);
    assert_eq!(bar_tone(100.0, Some(now + time::Duration::minutes(20)), now), "near_full");
    assert_eq!(bar_tone(100.0, None, now), "near_full");
  }

  #[test]
  fn a_bar_at_the_warning_line_is_warn_without_a_reset_and_split_by_the_horizon_with_one() {
    let now = datetime!(2026-12-04 10:00 UTC);
    assert_eq!(bar_tone(95.0, None, now), "warn", "no stated reset is never near full");
    assert_eq!(bar_tone(95.0, Some(now + time::Duration::minutes(24)), now), "imminent_reset");
    assert_eq!(
      bar_tone(95.0, Some(now + time::Duration::minutes(45)), now),
      "imminent_reset",
      "45 minutes is inside"
    );
    assert_eq!(bar_tone(95.0, Some(now + time::Duration::minutes(46)), now), "near_full");
  }

  #[test]
  fn a_bar_whose_reset_has_passed_is_warn_not_imminent() {
    let now = datetime!(2026-12-04 10:00 UTC);
    assert_eq!(bar_tone(95.0, Some(now), now), "warn");
  }

  #[test]
  fn a_scoped_window_follows_the_same_rule() {
    let now = datetime!(2026-12-04 10:00 UTC);
    assert_eq!(bar_tone(95.0, Some(now + time::Duration::minutes(10)), now), "imminent_reset");
    assert_eq!(bar_tone(95.0, Some(now + time::Duration::hours(2)), now), "near_full");
  }

  #[test]
  fn the_amber_band_is_warn_and_the_low_band_is_ok() {
    let now = datetime!(2026-12-04 10:00 UTC);
    assert_eq!(bar_tone(49.9, None, now), "ok");
    assert_eq!(bar_tone(50.0, None, now), "warn");
    assert_eq!(bar_tone(89.9, None, now), "warn");
  }
}

#[cfg(test)]
mod timestamp_text_tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn timestamp_of_reads_a_present_timestamp_and_empties_a_missing_or_falsy_one() {
    let with = |timestamp: Value| json!({ "timestamp": timestamp }).as_object().unwrap().clone();
    assert_eq!(timestamp_of(&with(json!("2026-10-14T17:46:40Z"))), "2026-10-14T17:46:40Z");
    assert_eq!(timestamp_of(&Map::new()), "");
    assert_eq!(timestamp_of(&with(Value::Null)), "");
    assert_eq!(timestamp_of(&with(json!(""))), "");
  }

  #[test]
  fn utc_isoformat_matches_for_whole_and_fractional_seconds() {
    assert_eq!(utc_isoformat(1_792_000_000.0).unwrap(), "2026-10-14T17:46:40+00:00");
    assert_eq!(utc_isoformat(1_792_000_000.5).unwrap(), "2026-10-14T17:46:40.500000+00:00");
  }
}
