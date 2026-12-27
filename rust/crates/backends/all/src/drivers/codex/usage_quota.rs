//! Codex's quota account for the quota panel. The payload is read from the
//! rollouts under `<codex home>/sessions`. The newest plan-pool `token_count` event gives the rate-limit windows,
//! credits and plan type. The 24-hour and 7-day spend is priced from every recent rollout's per-request token counts.
//! Nothing is written, and no network call is made.

use charliebot_core::accounts::DEFAULT_ACCOUNT_LABEL;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, bail};
use charliebot_core::str_methods;
use charliebot_core::timefmt::{self, utc_now_iso};
use charliebot_services::usage::{
  PANEL_FETCHED_AT, PANEL_PLAN_TYPE, PANEL_PROVIDER, PANEL_RESETS_AT, PANEL_UTILIZATION,
  PANEL_WINDOW_MINUTES, PANEL_WINDOWS, UNKNOWN_LIMIT_SHAPE_EVENT, as_utilization,
  mark_expired_windows, utc_isoformat,
};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use lru::LruCache;
use memchr::memchr;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::pricing;
use super::rollout::{self, token_count_payload, walk_files};
use super::text::{empty_object, is_truthy, object_or_empty, splitlines, text_of};
use super::usage_fields;
use crate::shared::quota::QuotaRound;

const PROVIDER: &str = "codex";
const PROVIDER_LABEL: &str = "Codex";

/// The rate-limit slots, in the order a window list carries them before it is sorted by window length.
const LIMIT_SLOTS: [&str; 2] = ["primary", "secondary"];
/// A `token_count` event closes every turn, so the newest one sits in the rollout's trailing bytes.
const USAGE_TAIL_BYTES: u64 = 1 << 20;
/// Hours a rollout's mtime may be old and still count for the plan-pool reading.
const SCAN_WINDOW_HOURS: i64 = 6;
/// The most by which an event's stamp may pass its file's modification time: the file clock is coarser than the stamp's.
const STAMP_AFTER_WRITE_SECONDS: f64 = 5.0;
/// Cap for the per-account spend memo. It must stay above the 7-day window's file count, or each round re-parses the
/// corpus.
const SPEND_CACHE_LIMIT: usize = 8192;

/// Codex's one account on the quota panel, kept by its usage source between rounds.
pub struct CodexQuotaAccount {
  inner: Arc<Inner>,
}

struct Inner {
  label: String,
  sessions_dir: PathBuf,
  last_error: Mutex<String>,
  spend_cache: Mutex<SpendMemo>,
}

impl CodexQuotaAccount {
  /// The panel account of the default login.
  pub fn new(codex_home: &Path) -> Self {
    Self::for_login(DEFAULT_ACCOUNT_LABEL, codex_home)
  }

  /// The panel account of the login `label` whose home is `codex_home`.
  pub fn for_login(label: &str, codex_home: &Path) -> Self {
    Self {
      inner: Arc::new(Inner {
        label: label.to_string(),
        sessions_dir: codex_home.join(rollout::CODEX_SESSIONS_DIR_NAME),
        last_error: Mutex::new("no sessions found".to_string()),
        spend_cache: Mutex::new(SpendMemo::new(SPEND_CACHE_LIMIT)),
      }),
    }
  }
}

impl QuotaRound for CodexQuotaAccount {
  const PROVIDER: &'static str = PROVIDER;
  const PROVIDER_LABEL: &'static str = PROVIDER_LABEL;

  fn label(&self) -> &str {
    &self.inner.label
  }

  fn last_error(&self) -> String {
    self.inner.last_error.lock().expect("the codex quota error is not poisoned").clone()
  }

  fn fetch_round(&self) -> BoxFuture<'_, anyhow::Result<Option<Map<String, Value>>>> {
    let inner = Arc::clone(&self.inner);
    Box::pin(async move { inner.fetch().await })
  }

  /// The reading comes from local rollout files, so a round waits no pace gap.
  fn needs_pace_gap(&self) -> bool {
    false
  }

  fn annotate(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
    let sampled = text_of(entry, "token_count_observed_at")
      .and_then(parse_iso_utc)
      .or_else(|| text_of(entry, PANEL_FETCHED_AT).and_then(parse_iso_utc))
      .map(UtcDateTime::from);
    *entry = mark_expired_windows(entry, sampled, now);
    Ok(())
  }
}

impl Inner {
  fn set_last_error(&self, message: &str) {
    *self.last_error.lock().expect("the codex quota error is not poisoned") = message.to_string();
  }

  /// One reading: the usage from the newest plan-pool event, and the spend, which is best effort.
  async fn fetch(self: Arc<Self>) -> anyhow::Result<Option<Map<String, Value>>> {
    let now = OffsetDateTime::now_utc();
    let label = self.label.clone();
    let sessions_dir = self.sessions_dir.clone();
    let paths = tokio::task::spawn_blocking(move || list_rollout_files(&sessions_dir))
      .await
      .context("the codex rollout listing task failed")??;
    let usage_side = Arc::clone(&self);
    let usage_paths = paths.clone();
    let spend_side = Arc::clone(&self);
    let (usage, spend) = tokio::join!(
      tokio::task::spawn_blocking(move || usage_side.fetch_usage(&usage_paths, now)),
      tokio::task::spawn_blocking(move || spend_side.compute_spend(&paths, now)),
    );
    let mut usage = match usage {
      Err(error) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          account = %label,
          error = %error,
          "ext_usage_codex_usage_error"
        );
        self.set_last_error("usage read failed");
        return Ok(None);
      }
      Ok(Ok(Some(usage))) => usage,
      Ok(Ok(None)) => return Ok(None),
      Ok(Err(error)) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          account = %label,
          error = %format!("{error:#}"),
          "ext_usage_codex_usage_error"
        );
        self.set_last_error("usage read failed");
        return Ok(None);
      }
    };
    let spend = match spend {
      Ok(Ok(totals)) => {
        json!({"last_24h_usd": totals.last_24h_usd, "last_7d_usd": totals.last_7d_usd})
      }
      Ok(Err(error)) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          account = %label,
          error = %format!("{error:#}"),
          "ext_usage_codex_spend_failed"
        );
        Value::Null
      }
      Err(error) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          account = %label,
          error = %error,
          "ext_usage_codex_spend_failed"
        );
        Value::Null
      }
    };
    usage.insert("spend".to_string(), spend);
    Ok(Some(usage))
  }

  /// The newest plan-pool quota reading across the recently written rollouts. The scan set is every rollout whose
  /// mtime is inside the window, or the single newest file when none is. A scan set without a plan-pool event is a
  /// no-reading state, with `last_error` set.
  fn fetch_usage(
    &self,
    paths: &[PathBuf],
    now: OffsetDateTime,
  ) -> anyhow::Result<Option<Map<String, Value>>> {
    let event = match newest_plan_event(paths, now)? {
      NewestPlanEvent::Event(event) => event,
      NewestPlanEvent::NoSessions => {
        self.set_last_error("no sessions found");
        return Ok(None);
      }
      NewestPlanEvent::NoReading => {
        self.set_last_error(&format!("no plan-quota reading in {SCAN_WINDOW_HOURS}h"));
        return Ok(None);
      }
    };
    Ok(Some(transform_response(&event, &utc_now_iso(), &self.label)?))
  }

  /// The 24-hour and 7-day spend across the rollouts modified in the last seven days.
  fn compute_spend(&self, paths: &[PathBuf], now: OffsetDateTime) -> anyhow::Result<SpendTotals> {
    let min_mtime = unix_seconds(now - Duration::days(7));
    let mut live = HashSet::new();
    let mut by_file: Vec<Arc<Vec<SpendEvent>>> = Vec::new();
    let mut memo = self.spend_cache.lock().expect("the codex spend cache is not poisoned");
    for path in paths {
      let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
          tracing::warn!(
            target: AGENTS_LOG_TARGET,
            path = %path.display(),
            error = %error,
            "ext_usage_codex_spend_file_skip"
          );
          continue;
        }
      };
      if timefmt::float_seconds(metadata.mtime(), metadata.mtime_nsec()) < min_mtime {
        continue;
      }
      live.insert(path.clone());
      let signature =
        (timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()), metadata.len());
      if let Some(events) = memo.fresh(path, signature) {
        by_file.push(events);
        continue;
      }
      // A file that cannot be read is skipped, not cached, so the next round retries it.
      if let Some(events) = extract_spend_events(path)? {
        let events = Arc::new(events);
        memo.record(path.clone(), signature, Arc::clone(&events));
        by_file.push(events);
      }
    }
    memo.retain(&live);
    sum_spend(&by_file, now)
  }
}

/// Why the newest plan-pool event is absent.
enum NewestPlanEvent {
  Event(Map<String, Value>),
  NoSessions,
  NoReading,
}

/// The newest plan-pool `token_count` event across the recently written rollouts. The scan set is every rollout whose
/// mtime is inside the window, or the single newest file when none is.
fn newest_plan_event(paths: &[PathBuf], now: OffsetDateTime) -> anyhow::Result<NewestPlanEvent> {
  let mut stats: Vec<(&PathBuf, Metadata)> = Vec::new();
  for path in paths {
    match fs::metadata(path) {
      Ok(metadata) => stats.push((path, metadata)),
      Err(error) => tracing::warn!(
        target: AGENTS_LOG_TARGET,
        path = %path.display(),
        error = %error,
        "ext_usage_codex_rollout_stat_failed"
      ),
    }
  }
  if stats.is_empty() {
    return Ok(NewestPlanEvent::NoSessions);
  }
  let min_mtime = unix_seconds(now) - (SCAN_WINDOW_HOURS * 3600) as f64;
  let mut scan: Vec<&(&PathBuf, Metadata)> = stats
    .iter()
    .filter(|(_, metadata)| {
      timefmt::float_seconds(metadata.mtime(), metadata.mtime_nsec()) >= min_mtime
    })
    .collect();
  let newest = stats.iter().reduce(|best, candidate| {
    let candidate_mtime = timefmt::float_seconds(candidate.1.mtime(), candidate.1.mtime_nsec());
    let best_mtime = timefmt::float_seconds(best.1.mtime(), best.1.mtime_nsec());
    if candidate_mtime > best_mtime { candidate } else { best }
  });
  if scan.is_empty() {
    scan = newest.into_iter().collect();
  }

  // Newest write first: an event is stamped before its line is written, so a file last written before the chosen
  // event's instant holds none newer, and neither does any file after it. Every pool selection reads this, and the
  // files of a busy window hold hundreds of megabytes.
  scan.sort_by_key(|(_, metadata)| std::cmp::Reverse((metadata.mtime(), metadata.mtime_nsec())));
  let mut chosen: Option<(OffsetDateTime, Map<String, Value>)> = None;
  for (path, metadata) in scan {
    let written = timefmt::float_seconds(metadata.mtime(), metadata.mtime_nsec());
    if chosen
      .as_ref()
      .is_some_and(|(best, _)| written + STAMP_AFTER_WRITE_SECONDS < unix_seconds(*best))
    {
      break;
    }
    let Some(event) = read_latest_token_count(path, metadata.len(), is_plan_pool_event)? else {
      continue;
    };
    let observed = parse_codex_timestamp(event.get("timestamp"))?;
    if chosen.as_ref().is_none_or(|(best, _)| observed > *best) {
      chosen = Some((observed, event));
    }
  }
  Ok(match chosen {
    Some((_, event)) => NewestPlanEvent::Event(event),
    None => NewestPlanEvent::NoReading,
  })
}

/// The newest plan-pool windows under `sessions_dir`, with the instant their event was sampled. `None` when no plan
/// event exists.
pub fn plan_windows(
  sessions_dir: &Path,
  now: UtcDateTime,
) -> anyhow::Result<Option<(Vec<Value>, UtcDateTime)>> {
  let paths = list_rollout_files(sessions_dir)?;
  let NewestPlanEvent::Event(event) = newest_plan_event(&paths, now.into_inner())? else {
    return Ok(None);
  };
  let payload = object_or_empty(&event, "payload")?;
  let rate_limits = object_or_empty(payload, "rate_limits")?;
  let windows = codex_windows(rate_limits, DEFAULT_ACCOUNT_LABEL)?;
  let sampled = UtcDateTime::from(parse_codex_timestamp(event.get("timestamp"))?);
  Ok(Some((windows, sampled)))
}

fn unix_seconds(instant: OffsetDateTime) -> f64 {
  instant.unix_timestamp_nanos() as f64 / 1e9
}

fn list_rollout_files(sessions_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  if !sessions_dir.exists() {
    return Ok(Vec::new());
  }
  walk_files(sessions_dir, rollout::is_rollout_file)
    .with_context(|| format!("listing rollouts under {}", sessions_dir.display()))
}

/// Whether a `token_count` event reports the plan quota pool: `rate_limits.limit_id` is `codex`, or it names no pool.
fn is_plan_pool_event(event: &Map<String, Value>) -> anyhow::Result<bool> {
  let payload = object_or_empty(event, "payload")?;
  let rate_limits = object_or_empty(payload, "rate_limits")?;
  let limit_id = rate_limits.get("limit_id");
  Ok(limit_id == Some(&json!("codex")) || !rate_limits.get("limit_name").is_some_and(is_truthy))
}

/// The newest `token_count` event of a rollout that `matches` accepts. The tail window is read first, and a miss falls
/// back to the whole file. The window starts after its first newline, so no partial line is parsed.
fn read_latest_token_count(
  path: &Path,
  size: u64,
  matches: fn(&Map<String, Value>) -> anyhow::Result<bool>,
) -> anyhow::Result<Option<Map<String, Value>>> {
  let offset = size.saturating_sub(USAGE_TAIL_BYTES);
  let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
  file.seek(SeekFrom::Start(offset))?;
  let mut blob = Vec::new();
  file.read_to_end(&mut blob)?;
  if offset > 0 {
    blob = match memchr(b'\n', &blob) {
      Some(newline) => blob[newline + 1..].to_vec(),
      None => Vec::new(),
    };
  }
  let tail = std::str::from_utf8(&blob)
    .with_context(|| format!("decoding the tail of {}", path.display()))?;
  if let Some(event) = latest_token_count(splitlines(tail), matches)? {
    return Ok(Some(event));
  }
  if offset == 0 {
    return Ok(None);
  }
  let whole = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
  let text = std::str::from_utf8(&whole).with_context(|| format!("decoding {}", path.display()))?;
  latest_token_count(splitlines(text), matches)
}

fn latest_token_count(
  lines: Vec<&str>,
  matches: fn(&Map<String, Value>) -> anyhow::Result<bool>,
) -> anyhow::Result<Option<Map<String, Value>>> {
  let reversed_lines = lines.iter().rev();
  for raw_line in reversed_lines {
    let line = str_methods::strip(raw_line);
    if line.is_empty() {
      continue;
    }
    let event = match serde_json::from_str::<Value>(line) {
      Ok(Value::Object(event)) => event,
      Ok(other) => bail!("rollout line is not a JSON object: {other}"),
      Err(error) => {
        tracing::debug!(target: AGENTS_LOG_TARGET, error = %error, "codex_rollout_parse_skip");
        continue;
      }
    };
    if token_count_payload(&event)?.is_none() || !matches(&event)? {
      continue;
    }
    return Ok(Some(event));
  }
  Ok(None)
}

/// A timestamp of a rollout record: RFC 3339 with an offset, read as UTC.
fn parse_codex_timestamp(value: Option<&Value>) -> anyhow::Result<OffsetDateTime> {
  let text = value.and_then(Value::as_str).context("expected a string timestamp")?;
  let parsed = OffsetDateTime::parse(text, &Rfc3339)
    .with_context(|| format!("Codex timestamp is not RFC 3339 with a timezone: {text}"))?;
  Ok(parsed.to_offset(UtcOffset::UTC))
}

/// An ISO 8601 timestamp as a UTC instant, or `None` when it is empty or unparseable. A timestamp without an offset
/// is read as UTC: it is parsed with `+00:00` appended.
pub fn parse_iso_utc(value: &str) -> Option<OffsetDateTime> {
  if value.is_empty() {
    return None;
  }
  OffsetDateTime::parse(value, &Rfc3339)
    .or_else(|_| {
      let local = value.replacen(' ', "T", 1);
      OffsetDateTime::parse(&format!("{local}+00:00"), &Rfc3339)
    })
    .ok()
    .map(|parsed| parsed.to_offset(UtcOffset::UTC))
}

/// One rate-limit window per non-null slot, sorted by window length. A slot that lacks its window length is dropped.
fn codex_windows(rate_limits: &Map<String, Value>, account: &str) -> anyhow::Result<Vec<Value>> {
  let mut windows: Vec<(i64, Value)> = Vec::new();
  for slot in LIMIT_SLOTS {
    let Some(limit) = rate_limits.get(slot).and_then(Value::as_object) else {
      continue;
    };
    let window_minutes = match limit.get("window_minutes") {
      Some(Value::Number(number)) if number.is_i64() => number.as_i64().unwrap_or(0),
      Some(_) | None => {
        warn_unknown_limit_shape(account, slot, "missing window_minutes");
        continue;
      }
    };
    let utilization = as_utilization(limit.get("used_percent"));
    if utilization.is_none() {
      warn_unknown_limit_shape(account, slot, "missing used_percent");
    }
    let resets_at = match limit.get("resets_at") {
      Some(Value::Number(number)) => {
        utc_isoformat(number.as_f64().context("resets_at is not a finite number")?)?
      }
      Some(_) | None => String::new(),
    };
    windows.push((
      window_minutes,
      json!({
        PANEL_WINDOW_MINUTES: window_minutes,
        PANEL_UTILIZATION: utilization,
        PANEL_RESETS_AT: resets_at,
      }),
    ));
  }
  windows.sort_by_key(|(minutes, _)| *minutes);
  Ok(windows.into_iter().map(|(_, window)| window).collect())
}

/// The credits reading to emit, or `None` for an account with no credits (`has_credits` false and no balance) and for
/// a shape that is not recognized. `unlimited` must be a boolean. A balance that parses as a number is included.
fn codex_credits(raw: &Value, account: &str) -> Option<Map<String, Value>> {
  let Some(credits) = raw.as_object() else {
    warn_unknown_limit_shape(account, "credits", "credits is not an object");
    return None;
  };
  let Some(unlimited) = credits.get("unlimited").and_then(Value::as_bool) else {
    warn_unknown_limit_shape(account, "credits", "unlimited is not a bool");
    return None;
  };
  let has_none = credits.get("has_credits") == Some(&Value::Bool(false))
    && credits.get("balance").is_none_or(Value::is_null);
  if has_none && !unlimited {
    return None;
  }
  let mut emitted = Map::new();
  emitted.insert("unlimited".to_string(), Value::Bool(unlimited));
  match float_value(credits.get("balance")) {
    Some(balance) => {
      emitted.insert("balance".to_string(), json!(balance));
    }
    None => warn_unknown_limit_shape(account, "credits", "missing or unparseable balance"),
  }
  Some(emitted)
}

/// The balance as a float: numbers and booleans convert, and so does a string that parses as one once its whitespace
/// is stripped.
fn float_value(value: Option<&Value>) -> Option<f64> {
  match value? {
    Value::Number(number) => number.as_f64(),
    Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
    Value::String(text) => str_methods::strip(text).parse::<f64>().ok(),
    Value::Null | Value::Array(_) | Value::Object(_) => None,
  }
}

/// The usage entry of one token-count event: windows, credits, the plan type, the observation time, and the legacy
/// no-cap label.
fn transform_response(
  event: &Map<String, Value>,
  fetched_at: &str,
  account: &str,
) -> anyhow::Result<Map<String, Value>> {
  let payload = object_or_empty(event, "payload")?;
  let rate_limits = object_or_empty(payload, "rate_limits")?;
  let plan_type = rate_limits.get(PANEL_PLAN_TYPE).and_then(Value::as_str);
  let credits = rate_limits.get("credits").and_then(|raw| codex_credits(raw, account));
  let mut usage = Map::new();
  usage.insert(PANEL_WINDOWS.to_string(), Value::Array(codex_windows(rate_limits, account)?));
  usage.insert(PANEL_FETCHED_AT.to_string(), json!(fetched_at));
  usage.insert(PANEL_PROVIDER.to_string(), json!(PROVIDER));
  usage.insert(
    "token_count_observed_at".to_string(),
    event.get("timestamp").cloned().unwrap_or_else(|| json!("")),
  );
  if let Some(plan) = plan_type {
    usage.insert(PANEL_PLAN_TYPE.to_string(), json!(plan));
  }
  let unlimited =
    credits.as_ref().is_some_and(|reading| reading.get("unlimited") == Some(&Value::Bool(true)));
  if let Some(reading) = credits {
    usage.insert("credits".to_string(), Value::Object(reading));
  }
  let both_slots_null = rate_limits.get("primary") == Some(&Value::Null)
    && rate_limits.get("secondary") == Some(&Value::Null);
  // An event that names a plan shows the plan segment, which replaces the business plan's special case. An event that
  // names none keeps the no-cap label exactly as before.
  if both_slots_null && plan_type.is_none() && unlimited {
    usage.insert("state_label".to_string(), json!("business / unlimited"));
  }
  Ok(usage)
}

/// Logs one unrecognized limit shape the first time this process sees it.
fn warn_unknown_limit_shape(account: &str, slot: &str, reason: &str) {
  static SEEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
  let key = format!("{account}\u{0}{slot}\u{0}{reason}");
  if SEEN.lock().expect("the limit-shape log set is not poisoned").insert(key) {
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      provider = PROVIDER,
      account,
      slot,
      reason,
      "{}",
      UNKNOWN_LIMIT_SHAPE_EVENT
    );
  }
}

/// One spend row: the observation time, the model in force, and the last request's token counts.
type SpendEvent = (OffsetDateTime, String, SpendUsage);

#[derive(Clone, Copy, Default)]
struct SpendUsage {
  input: i64,
  cached: i64,
  output: i64,
}

impl SpendUsage {
  /// The list-price cost of this request under `model`. Each request is priced on its own, since a long-prompt tier
  /// applies to the prompt of each request.
  fn cost(&self, model: &str) -> anyhow::Result<f64> {
    Ok(pricing::cost_usd(model, self.input as f64, self.cached as f64, self.output as f64)?)
  }
}

struct SpendTotals {
  last_24h_usd: f64,
  last_7d_usd: f64,
}

fn sum_spend(by_file: &[Arc<Vec<SpendEvent>>], now: OffsetDateTime) -> anyhow::Result<SpendTotals> {
  let one_day_ago = now - Duration::days(1);
  let seven_days_ago = now - Duration::days(7);
  let mut last_24h_usd = 0.0;
  let mut last_7d_usd = 0.0;
  for events in by_file {
    for (observed, model, usage) in events.iter() {
      if *observed < seven_days_ago || *observed > now {
        continue;
      }
      let cost = usage.cost(model)?;
      last_7d_usd += cost;
      if *observed >= one_day_ago {
        last_24h_usd += cost;
      }
    }
  }
  Ok(SpendTotals { last_24h_usd, last_7d_usd })
}

/// The spend events of one rollout, or `None` when the file cannot be read. A row that fails its checks is logged and
/// skipped. Model attribution is positional: a `turn_context` line sets the model for the token-count rows after it.
fn extract_spend_events(path: &Path) -> anyhow::Result<Option<Vec<SpendEvent>>> {
  let bytes = match fs::read(path) {
    Ok(bytes) => bytes,
    Err(error) => {
      tracing::warn!(
        target: AGENTS_LOG_TARGET,
        path = %path.display(),
        error = %error,
        "ext_usage_codex_spend_file_skip"
      );
      return Ok(None);
    }
  };
  let text = std::str::from_utf8(&bytes).with_context(|| format!("decoding {}", path.display()))?;
  let mut events = Vec::new();
  let mut current_model = String::new();
  let indexed_lines = splitlines(text).into_iter().enumerate();
  for (index, raw_line) in indexed_lines {
    let line = str_methods::strip(raw_line);
    if line.is_empty() {
      continue;
    }
    match spend_row(line, &mut current_model) {
      Ok(Some(event)) => events.push(event),
      Ok(None) => {}
      Err(error) => tracing::warn!(
        target: AGENTS_LOG_TARGET,
        path = %path.display(),
        line_number = index + 1,
        error = %format!("{error:#}"),
        "ext_usage_codex_spend_row_skipped"
      ),
    }
  }
  Ok(Some(events))
}

/// One rollout line as a spend event. `Ok(None)` for a line that carries no spend: a model record, a non-token record,
/// or a token count with no last request.
fn spend_row(line: &str, current_model: &mut String) -> anyhow::Result<Option<SpendEvent>> {
  let event = match serde_json::from_str::<Value>(line).context("line is not JSON")? {
    Value::Object(event) => event,
    other => bail!("expected a JSON object, got {other}"),
  };
  let payload = match event.get("payload") {
    None => empty_object(),
    Some(value) if !is_truthy(value) => empty_object(),
    Some(Value::Object(payload)) => payload,
    Some(other) => bail!("payload must be an object, got {other}"),
  };
  if text_of(&event, "type") == Some(rollout::TURN_CONTEXT) {
    if let Some(model) = payload.get("model").and_then(Value::as_str) {
      *current_model = model.to_string();
    }
    return Ok(None);
  }
  if token_count_payload(&event)?.is_none() {
    return Ok(None);
  }
  let info = match payload.get("info") {
    None => empty_object(),
    Some(value) if !is_truthy(value) => empty_object(),
    Some(Value::Object(info)) => info,
    Some(other) => bail!("info must be an object, got {other}"),
  };
  let last = match info.get(usage_fields::LAST_TOKEN_USAGE) {
    None => return Ok(None),
    Some(value) if !is_truthy(value) => return Ok(None),
    Some(Value::Object(last)) => last,
    Some(other) => bail!("last_token_usage must be an object, got {other}"),
  };
  let usage = SpendUsage {
    input: integer_field(last, usage_fields::INPUT_TOKENS)?,
    cached: integer_field(last, usage_fields::CACHED_INPUT_TOKENS)?,
    output: integer_field(last, usage_fields::OUTPUT_TOKENS)?,
  };
  let observed = parse_codex_timestamp(event.get("timestamp"))?;
  Ok(Some((observed, current_model.clone(), usage)))
}

/// A required integer token count. A boolean counts as 0 or 1.
fn integer_field(map: &Map<String, Value>, key: &str) -> anyhow::Result<i64> {
  match map.get(key) {
    Some(Value::Number(number)) if number.is_i64() => Ok(number.as_i64().unwrap_or(0)),
    Some(Value::Bool(flag)) => Ok(i64::from(*flag)),
    Some(other) => bail!("{key} must be an int, got {other}"),
    None => bail!("{key} is missing"),
  }
}

/// A bounded memo of per-file spend events, keyed by path and valid while the file's (mtime, size) stands.
struct SpendMemo {
  entries: LruCache<PathBuf, MemoEntry>,
}

struct MemoEntry {
  signature: (i128, u64),
  events: Arc<Vec<SpendEvent>>,
}

impl SpendMemo {
  fn new(limit: usize) -> Self {
    let capacity = NonZeroUsize::new(limit).expect("the spend memo limit is positive");
    Self { entries: LruCache::new(capacity) }
  }

  /// The events stored for `path` under `signature`. A hit refreshes the entry's recency.
  fn fresh(&mut self, path: &Path, signature: (i128, u64)) -> Option<Arc<Vec<SpendEvent>>> {
    let entry = self.entries.get(path)?;
    (entry.signature == signature).then(|| Arc::clone(&entry.events))
  }

  /// Stores `events` for `path` under `signature`. The cache evicts the least recently used entry past its limit.
  fn record(&mut self, path: PathBuf, signature: (i128, u64), events: Arc<Vec<SpendEvent>>) {
    self.entries.put(path, MemoEntry { signature, events });
  }

  /// Drops every entry whose path is not in `live`.
  fn retain(&mut self, live: &HashSet<PathBuf>) {
    let stale: Vec<PathBuf> = self
      .entries
      .iter()
      .filter(|(path, _)| !live.contains(*path))
      .map(|(path, _)| path.clone())
      .collect();
    for path in stale {
      self.entries.pop(&path);
    }
  }
}

/// The `rate_limits` a self-serve business login reported: one weekly window and no credits.
#[cfg(test)]
pub(super) fn weekly_only_rate_limits() -> Value {
  json!({"limit_id": "codex", "limit_name": null,
    "primary": {"used_percent": 0.0, "window_minutes": 10080, "resets_at": 1798754297},
    "secondary": null,
    "credits": {"has_credits": false, "unlimited": false, "balance": null},
    "individual_limit": null, "spend_control_reached": null,
    "plan_type": "self_serve_business_prolite", "rate_limit_reached_type": null})
}

#[cfg(test)]
mod tests {
  use charliebot_core::test_support::LogCapture;

  use super::*;

  #[test]
  fn naive_iso_timestamps_are_read_as_utc() {
    assert_eq!(parse_iso_utc("2026-10-18T09:00:00").unwrap().unix_timestamp(), 1_792_314_000);
    assert_eq!(parse_iso_utc("2026-10-18 09:00:00").unwrap().unix_timestamp(), 1_792_314_000);
  }

  #[test]
  fn plan_pool_events_exclude_named_model_pools() {
    let plan = json!({"payload": {"rate_limits": {"limit_id": "codex"}}});
    let model_pool = json!({"payload": {"rate_limits": {"limit_id": "o3", "limit_name": "o3"}}});
    assert!(is_plan_pool_event(plan.as_object().unwrap()).unwrap());
    assert!(!is_plan_pool_event(model_pool.as_object().unwrap()).unwrap());
  }

  /// The panel entry of the weekly-only event and the lines logged while it was read. A warning is logged once per
  /// account, so each test reads under an account of its own.
  fn read_weekly_only(account: &str) -> (Map<String, Value>, String) {
    let event = json!({"timestamp": "2026-12-24T21:58:00Z", "type": "event_msg",
      "payload": {"type": "token_count", "rate_limits": weekly_only_rate_limits()}});
    let log = LogCapture::default();
    let guard = log.install();
    let usage =
      transform_response(event.as_object().unwrap(), "2026-12-24T21:58:00Z", account).unwrap();
    drop(guard);
    (usage, log.text())
  }

  #[test]
  fn a_weekly_window_with_a_null_secondary_is_read_without_a_warning() {
    let (usage, log) = read_weekly_only("weekly-only");
    let windows = usage[PANEL_WINDOWS].as_array().unwrap();
    assert_eq!(windows.len(), 1, "{windows:?}");
    assert_eq!(windows[0][PANEL_WINDOW_MINUTES], json!(10080));
    assert!(!log.contains("secondary"), "{log}");
  }

  #[test]
  fn an_account_with_no_credits_carries_no_credits_field_and_no_warning() {
    let (usage, log) = read_weekly_only("no-credits");
    assert_eq!(usage.get("credits"), None);
    assert!(!log.contains(UNKNOWN_LIMIT_SHAPE_EVENT), "{log}");
  }

  #[test]
  fn a_plan_pool_event_carries_its_plan_type_and_metered_credits() {
    // A plan-pool `token_count` line whose payload names the plan type and carries a metered credit balance.
    let event = json!({
      "timestamp": "2026-11-06T09:12:31.442Z",
      "type": "event_msg",
      "payload": {
        "type": "token_count",
        "rate_limits": {
          "limit_id": "codex",
          "limit_name": null,
          "primary": null,
          "secondary": null,
          "credits": {"has_credits": true, "unlimited": false, "balance": "786.2718309164047"},
          "individual_limit": null,
          "spend_control_reached": null,
          "plan_type": "ent26",
          "rate_limit_reached_type": null
        }
      }
    });

    let usage =
      transform_response(event.as_object().unwrap(), "2026-11-06T09:15:00Z", DEFAULT_ACCOUNT_LABEL)
        .unwrap();

    assert_eq!(usage.get(PANEL_PLAN_TYPE), Some(&json!("ent26")));
    let credits =
      usage.get("credits").and_then(Value::as_object).expect("the event carries a credits reading");
    assert_eq!(credits.get("unlimited"), Some(&Value::Bool(false)));
    let balance = credits.get("balance").and_then(Value::as_f64).expect("the balance is a number");
    assert!((balance - 786.2718309164047).abs() < 1e-9, "balance {balance}");
    assert_eq!(
      usage.get("state_label"),
      None,
      "a planful row reports the plan instead of the legacy label"
    );
  }

  #[test]
  fn a_plan_pool_event_without_a_plan_type_carries_no_plan_field() {
    let event = json!({
      "timestamp": "2026-11-06T09:12:31.442Z",
      "payload": {"rate_limits": {"limit_id": "codex", "credits": {"unlimited": false, "balance": "12.5"}}}
    });

    let usage =
      transform_response(event.as_object().unwrap(), "2026-11-06T09:15:00Z", DEFAULT_ACCOUNT_LABEL)
        .unwrap();

    assert_eq!(usage.get(PANEL_PLAN_TYPE), None);
  }

  #[test]
  fn a_planless_unlimited_event_keeps_the_legacy_no_cap_label() {
    let event = json!({
      "timestamp": "2026-11-06T09:12:31.442Z",
      "payload": {
        "rate_limits": {
          "limit_id": "codex",
          "primary": null,
          "secondary": null,
          "credits": {"unlimited": true}
        }
      }
    });

    let usage =
      transform_response(event.as_object().unwrap(), "2026-11-06T09:15:00Z", DEFAULT_ACCOUNT_LABEL)
        .unwrap();

    assert_eq!(usage.get("state_label"), Some(&json!("business / unlimited")));
    assert_eq!(usage.get(PANEL_PLAN_TYPE), None);
  }

  #[test]
  fn a_planful_unlimited_event_reports_the_plan_instead_of_the_legacy_label() {
    let event = json!({
      "timestamp": "2026-11-06T09:12:31.442Z",
      "payload": {
        "rate_limits": {
          "limit_id": "codex",
          "primary": null,
          "secondary": null,
          "credits": {"unlimited": true},
          "plan_type": "business"
        }
      }
    });

    let usage =
      transform_response(event.as_object().unwrap(), "2026-11-06T09:15:00Z", DEFAULT_ACCOUNT_LABEL)
        .unwrap();

    assert_eq!(usage.get(PANEL_PLAN_TYPE), Some(&json!("business")));
    assert_eq!(usage.get("state_label"), None);
  }

  #[test]
  fn spend_memo_serves_a_matching_signature_and_evicts_the_oldest() {
    let mut memo = SpendMemo::new(1);
    memo.record(PathBuf::from("a"), (1, 1), Arc::new(Vec::new()));
    assert!(memo.fresh(Path::new("a"), (1, 1)).is_some());
    assert!(memo.fresh(Path::new("a"), (2, 1)).is_none());
    memo.record(PathBuf::from("b"), (1, 1), Arc::new(Vec::new()));
    assert!(memo.fresh(Path::new("a"), (1, 1)).is_none());
  }

  #[test]
  fn a_spend_memo_hit_makes_its_entry_the_last_to_evict() {
    let mut memo = SpendMemo::new(2);
    memo.record(PathBuf::from("a"), (1, 1), Arc::new(Vec::new()));
    memo.record(PathBuf::from("b"), (1, 1), Arc::new(Vec::new()));
    assert!(memo.fresh(Path::new("a"), (1, 1)).is_some());

    memo.record(PathBuf::from("c"), (1, 1), Arc::new(Vec::new()));

    assert!(memo.fresh(Path::new("a"), (1, 1)).is_some());
    assert!(memo.fresh(Path::new("b"), (1, 1)).is_none());
  }
}
