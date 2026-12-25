//! The taste store: an append-only JSONL precedent table at `$CHARLIEBOT_HOME/taste/rows.jsonl`.
//!
//! Two record kinds share the file. A `row` is one choice precedent. A `mark` covers a row with a memory entry or
//! retracts a misread row. The active view is derived on every read: a row is active when no row supersedes it and no
//! mark covers or retracts it. Derived state lives nowhere else, so a correction never rewrites evidence.
//!
//! Every writer appends under an exclusive `flock` on `<taste>/rows.lock`, so a concurrent backfill and daily run
//! assign distinct ids. This module is the only writer of `rows.jsonl`.

use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::fsutil::{self, ExclusiveLock};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The store file's name under the taste directory.
pub const ROWS_FILENAME: &str = "rows.jsonl";
/// The lock file guarding id assignment and appends.
const LOCK_FILENAME: &str = "rows.lock";

/// The index header, verbatim. Each line states one rule the reading agent follows. It names no domain, count or
/// date, so the segment's bytes change only when the set of active domains changes. A changed segment opens the next
/// turn of every open manager with an instructions-changed note, because the segment enters the hashed prompt blocks.
pub const INDEX_HEADER: &str = "Taste index: the user's choice precedents. Full rows: `charliebot taste query --domain <domain>`.\n\
Before you recommend an option to the user or make a choice yourself in a listed domain, read that domain's rows.\n\
Follow a row whose situation matches, and name its id with its gloss (Naming in `prompts/master.md`) \
beside the recommendation or in the reply.\n\
When the situation differs, state the difference.\n\
The approval boundary of each step stays as Action Boundaries in `prompts/master.md` set it.";

/// The taste store's directory under the profile home (`<home>/taste`).
pub fn taste_dir(home: &Path) -> PathBuf {
  home.join("taste")
}

/// One invalid field of a record, naming the field as the record schema spells it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
  pub field: String,
  pub detail: String,
}

impl FieldError {
  fn new(field: impl Into<String>, detail: impl Into<String>) -> Self {
    Self { field: field.into(), detail: detail.into() }
  }
}

impl Display for FieldError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    write!(formatter, "{}: {}", self.field, self.detail)
  }
}

impl std::error::Error for FieldError {}

/// What a row records about the user's decision: picking among options, or rejecting a working result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
  Choice,
  Rejection,
}

impl RowKind {
  fn as_str(self) -> &'static str {
    match self {
      Self::Choice => "choice",
      Self::Rejection => "rejection",
    }
  }

  fn parse(value: &str) -> Result<Self, String> {
    match value {
      "choice" => Ok(Self::Choice),
      "rejection" => Ok(Self::Rejection),
      other => Err(format!("expected \"choice\" or \"rejection\", got {other:?}")),
    }
  }
}

/// The chat event or plan version a row came from. Exactly one reference kind is present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceRef {
  Event(String),
  PlanVersion(String),
}

/// A row's provenance: the session, its link, and the event or plan version inside it. A row that comes
/// from one comment of a numbered comment batch carries that comment's number in `comment_item`. Rows from
/// other sources carry none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
  pub session_id: String,
  pub url: String,
  pub reference: SourceRef,
  pub comment_item: Option<u64>,
}

/// One choice precedent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
  pub id: String,
  pub decided_at: String,
  pub domain: String,
  pub kind: RowKind,
  pub situation: String,
  pub options: Vec<String>,
  pub recommended: Option<String>,
  pub chosen: String,
  pub reason: String,
  pub source: Source,
  pub supersedes: Option<String>,
}

/// How a mark takes a row out of the active view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkStatus {
  /// The row's precedent is now covered by a memory entry.
  Covered(String),
  /// The row read its source wrong and is withdrawn.
  Retracted(String),
}

/// One mark on a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
  pub row: String,
  pub status: MarkStatus,
}

/// One record of the append-only file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
  Row(Box<Row>),
  Mark(Mark),
}

/// A row's effective status in the store. The payload names the covering entry, the replacing row, or the retraction
/// reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowStatus {
  Active,
  Covered(String),
  Superseded(String),
  Retracted(String),
}

/// A covered row with the entry that covers it.
pub type CoveredRow<'a> = (&'a Row, String);

/// The loaded store: every record, in file order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Store {
  pub records: Vec<Record>,
}

impl Store {
  /// Every row record, in file order.
  pub fn rows(&self) -> impl Iterator<Item = &Row> {
    self.records.iter().filter_map(|record| match record {
      Record::Row(row) => Some(row.as_ref()),
      Record::Mark(_) => None,
    })
  }

  /// The row with `id`, or `None` for an id no row carries.
  pub fn row(&self, id: &str) -> Option<&Row> {
    self.rows().find(|row| row.id == id)
  }

  /// The effective status of the row `id`, or `None` when no row carries it. A retraction outranks a cover, and a
  /// cover outranks a supersession, so the status names the strongest reason the row left the active view.
  pub fn status(&self, id: &str) -> Option<RowStatus> {
    let row = self.row(id)?;
    let marks: Vec<&MarkStatus> = self
      .records
      .iter()
      .filter_map(|record| match record {
        Record::Mark(mark) if mark.row == row.id => Some(&mark.status),
        Record::Mark(_) | Record::Row(_) => None,
      })
      .collect();
    let retraction = marks.iter().find_map(|status| match status {
      MarkStatus::Retracted(reason) => Some(reason.clone()),
      MarkStatus::Covered(_) => None,
    });
    if let Some(reason) = retraction {
      return Some(RowStatus::Retracted(reason));
    }
    let cover = marks.iter().find_map(|status| match status {
      MarkStatus::Covered(entry) => Some(entry.clone()),
      MarkStatus::Retracted(_) => None,
    });
    if let Some(entry) = cover {
      return Some(RowStatus::Covered(entry));
    }
    if let Some(newer) =
      self.rows().find(|newer| newer.supersedes.as_deref() == Some(row.id.as_str()))
    {
      return Some(RowStatus::Superseded(newer.id.clone()));
    }
    Some(RowStatus::Active)
  }

  /// The rows a later row supersedes and the rows a mark covers or retracts.
  fn inactive_ids(&self) -> BTreeSet<&str> {
    let mut inactive = BTreeSet::new();
    for row in self.rows() {
      if let Some(target) = row.supersedes.as_deref() {
        inactive.insert(target);
      }
    }
    for record in &self.records {
      if let Record::Mark(mark) = record {
        inactive.insert(mark.row.as_str());
      }
    }
    inactive
  }

  /// The rows with no superseding row and no mark, in file order.
  pub fn active_rows(&self) -> Vec<&Row> {
    let inactive = self.inactive_ids();
    self.rows().filter(|row| !inactive.contains(row.id.as_str())).collect()
  }

  /// The domains that hold at least one active row, sorted.
  pub fn active_domains(&self) -> BTreeSet<String> {
    self.active_rows().iter().map(|row| row.domain.clone()).collect()
  }

  /// The segment a run's instructions receive. Empty when no domain has an active row.
  pub fn index_text(&self) -> String {
    let domains = self.active_domains();
    if domains.is_empty() {
      return String::new();
    }
    let mut text = String::from(INDEX_HEADER);
    for domain in domains {
      text.push('\n');
      text.push_str(&domain);
    }
    text
  }

  /// The active rows of `domain` and its covered rows, each with its covering entry, each group by numeric id. It fails
  /// for a domain that holds neither, listing the domains that hold either.
  pub fn query_domain(&self, domain: &str) -> Result<(Vec<&Row>, Vec<CoveredRow<'_>>), String> {
    let mut active = self.active_rows();
    let mut covered = self.covered_rows();
    let known: BTreeSet<&str> = active
      .iter()
      .copied()
      .chain(covered.iter().map(|(row, _)| *row))
      .map(|row| row.domain.as_str())
      .collect();
    if !known.contains(domain) {
      return Err(unknown_domain(domain, known));
    }
    active.retain(|row| row.domain == domain);
    covered.retain(|(row, _)| row.domain == domain);
    active.sort_by_key(|row| id_number(row));
    covered.sort_by_key(|(row, _)| id_number(row));
    Ok((active, covered))
  }

  /// The rows whose status is covered and that no later row supersedes, in file order, each with its covering entry.
  fn covered_rows(&self) -> Vec<CoveredRow<'_>> {
    let superseded: BTreeSet<&str> =
      self.rows().filter_map(|row| row.supersedes.as_deref()).collect();
    self
      .rows()
      .filter(|row| !superseded.contains(row.id.as_str()))
      .filter_map(|row| match self.status(&row.id) {
        Some(RowStatus::Covered(entry)) => Some((row, entry)),
        _ => None,
      })
      .collect()
  }

  /// The ids a retraction mark withdraws.
  fn retracted_ids(&self) -> BTreeSet<&str> {
    self
      .records
      .iter()
      .filter_map(|record| match record {
        Record::Mark(Mark { row, status: MarkStatus::Retracted(_) }) => Some(row.as_str()),
        Record::Mark(_) | Record::Row(_) => None,
      })
      .collect()
  }

  /// The rows of `domain` that were active at `moment`: decided earlier, and no superseding row decided by then.
  ///
  /// This is the replay's as-of view. A cover carries no decision time, so a covered row stays in the view. A retracted
  /// row read its source wrong, so no moment makes it a precedent. The view leaves it out. The caller excludes the
  /// held-out row by its own decision time.
  pub fn rows_as_of(&self, domain: &str, moment: OffsetDateTime) -> Vec<&Row> {
    let decided_before = |row: &Row| {
      OffsetDateTime::parse(&row.decided_at, &Rfc3339).is_ok_and(|decided| decided < moment)
    };
    let superseded_by_then: BTreeSet<&str> = self
      .rows()
      .filter(|row| decided_before(row))
      .filter_map(|row| row.supersedes.as_deref())
      .collect();
    let retracted = self.retracted_ids();
    self
      .rows()
      .filter(|row| row.domain == domain)
      .filter(|row| decided_before(row))
      .filter(|row| !superseded_by_then.contains(row.id.as_str()))
      .filter(|row| !retracted.contains(row.id.as_str()))
      .collect()
  }
}

/// The number of a stored row's `T<n>` id.
fn id_number(row: &Row) -> Option<u64> {
  row.id.strip_prefix('T').and_then(|number| number.parse().ok())
}

fn unknown_domain(domain: &str, known: BTreeSet<&str>) -> String {
  let known: Vec<&str> = known.into_iter().collect();
  let listing = if known.is_empty() { "none".to_string() } else { known.join(", ") };
  format!("unknown domain: {domain} (known domains: {listing})")
}

/// The store at `taste_dir`. A missing store file is an empty store. A malformed line fails with its number.
pub fn load_store(taste_dir: &Path) -> anyhow::Result<Store> {
  let path = taste_dir.join(ROWS_FILENAME);
  let file = match File::open(&path) {
    Ok(file) => file,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Store::default()),
    Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
  };
  let mut store = Store::default();
  let mut ids = BTreeSet::new();
  let indexed_lines = BufReader::new(file).lines().enumerate();
  for (index, line) in indexed_lines {
    let number = index + 1;
    let line = line.with_context(|| format!("read {}:{number}", path.display()))?;
    if line.trim().is_empty() {
      continue;
    }
    let value: Value = serde_json::from_str(&line)
      .with_context(|| format!("{}:{number}: invalid JSON", path.display()))?;
    let record = parse_record(&value)
      .map_err(|error| anyhow::anyhow!("{}:{number}: {error}", path.display()))?;
    if let Record::Row(row) = &record
      && !ids.insert(row.id.clone())
    {
      bail!("{}:{number}: duplicate row id {}", path.display(), row.id);
    }
    store.records.push(record);
  }
  Ok(store)
}

/// One stored record parsed from its JSON value. Every field the reader names is validated; a field it does not name is
/// read past, since a newer release may write one and a rolled-back reader must still load the store.
pub fn parse_record(value: &Value) -> Result<Record, FieldError> {
  let object =
    value.as_object().ok_or_else(|| FieldError::new("record", "expected a JSON object"))?;
  match object.get("type").and_then(Value::as_str) {
    Some("row") => Ok(Record::Row(Box::new(parse_stored_row(object)?))),
    Some("mark") => Ok(Record::Mark(parse_mark(object)?)),
    Some(other) => {
      Err(FieldError::new("type", format!("expected \"row\" or \"mark\", got {other:?}")))
    }
    None => Err(FieldError::new("type", "expected \"row\" or \"mark\"")),
  }
}

/// A row as `taste add` receives it, parsed. Its id is absent because the CLI assigns one under the lock, and `type`
/// may be absent because the verb takes only rows.
fn parse_input_row(value: &Value) -> Result<Row, FieldError> {
  let object =
    value.as_object().ok_or_else(|| FieldError::new("record", "expected a JSON object"))?;
  match object.get("type") {
    None => {}
    Some(Value::String(text)) if text == "row" => {}
    Some(Value::String(_)) => {
      return Err(FieldError::new("type", "taste add takes a row, not a mark"));
    }
    Some(other) => return Err(FieldError::new("type", format!("expected \"row\", got {other}"))),
  }
  reject_unknown(object, ROW_FIELDS)?;
  if let Some(source) = object.get("source").and_then(Value::as_object) {
    reject_unknown(source, SOURCE_FIELDS)
      .map_err(|error| source_error(&error.field, error.detail))?;
  }
  if object.contains_key("id") {
    return Err(FieldError::new("id", "assigned by `charliebot taste add`; omit it"));
  }
  parse_row_body(object)
}

/// A row parsed from its stored object, with the id the CLI assigned.
fn parse_stored_row(object: &Map<String, Value>) -> Result<Row, FieldError> {
  let id = required_string(object, "id")?;
  if id.strip_prefix('T').and_then(|number| number.parse::<u64>().ok()).is_none() {
    return Err(FieldError::new("id", format!("expected T<n>, got {id:?}")));
  }
  let mut row = parse_row_body(object)?;
  row.id = id;
  Ok(row)
}

const ROW_FIELDS: &[&str] = &[
  "type",
  "id",
  "decided_at",
  "domain",
  "kind",
  "situation",
  "options",
  "recommended",
  "chosen",
  "reason",
  "source",
  "supersedes",
];

const SOURCE_FIELDS: &[&str] = &["session_id", "url", "event_id", "plan_version", "comment_item"];

/// The row parsed from a record's content fields. The returned row has no id.
fn parse_row_body(object: &Map<String, Value>) -> Result<Row, FieldError> {
  let decided_at = required_string(object, "decided_at")?;
  OffsetDateTime::parse(&decided_at, &Rfc3339).map_err(|error| {
    FieldError::new("decided_at", format!("not an RFC 3339 timestamp: {error}"))
  })?;
  let domain = required_string(object, "domain")?;
  validate_domain(&domain)?;
  let kind_text = required_string(object, "kind")?;
  let kind = RowKind::parse(&kind_text).map_err(|detail| FieldError::new("kind", detail))?;
  let situation = required_string(object, "situation")?;
  let options = parse_options(object.get("options"))?;
  let recommended = parse_optional_string(object.get("recommended"), "recommended")?;
  let chosen = required_string(object, "chosen")?;
  let reason = required_string(object, "reason")?;
  let source = parse_source(object.get("source"))?;
  let supersedes = parse_optional_string(object.get("supersedes"), "supersedes")?;
  Ok(Row {
    id: String::new(),
    decided_at,
    domain,
    kind,
    situation,
    options,
    recommended,
    chosen,
    reason,
    source,
    supersedes,
  })
}

fn parse_mark(object: &Map<String, Value>) -> Result<Mark, FieldError> {
  let row = required_string(object, "row")?;
  let status = required_string(object, "status")?;
  match status.as_str() {
    "covered" => {
      if object.contains_key("reason") {
        return Err(FieldError::new("reason", "a covered mark carries no reason"));
      }
      Ok(Mark { row, status: MarkStatus::Covered(required_string(object, "entry")?) })
    }
    "retracted" => {
      if object.contains_key("entry") {
        return Err(FieldError::new("entry", "a retracted mark names no entry"));
      }
      Ok(Mark { row, status: MarkStatus::Retracted(required_string(object, "reason")?) })
    }
    other => Err(FieldError::new(
      "status",
      format!("expected \"covered\" or \"retracted\", got {other:?}"),
    )),
  }
}

fn reject_unknown(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), FieldError> {
  for key in object.keys() {
    if !allowed.contains(&key.as_str()) {
      return Err(FieldError::new(key.clone(), "unknown field"));
    }
  }
  Ok(())
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, FieldError> {
  match object.get(field) {
    Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
    Some(Value::String(_)) => Err(FieldError::new(field, "expected a non-empty string")),
    Some(_) => Err(FieldError::new(field, "expected a string")),
    None => Err(FieldError::new(field, "missing field")),
  }
}

fn parse_optional_string(value: Option<&Value>, field: &str) -> Result<Option<String>, FieldError> {
  match value {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
    Some(Value::String(_)) => Err(FieldError::new(field, "expected a non-empty string or null")),
    Some(_) => Err(FieldError::new(field, "expected a string or null")),
  }
}

fn parse_options(value: Option<&Value>) -> Result<Vec<String>, FieldError> {
  let Some(value) = value else { return Ok(Vec::new()) };
  let items =
    value.as_array().ok_or_else(|| FieldError::new("options", "expected an array of strings"))?;
  items
    .iter()
    .enumerate()
    .map(|(index, item)| match item {
      Value::String(text) if !text.trim().is_empty() => Ok(text.clone()),
      Value::String(_) => {
        Err(FieldError::new(format!("options[{index}]"), "expected a non-empty string"))
      }
      _ => Err(FieldError::new(format!("options[{index}]"), "expected a string")),
    })
    .collect()
}

/// One invalid field inside `source`, named with its parent so a reader sees where it sits.
fn source_error(field: impl Display, detail: impl Into<String>) -> FieldError {
  FieldError::new(format!("source.{field}"), detail)
}

fn parse_source(value: Option<&Value>) -> Result<Source, FieldError> {
  let object = value
    .and_then(Value::as_object)
    .ok_or_else(|| FieldError::new("source", "expected an object"))?;
  let session_id = required_string(object, "session_id")
    .map_err(|error| source_error(&error.field, error.detail))?;
  let url =
    required_string(object, "url").map_err(|error| source_error(&error.field, error.detail))?;
  let event_id = optional_reference(object, "event_id")?;
  let plan_version = optional_reference(object, "plan_version")?;
  let comment_item = optional_comment_item(object)?;
  let reference = match (event_id, plan_version) {
    (Some(event_id), None) => SourceRef::Event(event_id),
    (None, Some(plan_version)) => SourceRef::PlanVersion(plan_version),
    (Some(_), Some(_)) => {
      return Err(source_error(
        "event_id",
        "exactly one of event_id or plan_version belongs in a source",
      ));
    }
    (None, None) => {
      return Err(source_error("event_id", "a source names event_id or plan_version"));
    }
  };
  Ok(Source { session_id, url, reference, comment_item })
}

fn optional_reference(
  object: &Map<String, Value>,
  field: &str,
) -> Result<Option<String>, FieldError> {
  match object.get(field) {
    None => Ok(None),
    Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
    Some(Value::String(_)) => Err(source_error(field, "expected a non-empty string")),
    Some(_) => Err(source_error(field, "expected a string")),
  }
}

fn optional_comment_item(object: &Map<String, Value>) -> Result<Option<u64>, FieldError> {
  match object.get("comment_item") {
    None | Some(Value::Null) => Ok(None),
    Some(Value::Number(number)) => number
      .as_u64()
      .map(Some)
      .ok_or_else(|| source_error("comment_item", "expected a non-negative whole number")),
    Some(_) => Err(source_error("comment_item", "expected a number")),
  }
}

fn validate_domain(domain: &str) -> Result<(), FieldError> {
  if domain.chars().any(char::is_whitespace) {
    return Err(FieldError::new("domain", "domain names carry no whitespace"));
  }
  let parts: Vec<&str> = domain.split('/').collect();
  if parts.len() != 2 || parts.iter().any(|part| part.is_empty()) {
    return Err(FieldError::new("domain", "expected <area>/<topic>, such as work/code-review"));
  }
  Ok(())
}

/// The value of one JSONL line holding a row, with fields in the schema's order.
pub fn row_value(row: &Row) -> Value {
  let mut source = Map::new();
  source.insert("session_id".to_string(), json!(row.source.session_id));
  source.insert("url".to_string(), json!(row.source.url));
  match &row.source.reference {
    SourceRef::Event(event_id) => {
      source.insert("event_id".to_string(), json!(event_id));
    }
    SourceRef::PlanVersion(plan_version) => {
      source.insert("plan_version".to_string(), json!(plan_version));
    }
  }
  source.insert("comment_item".to_string(), json!(row.source.comment_item));
  let mut value = Map::new();
  value.insert("type".to_string(), json!("row"));
  value.insert("id".to_string(), json!(row.id));
  value.insert("decided_at".to_string(), json!(row.decided_at));
  value.insert("domain".to_string(), json!(row.domain));
  value.insert("kind".to_string(), json!(row.kind.as_str()));
  value.insert("situation".to_string(), json!(row.situation));
  value.insert("options".to_string(), json!(row.options));
  value.insert("recommended".to_string(), json!(row.recommended));
  value.insert("chosen".to_string(), json!(row.chosen));
  value.insert("reason".to_string(), json!(row.reason));
  value.insert("source".to_string(), Value::Object(source));
  value.insert("supersedes".to_string(), json!(row.supersedes));
  Value::Object(value)
}

/// The value of one JSONL line holding a mark.
pub fn mark_value(mark: &Mark) -> Value {
  let mut value = Map::new();
  value.insert("type".to_string(), json!("mark"));
  value.insert("row".to_string(), json!(mark.row));
  match &mark.status {
    MarkStatus::Covered(entry) => {
      value.insert("status".to_string(), json!("covered"));
      value.insert("entry".to_string(), json!(entry));
    }
    MarkStatus::Retracted(reason) => {
      value.insert("status".to_string(), json!("retracted"));
      value.insert("reason".to_string(), json!(reason));
    }
  }
  Value::Object(value)
}

/// The id assigned to a row appended from its JSON value under the store lock, from the next `T<n>`.
///
/// The call refuses a row whose source reference, comment item and `chosen` repeat an existing row that is not
/// retracted, naming that row, and a row whose `supersedes` names no existing row. A retracted row read its
/// source wrong, so the corrected row of the same decision lands with the next id. Two comment items of one
/// source event are separate decisions, so their rows both land even when they choose the same text. An item
/// number never equals an absent one, so a row that now records its item can land beside an older row of the
/// same event that records none.
pub fn add_row(taste_dir: &Path, value: &Value) -> anyhow::Result<String> {
  let mut row = parse_input_row(value)?;
  ensure_dir(taste_dir)?;
  let _lock = lock_store(taste_dir)?;
  let store = load_store(taste_dir)?;
  if let Some(supersedes) = row.supersedes.as_deref()
    && store.row(supersedes).is_none()
  {
    return Err(FieldError::new("supersedes", format!("no row {supersedes} in the store")).into());
  }
  let retracted = store.retracted_ids();
  if let Some(existing) = store
    .rows()
    .find(|existing| !retracted.contains(existing.id.as_str()) && duplicates(existing, &row))
  {
    let reference = match &row.source.reference {
      SourceRef::Event(event_id) => format!("event {event_id}"),
      SourceRef::PlanVersion(plan_version) => format!("plan version {plan_version}"),
    };
    bail!(
      "duplicate of {}: session {} {reference} already chose {:?}",
      existing.id,
      row.source.session_id,
      row.chosen
    );
  }
  row.id = next_id(&store);
  append_record(taste_dir, &row_value(&row))?;
  Ok(row.id)
}

/// The append of a mark that takes `row_id` out of the active view.
pub fn add_mark(taste_dir: &Path, row_id: &str, status: MarkStatus) -> anyhow::Result<()> {
  ensure_dir(taste_dir)?;
  let _lock = lock_store(taste_dir)?;
  let store = load_store(taste_dir)?;
  let row = store.row(row_id).ok_or_else(|| anyhow::anyhow!("no row {row_id} in the store"))?;
  if store.active_rows().iter().all(|active| active.id != row.id) {
    bail!("{row_id} is not active; a mark takes an active row out of the view");
  }
  append_record(taste_dir, &mark_value(&Mark { row: row_id.to_string(), status }))?;
  Ok(())
}

fn duplicates(existing: &Row, row: &Row) -> bool {
  if existing.chosen != row.chosen
    || existing.source.session_id != row.source.session_id
    || existing.source.comment_item != row.source.comment_item
  {
    return false;
  }
  match (&existing.source.reference, &row.source.reference) {
    (SourceRef::Event(left), SourceRef::Event(right)) => left == right,
    (SourceRef::PlanVersion(left), SourceRef::PlanVersion(right)) => left == right,
    (SourceRef::Event(_), SourceRef::PlanVersion(_))
    | (SourceRef::PlanVersion(_), SourceRef::Event(_)) => false,
  }
}

fn next_id(store: &Store) -> String {
  let highest = store
    .rows()
    .filter_map(|row| row.id.strip_prefix('T').and_then(|number| number.parse::<u64>().ok()))
    .max()
    .unwrap_or(0);
  format!("T{}", highest + 1)
}

fn ensure_dir(taste_dir: &Path) -> anyhow::Result<()> {
  fs::create_dir_all(taste_dir).with_context(|| format!("create {}", taste_dir.display()))
}

fn append_record(taste_dir: &Path, value: &Value) -> anyhow::Result<()> {
  let path = taste_dir.join(ROWS_FILENAME);
  let mut line = serde_json::to_string(value)?;
  line.push('\n');
  fsutil::append_line(&path, line.as_bytes(), 0o666)
    .with_context(|| format!("append to {}", path.display()))
    .map(|_| ())
}

/// The exclusive store lock, held by the caller until its write ends.
fn lock_store(taste_dir: &Path) -> anyhow::Result<ExclusiveLock> {
  let path = taste_dir.join(LOCK_FILENAME);
  fsutil::lock_exclusive(&path).with_context(|| format!("lock {}", path.display()))
}

#[cfg(test)]
mod tests;
