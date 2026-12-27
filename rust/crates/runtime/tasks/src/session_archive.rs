//! The session archive policy slot, its TTL config, the TTL deadline gate, and the scanner service.

use std::time::Duration;

use charliebot_core::config::{CharlieBotConfig, ConfigSection, SectionModel};
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{ControlGuard, Store, StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The owner of the archive-policy fields in session metadata.
pub const OWNER: &str = "session_archive";
/// The metadata field holding the session's archive mode.
pub const MODE_FIELD: &str = "archive_mode";
/// The metadata field holding the latest inbound thread message time.
pub const INBOUND_FIELD: &str = "archive_inbound_at";
/// The registered config section holding the TTL length.
pub const CONFIG_SECTION: &str = "session_archive";
/// The scanner's standing wake period.
pub const SCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The registered default TTL: seven days, in minutes.
pub const DEFAULT_TTL_MINUTES: u64 = 7 * 24 * 60;

/// The interleaving points the archive race tests can hold. Each names one call site in the archive or input path.
pub mod point {
  /// The archive path between its pre-check and its final control lock, with no lock held.
  pub const ARCHIVE_BEFORE_COMMIT: &str = "archive.before_commit";
  /// The archive path inside its final control lock, before the commit gate reads the facts.
  pub const ARCHIVE_IN_COMMIT: &str = "archive.in_commit";
  /// The task input path before its control-lock admission, with no lock held.
  pub const INPUT_BEFORE_ADMISSION: &str = "input.before_admission";
  /// The server-start reconcile after it chose a session to rewrite and before its control-lock write.
  pub const RECONCILE_BEFORE_WRITE: &str = "reconcile.before_write";
  /// The thread follow path before its control-lock inbound admission, with no lock held.
  pub const FOLLOW_BEFORE_ADMISSION: &str = "follow.before_admission";
  /// The session-message relay after its admission stored the message and before the dispatch, with no lock held.
  pub const SESSION_MESSAGE_ADMITTED: &str = "session_message.admitted";
  /// The chat cancel after each run's stop request, with no lock held.
  pub const CHAT_CANCEL_STOPPED: &str = "chat_cancel.stopped";
  /// A close-request recheck after its snapshot and before it tries to commit a close.
  pub const CLOSE_REQUESTS_CAPTURED: &str = "close_request.captured";
}

#[cfg(any(test, feature = "test-interleave"))]
pub mod interleave;

/// Run the test-only action held at `point` for `session_id`. Builds without the seam compile this to nothing.
#[cfg(any(test, feature = "test-interleave"))]
pub async fn checkpoint(point: &'static str, session_id: &str) {
  interleave::run(point, session_id).await;
}

/// Run the test-only action held at `point` for `session_id` inside the control lock.
#[cfg(any(test, feature = "test-interleave"))]
pub async fn checkpoint_locked(point: &'static str, session_id: &str, guard: &ControlGuard) {
  interleave::run_locked(point, session_id, guard).await;
}

/// Run the test-only action held at `point` for `session_id`. Builds without the seam compile this to nothing.
#[cfg(not(any(test, feature = "test-interleave")))]
#[inline(always)]
pub async fn checkpoint(_point: &'static str, _session_id: &str) {}

/// Run the test-only action held at `point` for `session_id` inside the control lock. Builds without the seam compile
/// this to nothing.
#[cfg(not(any(test, feature = "test-interleave")))]
#[inline(always)]
pub async fn checkpoint_locked(_point: &'static str, _session_id: &str, _guard: &ControlGuard) {}

/// The session archive behavior the metadata names.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ArchiveMode {
  /// The session's own completion decides and archives it, as the close flow has always done.
  #[serde(rename = "self")]
  SelfMode,
  /// The server archives the idle session once its TTL passes and `archive_gate::commit_gate` finds nothing to hold.
  #[serde(rename = "ttl")]
  Ttl,
}

impl ArchiveMode {
  /// The stored and configured string of the mode.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::SelfMode => "self",
      Self::Ttl => "ttl",
    }
  }

  /// Parse one stored or configured mode string.
  pub fn parse(value: &str) -> Option<Self> {
    match value {
      "self" => Some(Self::SelfMode),
      "ttl" => Some(Self::Ttl),
      _ => None,
    }
  }
}

/// The `session_archive:` config section. Unset, the TTL is seven days.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionArchiveConfig {
  /// Minutes after the last subtree activity at which the scanner may archive a `ttl` session.
  #[serde(default = "default_ttl_minutes")]
  pub ttl_minutes: u64,
}

impl Default for SessionArchiveConfig {
  fn default() -> Self {
    Self { ttl_minutes: default_ttl_minutes() }
  }
}

fn default_ttl_minutes() -> u64 {
  DEFAULT_TTL_MINUTES
}

impl SectionModel for SessionArchiveConfig {
  const KEY: &'static str = CONFIG_SECTION;
}

/// The registered `session_archive:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<SessionArchiveConfig>(&[])
}

/// The archive-policy metadata slot: both fields registered with the stored defaults.
pub fn metadata_slot() -> MetadataSlot {
  MetadataSlot {
    owner: OWNER,
    on: MetadataFile::Session,
    after: None,
    fields: vec![
      SlotField { name: MODE_FIELD, default: json!(ArchiveMode::SelfMode.as_str()) },
      SlotField { name: INBOUND_FIELD, default: Value::Null },
    ],
  }
}

/// Validate the slot fields a caller supplies, `Some(error)` on the first corrupt value.
pub fn validate_slot_values(values: &mut Map<String, Value>) -> Option<String> {
  if let Some(error) = validate_mode_value(values.get(MODE_FIELD)) {
    return Some(error);
  }
  if let Some(error) = validate_inbound_value(values.get(INBOUND_FIELD)) {
    return Some(error);
  }
  if values.get(MODE_FIELD).and_then(Value::as_str) == Some(ArchiveMode::Ttl.as_str())
    && !valid_inbound(values.get(INBOUND_FIELD))
  {
    return Some(format!("{INBOUND_FIELD} must be an RFC3339 datetime when {MODE_FIELD} is ttl"));
  }
  None
}

fn validate_mode_value(value: Option<&Value>) -> Option<String> {
  let value = value?;
  let Some(mode) = value.as_str() else {
    return Some(format!("{MODE_FIELD} must be \"self\" or \"ttl\""));
  };
  if ArchiveMode::parse(mode).is_none() {
    return Some(format!("{MODE_FIELD} must be \"self\" or \"ttl\""));
  }
  None
}

fn validate_inbound_value(value: Option<&Value>) -> Option<String> {
  let value = value?;
  if value.is_null() {
    return None;
  }
  let Some(text) = value.as_str() else {
    return Some(format!("{INBOUND_FIELD} must be an RFC3339 datetime or null"));
  };
  if UtcDateTime::parse(text).is_err() {
    return Some(format!("{INBOUND_FIELD} must be an RFC3339 datetime or null"));
  }
  None
}

fn valid_inbound(value: Option<&Value>) -> bool {
  value.and_then(Value::as_str).is_some_and(|text| UtcDateTime::parse(text).is_ok())
}

fn field_values(mode: ArchiveMode, inbound_at: Option<UtcDateTime>) -> Map<String, Value> {
  Map::from_iter([
    (MODE_FIELD.to_string(), json!(mode.as_str())),
    (INBOUND_FIELD.to_string(), inbound_at.map_or(Value::Null, |time| json!(time.to_str()))),
  ])
}

/// The creation slot values of one archive policy, checked as one group.
///
/// A TTL policy must begin with its first inbound time; the caller that observes the binding supplies it.
pub fn create_slot_values(
  mode: &str,
  inbound_at: Option<UtcDateTime>,
) -> StoreResult<Map<String, Value>> {
  let mode = parse_mode(mode)?;
  if mode == ArchiveMode::Ttl && inbound_at.is_none() {
    return Err(StoreError::invalid(format!(
      "{INBOUND_FIELD} must be present when {MODE_FIELD} is ttl"
    )));
  }
  Ok(field_values(mode, inbound_at))
}

fn parse_mode(mode: &str) -> StoreResult<ArchiveMode> {
  ArchiveMode::parse(mode)
    .ok_or_else(|| StoreError::invalid(format!("{MODE_FIELD} must be \"self\" or \"ttl\"")))
}

fn invalid_corrupt_value(session_id: &str, field: &str, value: &Value) -> StoreError {
  StoreError::new(format!("session {session_id} holds corrupt {field}: {value}"))
}

/// The session's archive mode. A session that a server-start reconcile covers and has not yet aligned has the
/// configured one.
pub fn mode_of(store: &Store, meta: &SessionMetadata) -> StoreResult<ArchiveMode> {
  match store.archive_alignment.unaligned_mode(meta) {
    Some(mode) => parse_mode(mode),
    None => stored_mode_of(meta),
  }
}

/// The archive mode the metadata stores, for a reader that holds no store.
pub fn stored_mode_of(meta: &SessionMetadata) -> StoreResult<ArchiveMode> {
  let Some(value) = meta.extra(MODE_FIELD) else {
    return Ok(ArchiveMode::SelfMode);
  };
  let Some(mode) = value.as_str() else {
    return Err(invalid_corrupt_value(&meta.id, MODE_FIELD, value));
  };
  ArchiveMode::parse(mode).ok_or_else(|| invalid_corrupt_value(&meta.id, MODE_FIELD, value))
}

/// Read the inbound archive timestamp from stored metadata. Null and absent both mean no observed inbound time;
/// a present corrupt value is a failure rather than a silent default.
pub fn inbound_at_of(meta: &SessionMetadata) -> StoreResult<Option<UtcDateTime>> {
  let Some(value) = meta.extra(INBOUND_FIELD) else {
    return Ok(None);
  };
  if value.is_null() {
    return Ok(None);
  }
  let Some(text) = value.as_str() else {
    return Err(invalid_corrupt_value(&meta.id, INBOUND_FIELD, value));
  };
  UtcDateTime::parse(text)
    .map(Some)
    .map_err(|_| invalid_corrupt_value(&meta.id, INBOUND_FIELD, value))
}

async fn completed_values(
  store: &Store,
  session_id: &str,
  mode: ArchiveMode,
  inbound_at: Option<UtcDateTime>,
) -> StoreResult<Map<String, Value>> {
  let meta = store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
  let inbound_at =
    inbound_at.or(inbound_at_of(&meta)?).or((mode == ArchiveMode::Ttl).then(UtcDateTime::now));
  let mut values = field_values(mode, inbound_at);
  if let Some(error) = validate_slot_values(&mut values) {
    return Err(StoreError::new(format!("archive policy fields failed validation: {error}")));
  }
  Ok(values)
}

/// Write the session's archive policy and validate the complete field group before the write. A TTL write that names
/// no inbound time keeps the stored one; when none exists, it starts the clock at the write.
pub async fn write_fields(
  store: &Store,
  session_id: &str,
  mode: &str,
  inbound_at: Option<UtcDateTime>,
) -> StoreResult<Option<SessionMetadata>> {
  let values = completed_values(store, session_id, parse_mode(mode)?, inbound_at).await?;
  store.update_slot_fields(session_id, OWNER, values).await
}

/// Write the session's archive policy under the tree-wide control lock, validating the complete field group before
/// the write. The fallback clock start is the write itself.
pub async fn write_fields_locked(
  store: &Store,
  guard: &ControlGuard,
  session_id: &str,
  mode: &str,
  inbound_at: Option<UtcDateTime>,
) -> StoreResult<Option<SessionMetadata>> {
  let values = completed_values(store, session_id, parse_mode(mode)?, inbound_at).await?;
  store.update_slot_fields_locked(guard, session_id, OWNER, values).await
}

/// Record one binding-observed inbound thread message time under the control lock. The session's current mode stays
/// unchanged, and a TTL session with no earlier inbound time starts its clock here.
pub async fn write_inbound_locked(
  store: &Store,
  guard: &ControlGuard,
  session_id: &str,
  inbound_at: UtcDateTime,
) -> StoreResult<Option<SessionMetadata>> {
  let meta = store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
  write_fields_locked(store, guard, session_id, mode_of(store, &meta)?.as_str(), Some(inbound_at))
    .await
}

fn run_end(run: &RunRecord) -> Option<UtcDateTime> {
  run.ended_at
}

/// The latest subtree activity the TTL clock reads: the latest run end and the latest recorded inbound thread time
/// over every subtree session, whichever is later.
pub async fn latest_activity(
  store: &Store,
  subtree: &[String],
) -> StoreResult<Option<UtcDateTime>> {
  let mut latest = None;
  for session_id in subtree {
    let meta = store.load_task_meta(session_id).await?;
    if let Some(inbound_at) = inbound_at_of(&meta)? {
      latest = Some(latest.map_or(inbound_at, |time: UtcDateTime| time.max(inbound_at)));
    }
    for run in store.list_run_records_sync(session_id)? {
      if let Some(ended_at) = run_end(&run) {
        latest = Some(latest.map_or(ended_at, |time: UtcDateTime| time.max(ended_at)));
      }
    }
  }
  Ok(latest)
}

/// The TTL deadline of one activity time, or a failure when the configured minutes cannot form a time duration.
pub fn deadline_after(activity: UtcDateTime, ttl_minutes: u64) -> StoreResult<UtcDateTime> {
  let minutes = i64::try_from(ttl_minutes).map_err(|_| {
    StoreError::new(format!(
      "session_archive.ttl_minutes {ttl_minutes} exceeds the time duration range"
    ))
  })?;
  Ok(UtcDateTime::from(activity.into_inner() + time::Duration::minutes(minutes)))
}

/// The configured TTL length when the archive is the scanner's, otherwise none.
pub fn ttl_minutes_for(features: &FeatureContext, scanner: bool) -> StoreResult<Option<u64>> {
  if !scanner {
    return Ok(None);
  }
  let config = features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
  Ok(Some(ttl_minutes(&config)))
}

/// The configured TTL length, read from the registered `session_archive` section.
pub fn ttl_minutes(config: &CharlieBotConfig) -> u64 {
  config.section::<SessionArchiveConfig>(CONFIG_SECTION).ttl_minutes
}

/// Register the slot, config section, and scanner service with the runtime tasks package.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.metadata_slot_with_validator(metadata_slot(), validate_slot_values)?;
  registry.config_section(section())?;
  Ok(())
}
