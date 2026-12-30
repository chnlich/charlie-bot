//! A web session's status: the improvement mark and the Goal, Remaining, Now and Waiting on you items
//! that `charliebot web status` sets and reads. A set stores the items its JSON object names, records one `web_status`
//! event and tells every ancestor page. A set refuses a Waiting on you item until a cold read of it is recorded, a
//! kept item until a `settle` cold read of the turn's record follows the turn's last input, and a Remaining list
//! that needs its read until a `remaining` cold read follows the turn's last input. A read lists the open
//! descendants whose status holds Waiting on you items and the open children that hold a Now.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::time::Instant;

use axum::http::StatusCode;
use charliebot_compat::extract::{EXTRA_FORBIDDEN, FIELD_REQUIRED};
use charliebot_compat::file_urls;
use charliebot_compat::file_urls::ScanContext;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::event_types::{
  BACKEND_LABEL, COLD_READ_CHECK, WEB_STATUS, WEB_STATUS_CHANGED, WEB_STATUS_CONFIRMED,
};
use charliebot_core::str_methods;
use charliebot_core::text_repr::{JsonStyle, json_dumps};
use charliebot_services::FeatureContext;
use charliebot_services::thread_origin::platform_of;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, UtcDateTime};
use charliebot_store::{ClickRecord, SESSION_NOT_FOUND_DETAIL, Store, live_append};
use charliebot_tasks::{cold_read, reader_vocabulary, session_turn};
use charliebot_user_text_checks as user_text_checks;
use serde_json::{Map, Value, json};

use crate::ask_rounds::{self, AskLog};
use crate::audit;
use crate::cold_read_record;
use crate::cold_read_record::CheckRecord;
use crate::decision_link;
use crate::login_wait;
use crate::metadata::WaitingItem;
use crate::now_rounds;
use crate::plan_close_rounds;
use crate::plan_links::{self, PlanLinks};
use crate::read_timing::ReadTiming;
use crate::remaining_reminder;
use crate::remaining_rounds;
use crate::reply;
pub use crate::reply::WebReplyError;
use crate::reply_history;
use crate::reply_shared::ITEM_SHA256;
use crate::shorthand_gloss;
use crate::status_patch::StatusPatch;
use crate::status_record::{
  GOAL_FIELD, KEEP_IMPROVING, NOW_FIELD, QUOTA_PACED, REMAINING_FIELD, REMAINING_SHA256,
  UPDATED_AT_FIELD, WAITING_FIELD, WebStatus, effective_waiting, shown_since,
};
use crate::waiting_id;
use crate::waiting_kind;
use crate::waiting_kind::Judgement;

pub(crate) mod archived;
mod click_marks;
mod confirmation;
mod derived_waiting;
mod isolation;
mod item_identity;
pub(crate) mod open_items;
pub(crate) mod page_answer;
mod prepared;
pub(super) mod seed;
mod stored;
use prepared::PreparedStatus;

use self::item_identity::{assign_since, refuse_scattered_additions};
use self::stored::{STATUS_FIELD, StatusDescendant, payload_of, stored_status};

pub use self::stored::OWNER;
pub use charliebot_services::hooks::OpenWaitingRow as OpenWaitingItem;
pub(crate) use confirmation::notify_pages;

/// The status items in the order a set lists them and the status line names them.
const ITEMS: [&str; 6] =
  [GOAL_FIELD, NOW_FIELD, WAITING_FIELD, REMAINING_FIELD, KEEP_IMPROVING, QUOTA_PACED];

/// The label of each item in the event's content.
fn label(item: &str) -> &'static str {
  match item {
    GOAL_FIELD => "Goal",
    NOW_FIELD => "Now",
    REMAINING_FIELD => "Remaining",
    KEEP_IMPROVING => "Keep improving",
    QUOTA_PACED => "Quota paced",
    _ => "Waiting on you",
  }
}

/// The validation messages a status file can break, as the `StatusPatch` and `WaitingItem` readers raise them.
const MUST_NOT_BE_BLANK: &str = "Value error, must not be blank";
const NOT_A_STRING: &str = "Input should be a valid string";
const NOT_A_LIST: &str = "Input should be a valid list";
const NOT_A_WAITING_ITEM: &str = "Input should be a valid dictionary or instance of WaitingItem";
const NOW_BUDGET_CHARS: usize = 200;
/// The item fields that only the server writes; a set file carries neither.
const SERVER_WRITTEN_ITEM_FIELDS: [&str; 2] = ["since", "since_exact"];
/// The message a since field that is not a datetime raises.
const NOT_A_DATETIME: &str = "Input should be a valid datetime";
/// The message a since_exact field that is not a boolean raises.
const NOT_A_BOOLEAN: &str = "Input should be a valid boolean";

/// One validation failure: the location the reader reports (`waiting.0.text`) and its message.
struct Problem {
  loc: String,
  msg: &'static str,
}

/// Whether the session stores a Waiting on you item that no done or reply click answered. The sidebar's waiting flag
/// and the Status view's checkboxes read this one rule: an item is answered when its done or reply click names its id,
/// and an edit to the item itself gives it a new id, so the click no longer names it. A click with another button marks
/// the item sent, not answered. An unreadable status is the failure this package raises for it.
pub(crate) fn has_unanswered_waiting(
  store: &Store,
  meta: &SessionMetadata,
) -> anyhow::Result<bool> {
  let status = stored_status(meta).map_err(stored::failure)?;
  let Some(status) = status.filter(|status| !status.waiting.is_empty()) else {
    return Ok(false);
  };
  // Clicks are retained only while their item stays on the list and reset at clone start, so a waiting item needs the
  // exact click fold since that boundary. A session with no waiting items costs no history read.
  let clicked = store.status_clicked(&meta.id)?;
  Ok(login_wait::sidebar_unanswered(&status.waiting, &clicked))
}

/// The patch that the JSON `text` holds. A refusal is a 422 whose detail an agent reads.
pub fn parse_patch(text: &str) -> Result<StatusPatch, WebReplyError> {
  let raw: Value = serde_json::from_str(text).map_err(|error| {
    WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("Status file is not JSON: {error}"),
    )
  })?;
  let Value::Object(fields) = raw else {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "Status file is not a JSON object",
    ));
  };
  refuse_server_fields(&fields)?;
  let mut problems = Vec::new();
  // The fields validate in declaration order, each with its nested errors, then the object's extra keys.
  let goal = fields.get(GOAL_FIELD).map(|value| nullable_goal(value, &mut problems));
  let now = fields.get(NOW_FIELD).map(|value| nullable_text(value, NOW_FIELD, &mut problems));
  let waiting = fields.get(WAITING_FIELD).map(|value| waiting_items(value, &mut problems));
  let remaining = fields.get(REMAINING_FIELD).map(|value| remaining_items(value, &mut problems));
  let mut mark = |name: &str| {
    fields.get(name).and_then(|value| {
      if !value.is_boolean() {
        problems.push(Problem { loc: name.to_string(), msg: "expected a boolean" });
      }
      value.as_bool()
    })
  };
  let keep_improving = mark(KEEP_IMPROVING);
  let quota_paced = mark(QUOTA_PACED);
  let extra_keys = fields.keys().filter(|key| !ITEMS.contains(&key.as_str()));
  for key in extra_keys {
    problems.push(Problem { loc: key.clone(), msg: EXTRA_FORBIDDEN });
  }
  if !problems.is_empty() {
    let summary = problems
      .iter()
      .map(|problem| format!("{}: {}", problem.loc, problem.msg))
      .collect::<Vec<_>>();
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("Status file is invalid: {}", summary.join("; ")),
    ));
  }
  let patch = StatusPatch { goal, now, waiting, remaining, keep_improving, quota_paced };
  if patch.named().is_empty() {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "Status file names no item: give goal, now, waiting, remaining, keep_improving or quota_paced",
    ));
  }
  if let Some(items) = &patch.waiting {
    waiting_id::refuse_duplicate_items(items)?;
    waiting_kind::refuse_non_user_only(items)?;
    waiting_kind::refuse_bad_read_links(items)?;
  }
  if let Some(items) = &patch.remaining {
    remaining_rounds::refuse_long_items(items)?;
  }
  Ok(patch)
}

/// Refuse a set file that names a field only the server writes: a waiting item's `since` or `since_exact`. Only a list
/// `waiting` is examined, and only its object items.
fn refuse_server_fields(fields: &Map<String, Value>) -> Result<(), WebReplyError> {
  let Some(Value::Array(waiting)) = fields.get(WAITING_FIELD) else {
    return Ok(());
  };
  for raw_item in waiting {
    let Value::Object(item) = raw_item else { continue };
    let written: Vec<&str> =
      SERVER_WRITTEN_ITEM_FIELDS.iter().copied().filter(|name| item.contains_key(*name)).collect();
    if !written.is_empty() {
      return Err(WebReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
          "Waiting item fields {} are written by the server; remove them from the file",
          written.join(", ")
        ),
      ));
    }
  }
  Ok(())
}

/// The status as the API and the CLI return it, with each waiting item's start time, item id and shown time filled in.
fn status_payload(status: &WebStatus) -> Value {
  let mut payload = payload_of(status);
  payload[WAITING_FIELD] = effective_waiting(status)
    .iter()
    .map(|item| {
      let mut value = serde_json::to_value(item).expect("waiting items serialize to JSON");
      value["item_id"] = json!(waiting_id::item_id(item));
      value["shown_since"] = json!(shown_since(item, status.confirmed_at).to_str());
      value
    })
    .collect();
  payload
}

/// Refuse `items` when any of their links names an older version of a registered plan or a closed plan, before the
/// cold read runs; return the lookup the since pairing then uses.
fn require_current_plan_links(
  features: &FeatureContext,
  items: &[WaitingItem],
  scan_context: &ScanContext,
) -> Result<PlanLinks, WebReplyError> {
  let read_plans = features.hooks.plan_registry_reader().map_err(WebReplyError::Failed)?;
  let mut links = PlanLinks::new(sessions_dir_in(&scan_context.charliebot_home), read_plans);
  let stale = links.stale_links(items, scan_context)?;
  if !stale.is_empty() {
    return Err(WebReplyError::refused(StatusCode::CONFLICT, plan_links::stale_detail(&stale)));
  }
  Ok(links)
}

/// One `WaitingItem` parsed with the `item` model's refusal.
pub fn parse_item(raw: &Value) -> Result<WaitingItem, WebReplyError> {
  let mut problems = Vec::new();
  let item = waiting_item(raw, "", &mut problems);
  if !problems.is_empty() {
    let summary = problems
      .iter()
      .map(|problem| format!("{}: {}", problem.loc, problem.msg))
      .collect::<Vec<_>>();
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("Waiting item is invalid: {}", summary.join("; ")),
    ));
  }
  Ok(item.expect("a valid waiting item has text"))
}

/// The item payload the digest covers: JSON with the keys sorted and non-ASCII text literal.
const ITEM_DIGEST_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: true,
  item_separator: ", ",
  key_separator: ": ",
  indent: None,
};

/// Add each item's click marks to the status payload: `answered` for its done or reply click, `sent` for its click
/// record unless that record is a done click.
fn status_payload_with_clicked(status: &WebStatus, clicked: &[ClickRecord]) -> Value {
  let mut payload = status_payload(status);
  let waiting = payload[WAITING_FIELD].as_array_mut().expect("a status payload has a waiting list");
  for item in waiting.iter_mut() {
    click_marks::set_marks(item, clicked);
  }
  payload
}

/// `status.item_sha256`: the SHA-256 that names an item as it stands, its three fields and then the bytes of the host
/// file its link names, when that path is a file. A link to a missing path or to a directory adds no bytes.
pub(crate) fn item_sha256(item: &WaitingItem) -> Result<String, WebReplyError> {
  let payload = json!({"text": &item.text, "context": &item.context, "link": &item.link});
  let mut bytes = json_dumps(&payload, &ITEM_DIGEST_JSON).into_bytes();
  let host_path = file_urls::host_file(item.link.as_deref()).map_err(anyhow::Error::msg)?;
  if let Some(path) = host_path
    && file_urls::is_file(&path).map_err(|error| WebReplyError::Failed(error.into()))?
  {
    bytes.extend(fs::read(path).map_err(|error| WebReplyError::Failed(error.into()))?);
  }
  Ok(charliebot_core::text_repr::sha256_bytes_hex(&bytes))
}

/// The item digests that an `ask` cold read judged, each with what its latest read judged.
async fn read_item_kinds(
  features: &FeatureContext,
  session_id: &str,
) -> Result<HashMap<String, Judgement>, WebReplyError> {
  let events = reply_history::facts_of_types(features, session_id, &[COLD_READ_CHECK]).await?;
  Ok(waiting_kind::judged_kinds(&events, ITEM_SHA256))
}

/// The item digests that a `settle` record in `turn` wrote after `since`: the turn's last input, or, for a turn with
/// no input event, anywhere in the turn.
fn settle_digests(turn: &[Value], since: Option<UtcDateTime>) -> HashSet<String> {
  let mut digests = HashSet::new();
  for event in turn {
    if cold_read_record::cold_read_record_name(event) != Some(cold_read::SETTLE) {
      continue;
    }
    if let Some(since) = since {
      let written = event["timestamp"].as_str().and_then(|text| UtcDateTime::parse(text).ok());
      if written.is_none_or(|written| written <= since) {
        continue;
      }
    }
    if let Some(digest) = event[ITEM_SHA256].as_str() {
      digests.insert(digest.to_string());
    }
  }
  digests
}

/// The incoming waiting items the stored status already holds: each kept item needs a `settle` record before a set
/// may store it again. An item whose digest cannot be read is left to the page-link refusal that names it.
fn kept_items(items: &[WaitingItem], stored: &[WaitingItem]) -> Vec<WaitingItem> {
  let stored_digests: HashSet<String> =
    stored.iter().filter_map(|item| item_sha256(item).ok()).collect();
  items
    .iter()
    .filter(|item| item_sha256(item).is_ok_and(|digest| stored_digests.contains(&digest)))
    .cloned()
    .collect()
}

/// The kept items that still need a `settle` cold read: the incoming items the stored status keeps, whose digest has
/// no `settle` record written after the turn's last input. A `read` item is no decision, so it never needs the read.
fn settle_items(items: &[WaitingItem], stored: &[WaitingItem], turn: &[Value]) -> Vec<WaitingItem> {
  let recorded = settle_digests(turn, session_turn::last_input_at(turn));
  let mut settle = Vec::new();
  for item in kept_items(items, stored) {
    if waiting_kind::is_read(&item) {
      continue;
    }
    if let Ok(digest) = item_sha256(&item)
      && !recorded.contains(&digest)
    {
      settle.push(item);
    }
  }
  settle
}

/// The Remaining cold read one set needs: the prospective list, and the stored list when the set replaced it, a
/// clear to an empty list included. A turn with an input reads a non-empty prospective list; a set that changes the
/// list reads it whatever the turn holds. The rounds of `remaining_rounds` decide whether the list's content is read.
struct RemainingRead {
  prospective: Vec<String>,
  previous: Option<Vec<String>>,
}

/// The Remaining read the set needs, or `None` when the list's content needs no read.
fn remaining_read(
  patch: &StatusPatch,
  stored_remaining: &[String],
  turn: &[Value],
) -> Option<RemainingRead> {
  let since = session_turn::last_input_at(turn);
  let changed = patch.remaining.as_ref().is_some_and(|next| *next != stored_remaining);
  let prospective = patch.remaining.clone().unwrap_or_else(|| stored_remaining.to_vec());
  let previous = changed.then(|| stored_remaining.to_vec());
  let needed = (since.is_some() && !prospective.is_empty()) || changed;
  if needed && remaining_rounds::needs_read(turn, since, &prospective, previous.as_deref()) {
    Some(RemainingRead { prospective, previous })
  } else {
    None
  }
}

/// Refuse a waiting item with no non-blank context before its digest is checked.
fn require_waiting_context(items: &[WaitingItem]) -> Result<(), WebReplyError> {
  if let Some(item) = items.iter().find(|item| item.context.is_none()) {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("Waiting item needs context: {}", item.text),
    ));
  }
  Ok(())
}

/// Refuse a non-empty `waiting` list when the session's approver is its parent node, so parent-approved sessions
/// escalate blockers and approval requests to their parent instead of writing user-facing Waiting on you items.
fn refuse_parent_approved_waiting(
  meta: &SessionMetadata,
  patch: &StatusPatch,
) -> Result<(), WebReplyError> {
  if meta.parent_approved() && patch.waiting.as_deref().is_some_and(|items| !items.is_empty()) {
    return Err(WebReplyError::Refused {
      status: StatusCode::CONFLICT,
      detail: concat!(
        "Status set refused; nothing was stored: this session's approver is its parent node, so it cannot add ",
        "Waiting on you items. Send blockers or approval requests to your parent via `charliebot session send`, ",
        "or pass `\"waiting\": []` to clear legacy items."
      )
      .into(),
    });
  }
  Ok(())
}

/// Refuse a non-empty `waiting` list on a session a chat thread opened: it asks in its own thread, so the refusal
/// names the platform reply command that posts the ask there.
fn refuse_thread_waiting(meta: &SessionMetadata, patch: &StatusPatch) -> Result<(), WebReplyError> {
  let Some(platform) = platform_of(meta) else { return Ok(()) };
  if patch.waiting.as_deref().is_some_and(|items| !items.is_empty()) {
    return Err(WebReplyError::refused(
      StatusCode::CONFLICT,
      format!(
        "Status set refused; nothing was stored: this session answers in its {platform} thread, so it cannot \
         add Waiting on you items. Post the ask in the thread with `charliebot {platform} reply`, or leave \
         `waiting` out or pass `\"waiting\": []`."
      ),
    ));
  }
  Ok(())
}

/// The item indexes and reasons for links the browser cannot render.
fn page_link_refusals(items: &[WaitingItem]) -> Vec<(usize, String)> {
  items
    .iter()
    .enumerate()
    .filter_map(|(index, item)| {
      user_text_checks::check_page_link(item.link.as_deref()).err().map(|reason| {
        (index, format!("waiting.{index} item {:?} link {:?}: {reason}", item.text, item.link))
      })
    })
    .collect()
}

/// The details for every page link refused by the status entry.
fn page_link_refusal_detail(refusals: &[(usize, String)]) -> String {
  let details = refusals.iter().map(|(_, detail)| detail.clone()).collect::<Vec<_>>();
  format!(
    "Waiting links must resolve to rendered browser pages; nothing was stored:\n{}",
    refusal_lines(&details)
  )
}

/// The refusal details in item order.
fn refusal_lines(refusals: &[String]) -> String {
  refusals.iter().map(|detail| format!("- {detail}")).collect::<Vec<_>>().join("\n")
}

/// The items that still need a cold read under the item rounds (`ask_rounds`). A `read` item is no decision, so it
/// needs none.
fn unread_items(items: &[WaitingItem], log: &AskLog) -> Result<Vec<WaitingItem>, WebReplyError> {
  items
    .iter()
    .filter(|item| !waiting_kind::is_read(item))
    .filter_map(|item| match item_sha256(item) {
      Ok(digest) if !ask_rounds::needs_read(log, &digest, item.link.as_deref()) => None,
      Ok(_) => Some(Ok(item.clone())),
      Err(error) => Some(Err(error)),
    })
    .collect()
}

/// Record one cold read of a Waiting on you item under the check `name` and return its digest. The read's answer is
/// the item's readability record; a blank answer records nothing.
pub async fn record_item_check(
  features: &FeatureContext,
  session_id: &str,
  name: &str,
  raw_item: &Value,
  backend: &str,
  answer: &str,
) -> Result<Value, WebReplyError> {
  reply::require_manager_session(features, session_id).await?;
  let item = parse_item(raw_item)?;
  let digest = item_sha256(&item)?;
  if answer.trim().is_empty() {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "the cold-read answer is blank".to_string(),
    ));
  }
  if name == cold_read::ASK {
    waiting_kind::require_judged_kind(answer)?;
  }
  let known = reader_vocabulary::known_terms_of_server(features).map_err(WebReplyError::Failed)?;
  let findings =
    ask_rounds::recorded_findings(name, raw_item, answer, &known).map_err(WebReplyError::Failed)?;
  cold_read_record::record(
    features,
    session_id,
    CheckRecord {
      name,
      backend,
      answer: Some(answer),
      digest_field: ITEM_SHA256,
      digest: &digest,
      findings: findings.as_deref(),
      passed: None,
      run: None,
      link: item.link.as_deref(),
      target: None,
    },
  )
  .await?;
  Ok(json!({ITEM_SHA256: digest}))
}

/// Record one cold read of the Remaining list. The read's `text` names the lists the probe read, and its findings —
/// the failing `OWNERSHIP:` items, less those that keep an earlier pass, and the items its split lines name — are
/// recorded with it, with the item texts that passed. The answer carries the hold lines of those findings. A blank
/// answer records nothing; an answer with no `OWNERSHIP:` line is refused.
pub async fn record_remaining_check(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  backend: &str,
  answer: &str,
) -> Result<Value, WebReplyError> {
  reply::require_manager_session(features, session_id).await?;
  if answer.trim().is_empty() {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "the cold-read answer is blank".to_string(),
    ));
  }
  let digest = charliebot_core::text_repr::sha256_bytes_hex(text.as_bytes());
  let list = read_remaining_items(text);
  let mut judged =
    remaining_rounds::findings(answer, &list, session_id).map_err(WebReplyError::Failed)?;
  let turn = session_turn::current_turn(features, session_id)?;
  let earlier = remaining_rounds::passed_since(&turn, session_turn::last_input_at(&turn));
  let passed = remaining_rounds::keep_passes(&mut judged, &list, &earlier);
  let findings = judged.all();
  cold_read_record::record(
    features,
    session_id,
    CheckRecord {
      name: cold_read::REMAINING,
      backend,
      answer: Some(answer),
      digest_field: REMAINING_SHA256,
      digest: &digest,
      findings: Some(&findings),
      passed: Some(&passed),
      run: None,
      link: None,
      target: None,
    },
  )
  .await?;
  Ok(json!({
    REMAINING_SHA256: digest,
    remaining_rounds::HOLDS_FIELD: remaining_rounds::hold_lines(&judged),
  }))
}

/// The items of the Remaining list a read's `text` names, or an empty list when the text does not parse; the split
/// findings then read as unreadable and give none.
fn read_remaining_items(text: &str) -> Vec<String> {
  let Ok(value) = serde_json::from_str::<Value>(text) else { return Vec::new() };
  remaining_items(&value[REMAINING_FIELD], &mut Vec::new())
}

/// Return the waiting items in `text` whose current digest has no matching `ask` cold-read record, the kept items that
/// still need a settle cold read, the Remaining list that still needs its cold read, and the turn's record when `settle`
/// or the Remaining read is non-empty. When neither is needed, the answer carries `unread` alone.
pub async fn unread_waiting(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
) -> Result<Value, WebReplyError> {
  let meta = reply::require_manager_session(features, session_id).await?;
  let patch = parse_patch(text)?;
  let stored = stored_status(&meta)?;
  shorthand_gloss::refuse_unglossed_status(features, &patch, stored.as_ref())?;
  refuse_parent_approved_waiting(&meta, &patch)?;
  refuse_thread_waiting(&meta, &patch)?;
  let scan_context = reply::file_link_scan_context(features, session_id)?;
  reply::refuse_dead_links(scanned_texts(&patch), &scan_context)?;
  decision_link::refuse_non_decision_links(features, patch.waiting.as_deref().unwrap_or_default())?;
  let items = patch.waiting.as_deref().unwrap_or_default();
  require_waiting_context(items)?;
  let stored_waiting = stored.as_ref().map(effective_waiting).unwrap_or_default();
  let prospective = match patch.waiting.as_deref() {
    Some(items) => items.to_vec(),
    None => stored_waiting.clone(),
  };
  let page_refusals = page_link_refusals(&prospective);
  if !page_refusals.is_empty() {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      page_link_refusal_detail(&page_refusals),
    ));
  }
  let mut links = require_current_plan_links(features, &prospective, &scan_context)?;
  if patch.waiting.is_some() {
    refuse_scattered_additions(&prospective, &stored_waiting, &mut links)?;
  }
  let ask_log = ask_rounds::log(features, session_id).await?;
  let unread = unread_items(items, &ask_log)?;
  // The opening check's held reads per linked page: only the links whose count is nonzero, so the gate's cap reads
  // a missing entry as zero.
  let opening_held: Map<String, Value> = unread
    .iter()
    .filter_map(|item| {
      let link = item.link.as_deref()?;
      let held = ask_rounds::opening_held(&ask_log, Some(link));
      (held > 0).then(|| (link.to_string(), json!(held)))
    })
    .collect();
  // The unread items whose code holds are spent: such an item is read again for its HOW line alone.
  let codes_capped: Vec<&Option<String>> = unread
    .iter()
    .map(|item| &item.link)
    .filter(|link| ask_rounds::codes_capped(&ask_log, link.as_deref()))
    .collect();
  let turn = session_turn::current_turn(features, session_id)?;
  let settle = settle_items(items, &stored_waiting, &turn);
  let stored_remaining = stored.as_ref().map(|status| status.remaining.clone()).unwrap_or_default();
  plan_close_rounds::refuse_emptying(features, session_id, &patch, &stored_remaining)?;
  let remaining = remaining_read(&patch, &stored_remaining, &turn);
  let mut answer = json!({"unread": unread});
  if !opening_held.is_empty() {
    answer["opening_held_reads"] = Value::Object(opening_held);
  }
  if !codes_capped.is_empty() {
    answer["codes_capped_links"] = json!(codes_capped);
  }
  let stored_now = stored.as_ref().and_then(|status| status.now.as_deref());
  if let Some(Some(now)) = &patch.now
    && Some(now.as_str()) != stored_now
  {
    answer["now_round"] = json!(ask_rounds::now_round(&ask_log, &now_rounds::digest_of(now)));
  }
  if let Some(read) = &remaining {
    answer[REMAINING_FIELD] = json!(read.prospective);
    if let Some(previous) = &read.previous {
      answer["previous_remaining"] = json!(previous);
    }
    answer[session_turn::TURN_TEXT_FIELD] = json!(session_turn::turn_text(&turn));
    // The Remaining read's split question reads the Goal: the submitted one, else the stored one.
    let goal = patch
      .goal
      .as_ref()
      .and_then(Option::as_ref)
      .or_else(|| stored.as_ref().and_then(|status| status.goal.as_ref()));
    if let Some(goal) = goal {
      answer["goal"] = json!(goal);
    }
  }
  if settle.is_empty() {
    return Ok(answer);
  }
  answer["settle"] = json!(settle);
  answer[session_turn::TURN_TEXT_FIELD] = json!(session_turn::turn_text(&turn));
  Ok(answer)
}

/// `Text` for a present value: the non-blank string it holds, or a problem for a blank string or any other type.
fn text_value(value: &Value, loc: &str, problems: &mut Vec<Problem>) -> Option<String> {
  match value {
    Value::String(text) if str_methods::strip(text).is_empty() => {
      problems.push(Problem { loc: loc.to_string(), msg: MUST_NOT_BE_BLANK });
      None
    }
    Value::String(text) => Some(text.clone()),
    _ => {
      problems.push(Problem { loc: loc.to_string(), msg: NOT_A_STRING });
      None
    }
  }
}

/// `Text | None` for a present `now`: `None` for a null, else the text.
fn nullable_text(value: &Value, loc: &str, problems: &mut Vec<Problem>) -> Option<String> {
  match value {
    Value::Null => None,
    _ => text_value(value, loc, problems),
  }
}

/// `Text | None` for a present Goal. A blank string passes parsing so the shared Goal-form check can name that
/// failure alongside the other Goal conditions; a null still reaches the existing refusal that a manager's Goal
/// cannot be cleared.
fn nullable_goal(value: &Value, problems: &mut Vec<Problem>) -> Option<String> {
  match value {
    Value::Null => None,
    Value::String(text) => Some(text.clone()),
    _ => text_value(value, GOAL_FIELD, problems),
  }
}

/// The `waiting` list: each item validated, invalid items reported with their index.
fn waiting_items(value: &Value, problems: &mut Vec<Problem>) -> Vec<WaitingItem> {
  let Value::Array(items) = value else {
    problems.push(Problem { loc: WAITING_FIELD.to_string(), msg: NOT_A_LIST });
    return Vec::new();
  };
  items
    .iter()
    .enumerate()
    .filter_map(|(index, item)| waiting_item(item, &format!("waiting.{index}"), problems))
    .collect()
}

/// The `remaining` list: each open milestone a non-blank string, invalid items reported with their index.
fn remaining_items(value: &Value, problems: &mut Vec<Problem>) -> Vec<String> {
  let Value::Array(items) = value else {
    problems.push(Problem { loc: REMAINING_FIELD.to_string(), msg: NOT_A_LIST });
    return Vec::new();
  };
  items
    .iter()
    .enumerate()
    .filter_map(|(index, item)| text_value(item, &format!("remaining.{index}"), problems))
    .collect()
}

/// One `WaitingItem`: its required non-blank `text`, optional non-blank `context`, optional `link` and `kind`, the
/// server-written start-time fields, then extra keys. The kind's user-only value is checked by the status set.
fn waiting_item(item: &Value, loc: &str, problems: &mut Vec<Problem>) -> Option<WaitingItem> {
  let Value::Object(fields) = item else {
    problems.push(Problem { loc: loc.to_string(), msg: NOT_A_WAITING_ITEM });
    return None;
  };
  let text = match fields.get("text") {
    None => {
      problems.push(Problem { loc: nested_loc(loc, "text"), msg: FIELD_REQUIRED });
      None
    }
    Some(value) => text_value(value, &nested_loc(loc, "text"), problems),
  };
  let context = match fields.get("context") {
    None | Some(Value::Null) => None,
    Some(value) => text_value(value, &nested_loc(loc, "context"), problems),
  };
  let link = match fields.get("link") {
    None | Some(Value::Null) => None,
    Some(Value::String(link)) => Some(link.clone()),
    Some(_) => {
      problems.push(Problem { loc: nested_loc(loc, "link"), msg: NOT_A_STRING });
      None
    }
  };
  let kind = match fields.get("kind") {
    None | Some(Value::Null) => None,
    Some(Value::String(kind)) => Some(kind.clone()),
    Some(_) => {
      problems.push(Problem { loc: nested_loc(loc, "kind"), msg: NOT_A_STRING });
      None
    }
  };
  let since = match fields.get("since") {
    None | Some(Value::Null) => None,
    Some(Value::String(value)) => match UtcDateTime::parse(value) {
      Ok(value) => Some(value),
      Err(_) => {
        problems.push(Problem { loc: nested_loc(loc, "since"), msg: NOT_A_DATETIME });
        None
      }
    },
    Some(_) => {
      problems.push(Problem { loc: nested_loc(loc, "since"), msg: NOT_A_DATETIME });
      None
    }
  };
  let since_exact = match fields.get("since_exact") {
    None | Some(Value::Null) => None,
    Some(Value::Bool(value)) => Some(*value),
    Some(_) => {
      problems.push(Problem { loc: nested_loc(loc, "since_exact"), msg: NOT_A_BOOLEAN });
      None
    }
  };
  let extra_keys = fields.keys().filter(|key| {
    !matches!(key.as_str(), "text" | "context" | "link" | "kind" | "since" | "since_exact")
  });
  for key in extra_keys {
    problems.push(Problem { loc: nested_loc(loc, key), msg: EXTRA_FORBIDDEN });
  }
  text.map(|text| WaitingItem { text, context, link, kind, since, since_exact })
}

/// A nested validation location, including the root's empty location.
fn nested_loc(prefix: &str, field: &str) -> String {
  if prefix.is_empty() { field.to_string() } else { format!("{prefix}.{field}") }
}

/// The texts the file-link scanner reads, in order: goal, now, each waiting item's text and context, then each
/// remaining milestone. A structured Waiting link is checked by the page-link owner.
fn scanned_texts(patch: &StatusPatch) -> Vec<&str> {
  let mut texts: Vec<&str> =
    patch.goal.iter().chain(patch.now.iter()).flatten().map(String::as_str).collect();
  let waiting_items = patch.waiting.iter().flatten();
  for item in waiting_items {
    texts.push(item.text.as_str());
    texts.extend([item.context.as_deref()].into_iter().flatten());
  }
  texts.extend(patch.remaining.iter().flatten().map(String::as_str));
  texts
}

/// Whether a status command echoes `remaining_missing: true`: a manager session with a Goal and an empty Remaining, with
/// no close request pending and not archived. A session is archived when its metadata says so or the task tree's
/// `task_closed` overlay does, which counts an archived ancestor too. Each call computes it; no status stores it.
async fn remaining_missing(
  features: &FeatureContext,
  meta: &SessionMetadata,
  status: &WebStatus,
) -> Result<bool, WebReplyError> {
  if !reply::is_manager_session(meta) || status.goal.is_none() || !status.remaining.is_empty() {
    return Ok(false);
  }
  if meta.status == SessionStatus::Archived || features.store.archived_of(&meta.id)? {
    return Ok(false);
  }
  Ok(!audit::close_request_pending(&features.store, &meta.id).await?)
}

/// Check `patch` against the session as it stands and merge it onto the stored status. Writes nothing.
async fn prepare_status(
  features: &FeatureContext,
  session_id: &str,
  patch: &StatusPatch,
  scan_context: &ScanContext,
) -> Result<PreparedStatus, WebReplyError> {
  #[cfg(test)]
  prepared::note_check(features, session_id);
  let meta = features
    .store
    .read_metadata_fresh(session_id)?
    .ok_or_else(|| WebReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))?;
  let stored = stored_status(&meta)?;
  shorthand_gloss::refuse_unglossed_status(features, patch, stored.as_ref())?;
  refuse_parent_approved_waiting(&meta, patch)?;
  refuse_thread_waiting(&meta, patch)?;
  reply::refuse_dead_links(scanned_texts(patch), scan_context)?;
  decision_link::refuse_non_decision_links(features, patch.waiting.as_deref().unwrap_or_default())?;
  require_waiting_context(patch.waiting.as_deref().unwrap_or_default())?;
  let base = stored.clone().unwrap_or(WebStatus {
    keep_improving: false,
    quota_paced: false,
    goal: None,
    now: None,
    waiting: Vec::new(),
    remaining: Vec::new(),
    updated_at: UtcDateTime::now(),
    confirmed_at: None,
  });
  plan_close_rounds::refuse_emptying(features, session_id, patch, &base.remaining)?;
  let stored_waiting = effective_waiting(&base);
  let prospective = patch.waiting.clone().unwrap_or_else(|| stored_waiting.clone());
  let page_refusals = page_link_refusals(&prospective);
  let mut refusal_details =
    page_refusals.iter().map(|(_, detail)| detail.clone()).collect::<Vec<_>>();
  let mut refusal_status =
    if page_refusals.is_empty() { StatusCode::CONFLICT } else { StatusCode::UNPROCESSABLE_ENTITY };
  let mut refused = !page_refusals.is_empty();
  let mut links = if prospective.is_empty() || !page_refusals.is_empty() {
    None
  } else {
    match require_current_plan_links(features, &prospective, scan_context) {
      Ok(links) => Some(links),
      Err(WebReplyError::Refused { status, detail }) => {
        refusal_status = status;
        refusal_details.push(detail);
        refused = true;
        None
      }
      Err(error @ WebReplyError::Failed(_)) => return Err(error),
    }
  };
  if patch.waiting.is_some()
    && let Some(links) = links.as_mut()
  {
    refuse_scattered_additions(&prospective, &stored_waiting, links)?;
  }
  let turn = session_turn::current_turn(features, session_id)?;
  if let Some(items) = patch.waiting.as_deref()
    && !items.is_empty()
  {
    let read_kinds = read_item_kinds(features, session_id).await?;
    let ask_log = ask_rounds::log(features, session_id).await?;
    let numbered_items = items.iter().enumerate();
    for (index, item) in numbered_items {
      if waiting_kind::is_read(item) {
        continue;
      }
      let digest = match item_sha256(item) {
        Ok(digest) => digest,
        Err(_) if page_refusals.iter().any(|(refused_index, _)| *refused_index == index) => {
          continue;
        }
        Err(error) => return Err(error),
      };
      let needs_read = ask_rounds::needs_read(&ask_log, &digest, item.link.as_deref());
      if needs_read {
        refusal_details.push(format!("Waiting on you item {:?} needs a cold read", item.text));
        refused = true;
      }
      if let Some(detail) =
        waiting_kind::judged_mismatch(index, item, read_kinds.get(&digest).copied(), needs_read)
      {
        refusal_details.push(detail);
        refused = true;
      }
    }
    let recorded = settle_digests(&turn, session_turn::last_input_at(&turn));
    for item in kept_items(items, &stored_waiting) {
      if waiting_kind::is_read(&item) {
        continue;
      }
      let Ok(digest) = item_sha256(&item) else { continue };
      if !recorded.contains(&digest) {
        refusal_details.push(format!(
          "Waiting on you item {:?} was kept, so it needs a cold read of this turn's record",
          item.text
        ));
        refused = true;
      }
    }
  }
  if remaining_read(patch, &base.remaining, &turn).is_some() {
    refusal_details.push("Remaining needs a cold read of this turn's record".to_string());
    refused = true;
  }
  if refused {
    return Err(WebReplyError::refused(
      refusal_status,
      format!("Status set refused; nothing was stored:\n{}", refusal_lines(&refusal_details)),
    ));
  }
  login_wait::gate_written_items(features, patch.waiting.as_deref().unwrap_or_default()).await?;
  let now = UtcDateTime::now();
  let waiting = match patch.waiting.as_deref() {
    Some([]) => Vec::new(),
    Some(items) => {
      let links = links.as_mut().expect("nonempty waiting items have plan-link validation");
      assign_since(items, &stored_waiting, links, now)?
    }
    None => stored_waiting,
  };
  let mut status = base;
  let changed = patch.named();
  let StatusPatch { goal, now: now_item, waiting: _, remaining, keep_improving, quota_paced } =
    patch.clone();
  if let Some(mark) = keep_improving {
    status.keep_improving = mark;
  }
  if let Some(mark) = quota_paced {
    status.quota_paced = mark;
  }
  let goal_in_patch = goal.is_some();
  let goal_changed =
    matches!(&goal, Some(Some(new)) if status.goal.as_deref() != Some(new.as_str()));
  if let Some(goal) = goal {
    status.goal = goal;
  }
  if let Some(now_item) = now_item {
    status.now = now_item;
  }
  if let Some(remaining) = remaining {
    status.remaining = remaining;
  }
  status.waiting = waiting;
  status.updated_at = now;
  // A set that stores the record confirms every item it keeps, so each one's shown time restarts here.
  status.confirmed_at = Some(now);
  let missing = remaining_missing(features, &meta, &status).await?;
  let payload = payload_of(&status);
  Ok(PreparedStatus { status, payload, changed, goal_in_patch, goal_changed, missing })
}

/// Store the items the JSON `text` names, record one `web_status` event and notify the ancestors. Waiting items need
/// a non-blank context and a matching cold-read digest. A stale plan link refuses the set before the cold read, and a
/// null Goal refuses it always: a manager's Goal is never cleared. The return adds the Now length and
/// `remaining_missing`; a refusal stores and records nothing.
pub async fn set_status(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
) -> Result<Value, WebReplyError> {
  let scan_context = reply::file_link_scan_context(features, session_id)?;
  reply::require_manager_session(features, session_id).await?;
  let patch = parse_patch(text)?;
  if matches!(patch.goal, Some(None)) {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "A manager's Goal cannot be cleared: give goal a text value",
    ));
  }
  if let Some(Some(goal)) = &patch.goal
    && let Some(error) = charliebot_store::task_goal::goal_form_error(goal)
  {
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, error));
  }
  // A Goal write appends its event under the lock, which stamps the event's index from the live log; a cold cache
  // would read the log whole there.
  if patch.goal.is_some() {
    let _ = features.store.prime_aggregator(session_id).await;
  }
  let check = || prepare_status(features, session_id, &patch, &scan_context);
  let (guard, prepared) = prepared::check_then_lock(features, session_id, check).await?;
  reply::refuse_dead_links(scanned_texts(&patch), &scan_context)?;
  let PreparedStatus { status, payload, changed, goal_in_patch, goal_changed, missing } = prepared;
  let values = Map::from_iter([(STATUS_FIELD.to_string(), payload.clone())]);
  let written =
    features.store.update_task_slot_fields_locked(&guard, session_id, OWNER, values).await?;
  require_stored_readback(&written, &payload, session_id)?;
  let labels = changed.iter().map(|item| label(item)).collect::<Vec<_>>();
  let event = json!({
    "type": WEB_STATUS,
    "content": format!("Status updated: {}", labels.join(", ")),
    WEB_STATUS: payload.clone(),
    WEB_STATUS_CHANGED: changed,
  });
  if goal_in_patch {
    // Keep a Goal write's event in the control-lock transaction so the startup sweep can distinguish a manager's
    // same-text Goal from the older seed copy before it clears the stored value.
    let live_epoch = features.store.live_aggregator_epoch(session_id);
    let event = features.store.append_chat_event_locked(&guard, session_id, event)?;
    guard.release().await?;
    live_append::announce_without_cold_build(&features.store, session_id, &event, live_epoch)
      .await?;
  } else {
    guard.release().await?;
    features.store.persist_and_broadcast(session_id, event).await?;
  }
  if changed.contains(&WAITING_FIELD) {
    features.store.notify_task_tree_changed(session_id).await;
  }
  confirmation::notify_pages(features, session_id, false).await?;
  if goal_changed
    && let Err(error) =
      charliebot_tasks::instructions_refresh::refresh_manager_instructions(features, session_id)
        .await
  {
    tracing::warn!(session = %session_id, error = %format!("{error:#}"), "manager_instructions_refresh_failed");
  }
  tracing::info!(session = %session_id, changed = ?changed, "web_status_set");
  let now_chars = status.now.as_ref().map_or(0, |value| value.chars().count());
  let mut result = payload.as_object().expect("a web status serializes as an object").clone();
  result.insert("now_chars".to_string(), json!(now_chars));
  result.insert("now_over_budget".to_string(), json!(now_chars > NOW_BUDGET_CHARS));
  result.insert("remaining_missing".to_string(), json!(missing));
  Ok(Value::Object(result))
}

/// The status `meta` stores must equal `payload`, the full status table the set wrote.
fn require_stored_readback(
  meta: &SessionMetadata,
  payload: &Value,
  session_id: &str,
) -> Result<(), WebReplyError> {
  if meta.extra(STATUS_FIELD) != Some(payload) {
    return Err(WebReplyError::Failed(anyhow::anyhow!(
      "session {session_id} stores a status that diverges from the write"
    )));
  }
  Ok(())
}

/// Confirm that the stored status needs no change and return it, with `remaining_missing`.
///
/// A confirmation stamps the stored record's `confirmed_at`, so every item it keeps shows this time, and notifies the
/// session's own page and its ancestors' pages. A stale plan link in a stored item refuses the confirmation with 409
/// and names the newest file. A confirmation records one web_status_confirmed event and cold reads nothing.
pub async fn confirm_status(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Value, WebReplyError> {
  let meta = reply::require_manager_session(features, session_id).await?;
  let status = stored_status(&meta)?.unwrap_or(WebStatus {
    keep_improving: false,
    quota_paced: false,
    goal: None,
    now: None,
    waiting: Vec::new(),
    remaining: Vec::new(),
    updated_at: UtcDateTime::now(),
    confirmed_at: None,
  });
  let scan_context = reply::file_link_scan_context(features, session_id)?;
  require_current_plan_links(features, &effective_waiting(&status), &scan_context)?;
  let missing = remaining_missing(features, &meta, &status).await?;
  let status = confirmation::stamp(features, session_id).await?.unwrap_or(status);
  features
    .store
    .persist_and_broadcast(
      session_id,
      json!({"type": WEB_STATUS_CONFIRMED, "content": "Status confirmed"}),
    )
    .await?;
  confirmation::notify_pages(features, session_id, true).await?;
  tracing::info!(session = %session_id, "{}", WEB_STATUS_CONFIRMED);
  let mut payload = status_payload(&status);
  payload["remaining_missing"] = json!(missing);
  Ok(payload)
}

/// What one blocking pass over the session's subtree reads: the direct children, every open descendant, and each open
/// descendant's stored status.
///
/// One pass reads each descendant's metadata once, so the holders, the descendant rows and the children rows all come
/// from the same read. The request pays one blocking round trip for the pass, not one per read.
struct StatusTree {
  /// The direct children, as the task-tree index orders them.
  children: Vec<String>,
  /// The open descendants, in depth-first order.
  open: Vec<String>,
  /// The open descendants that hold a stored status, in the same order.
  statuses: Vec<StatusDescendant>,
  /// The session or ancestor whose closed task archives the read session.
  closed: Option<SessionMetadata>,
}

/// Read the session's subtree: the direct children, then each descendant's metadata and stored status while that
/// descendant is open (its task state is `open`, and neither it nor an ancestor is archived). The instant is when the
/// subtree was listed and the descendants' stored statuses were still unread.
///
/// A session deleted since the task-tree index was read is absent, so it answers no row.
fn read_status_tree(
  store: &Store,
  session_id: &str,
) -> Result<(StatusTree, Instant), WebReplyError> {
  let (children, open_descendants, closed) = store.status_subtree(session_id)?;
  let subtree_read = Instant::now();
  let config = store.config();
  let mut open = Vec::new();
  let mut statuses = Vec::new();
  for meta in open_descendants {
    let descendant_id = meta.id.clone();
    if let Some(descendant) = isolation::descendant_status(store, config, session_id, meta) {
      statuses.push(descendant);
    }
    open.push(descendant_id);
  }
  Ok((StatusTree { children, open, statuses, closed }, subtree_read))
}

/// A derived item as the status read returns it: its holder, its text and the fields a stored item carries.
fn derived_payload(item: &OpenWaitingItem) -> Value {
  json!({
    "session_id": item.session_id,
    "text": item.text,
    "context": item.context,
    "link": item.link,
    "since": item.since.to_str(),
    // A derived item is not stored, so no confirmation refreshes it: its age counts from its start.
    "shown_since": item.since.to_str(),
    "task": item.task,
  })
}

/// The session's status, waiting items of open descendants and Now items of open children, newest
/// first. A descendant needs a waiting or Remaining item; a child needs a Now value. The derived items the session holds ride
/// beside the stored ones, under `derived_waiting`. The session's own task state rides under `own_task_state`, and an
/// archived session's answer also carries [`archived::ARCHIVED_FIELD`].
pub async fn read_status(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Value, WebReplyError> {
  let mut timing = ReadTiming::start(session_id);
  let meta = reply::require_manager_session(features, session_id).await?;
  let stored = stored_status(&meta)?;
  timing.lap("session");
  // The exact click fold is needed only when the session stores waiting items; see has_unanswered_waiting above.
  let own_has_waiting = stored.as_ref().is_some_and(|status| !status.waiting.is_empty());
  let metadata_archived = meta.status == SessionStatus::Archived;
  let (tree, own_task_state, own_clicked, archived, queued, subtree_read, walked) =
    tree_read_reply(&features.store, {
      let session_id = session_id.to_string();
      move |store| {
        let queued = Instant::now();
        let (tree, subtree_read) = read_status_tree(store, &session_id)?;
        let walked = Instant::now();
        let own_task_state = store.status_task_state(&session_id)?;
        let own_clicked =
          if own_has_waiting { store.status_clicked(&session_id)? } else { Vec::new() };
        let archived =
          archived::payload(store, &session_id, metadata_archived, tree.closed.as_ref())?;
        Ok((tree, own_task_state, own_clicked, archived, queued, subtree_read, walked))
      }
    })
    .await?;
  timing.lap_at("tree_queue", queued);
  timing.lap_at("tree_subtree", subtree_read);
  timing.lap_at("tree_statuses", walked);
  timing.lap("tree");
  let mut holders = HashSet::from([session_id.to_string()]);
  holders.extend(tree.open.iter().cloned());
  let derived = derived_waiting::items(features, session_id, &holders, Some(&mut timing)).await?;
  let mut rows: Vec<(UtcDateTime, Value)> = Vec::new();
  for descendant in &tree.statuses {
    if descendant.status.waiting.is_empty() && descendant.status.remaining.is_empty() {
      continue;
    }
    let payload = status_payload_with_clicked(&descendant.status, &descendant.clicked);
    let mut row = json!({
      "session_id": descendant.session_id,
      "name": descendant.metadata.name,
      (UPDATED_AT_FIELD): descendant.status.updated_at.to_str(),
      (WAITING_FIELD): payload[WAITING_FIELD],
      (REMAINING_FIELD): payload[REMAINING_FIELD],
    });
    if let Some(label) = &descendant.backend_label {
      row[BACKEND_LABEL] = json!(label);
    }
    rows.push((descendant.status.updated_at, row));
  }
  rows.sort_by_key(|(updated_at, _)| Reverse(*updated_at));
  let status_of: HashMap<&str, usize> = tree
    .statuses
    .iter()
    .enumerate()
    .map(|(index, descendant)| (descendant.session_id.as_str(), index))
    .collect();
  let mut children: Vec<(UtcDateTime, Value)> = Vec::new();
  for child_id in &tree.children {
    let Some(index) = status_of.get(child_id.as_str()) else {
      continue;
    };
    let child = &tree.statuses[*index];
    let Some(now) = child.status.now.as_ref() else {
      continue;
    };
    let mut row = json!({
      "session_id": child_id,
      "name": child.metadata.name,
      (NOW_FIELD): now,
      (UPDATED_AT_FIELD): child.status.updated_at.to_str(),
    });
    if let Some(label) = &child.backend_label {
      row[BACKEND_LABEL] = json!(label);
    }
    children.push((child.status.updated_at, row));
  }
  children.sort_by_key(|(updated_at, _)| Reverse(*updated_at));
  let mut own_status =
    stored.as_ref().map(|status| status_payload_with_clicked(status, &own_clicked));
  let mut descendants: Vec<Value> = rows.into_iter().map(|(_, row)| row).collect();
  let mut derived_waiting: Vec<Value> = derived.iter().map(derived_payload).collect();
  let login_waiting = login_wait::merge(
    features,
    own_status.as_mut(),
    session_id,
    &meta.name,
    &mut descendants,
    &mut derived_waiting,
  )?;
  timing.lap("rows");
  let mut answer = json!({
    "session_id": session_id,
    "own_task_state": own_task_state,
    (WEB_STATUS): own_status,
    "derived_waiting": derived_waiting,
    "login_waiting": login_waiting,
    "descendants": descendants,
    "children": children.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
  });
  if let Some(archived) = archived {
    answer[archived::ARCHIVED_FIELD] = archived;
  }
  Ok(answer)
}

/// The status read with the session's Remaining reminder, which the read-budget hook asks for after a `web status set`.
/// The reminder reads the session's event log, so only this read pays for it.
pub async fn read_status_with_reminder(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Value, WebReplyError> {
  let mut answer = read_status(features, session_id).await?;
  let meta = reply::require_manager_session(features, session_id).await?;
  let stored = stored_status(&meta)?;
  let stored_remaining = stored.as_ref().map_or(&[][..], |status| status.remaining.as_slice());
  answer[remaining_reminder::REMINDER_FIELD] =
    json!(remaining_reminder::reminder(features, session_id, stored_remaining).await?);
  Ok(answer)
}

/// The task-tree reads run off the runtime's worker threads, never on the async worker. A pass that raises its own
/// `WebReplyError` keeps it, so a refusal the pass detects reaches the route unchanged.
async fn tree_read_reply<T, F>(store: &Arc<Store>, read: F) -> Result<T, WebReplyError>
where
  T: Send + 'static,
  F: FnOnce(&Store) -> Result<T, WebReplyError> + Send + 'static,
{
  let store = Arc::clone(store);
  let answer = tokio::task::spawn_blocking(move || read(&store)).await;
  answer.map_err(|error| anyhow::anyhow!("a task-tree read stopped: {error}"))?
}

#[cfg(test)]
#[path = "status/tests/own_read.rs"]
mod own_read;

#[cfg(test)]
mod tests;
