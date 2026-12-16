//! The login waits of the Waiting on you list.
//!
//! A login item links to the `/host-auth` row of one configured login: `/host-auth#login:<name>`. The write refuses a
//! link that names no such row, and it checks each login item that the write adds or changes through the same row check
//! that `/host-auth` runs; a check that finds the login valid or cannot tell refuses the write, so the item is stored
//! only while the login waits for the user. The read hides a stored login item that the login's cached state has since
//! answered, and it merges the login items of the session tree into one row per login. The sidebar counts no login
//! item.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::anyhow;
use axum::http::StatusCode;
use charliebot_compat::host_auth_page::{LOGIN_FRAGMENT_PREFIX, PAGE_PATH, SUDO_FRAGMENT_PREFIX, login_row_link};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{HostRowCheckFn, SudoIsPendingFn};
use charliebot_services::host_row::{Finding, HostLoginRow, ProbeStatus, READBACK_TIMEOUT_SEC, RowState};
use charliebot_store::ClickRecord;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::join_all;
use serde_json::{Value, json};
use url::Url;

use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;
use crate::status_record::WAITING_FIELD;
use crate::waiting_id;

/// The origin that relative links resolve against, so that a relative and an absolute link read the same way.
const PLACEHOLDER_ORIGIN: &str = "http://charliebot.invalid/";
/// The `source` kind of a login item that a session stores.
const SESSION_SOURCE: &str = "session";
/// The `source` kind of a login item that a scheduled task derives.
const CRON_SOURCE: &str = "cron";

/// The link resolved against the placeholder origin. `None` when the link is not a URL reference.
pub(crate) fn resolve_link(link: &str) -> Option<Url> {
  Url::parse(PLACEHOLDER_ORIGIN).ok()?.join(link).ok()
}

/// The path and the fragment of a link. `None` when the link is not a URL reference.
fn link_parts(link: &str) -> Option<(String, Option<String>)> {
  let resolved = resolve_link(link)?;
  Some((resolved.path().to_string(), resolved.fragment().map(str::to_string)))
}

/// Whether the link's path is the host-auth page.
fn on_login_page(link: &str) -> bool {
  link_parts(link).is_some_and(|(path, _)| path == PAGE_PATH)
}

/// The login row that a link names: its path is the host-auth page, and its fragment is `login:<name>` with a name. A
/// link to another path, and a page link with no login fragment, name no login row.
pub(crate) fn login_target_name(link: Option<&str>) -> Option<String> {
  let (path, fragment) = link_parts(link?)?;
  if path != PAGE_PATH {
    return None;
  }
  fragment?.strip_prefix(LOGIN_FRAGMENT_PREFIX).filter(|name| !name.is_empty()).map(str::to_string)
}

/// The refusal of a write that names a login link the catalog cannot take. Nothing is stored.
fn refuse(status: StatusCode, reason: String) -> WebReplyError {
  WebReplyError::refused(status, format!("Status set refused; nothing was stored:\n{reason}"))
}

/// The configured login rows with their cached state, read through the registry. A read probes no host.
pub(crate) fn catalog(features: &FeatureContext) -> Result<Vec<HostLoginRow>, WebReplyError> {
  let read = features.hooks.host_row_readers().map_err(WebReplyError::Failed)?.rows;
  read(features).map_err(WebReplyError::Failed)
}

/// The sudo request that a link names on the host-auth page: `/host-auth#sudo:<id>` names request `<id>`.
pub(crate) fn sudo_target_id(link: Option<&str>) -> Option<String> {
  let (path, fragment) = link_parts(link?)?;
  if path != PAGE_PATH {
    return None;
  }
  fragment?.strip_prefix(SUDO_FRAGMENT_PREFIX).filter(|id| !id.is_empty()).map(str::to_string)
}

/// Whether a link names a row of the Status panel: a login row or a sudo request. The sidebar counts neither.
pub(crate) fn is_panel_row(link: Option<&str>) -> bool {
  login_target_name(link).is_some() || sudo_target_id(link).is_some()
}

/// Whether a stored list holds a Waiting on you item that no done or reply click answered and that is not a panel row.
/// The sidebar's mark follows this rule: a login or sudo item is a row of the Status panel, so the sidebar counts none.
/// A click with another button leaves its item unanswered.
pub(crate) fn sidebar_unanswered(items: &[WaitingItem], clicked: &[ClickRecord]) -> bool {
  items.iter().any(|item| {
    !is_panel_row(item.link.as_deref())
      && !clicked.iter().any(|click| click.closes_item() && click.item_id == waiting_id::item_id(item))
  })
}

/// The login row that a write's link names, checked against the configured rows. A link on the host-auth page must name
/// a configured row with `#login:<name>`; an unknown name is refused (HTTP 400). A bare page link names no row, and the
/// decision-link gate refuses it before a write reaches this check. A link to any other path names no login.
pub(crate) fn parse_login_target(link: Option<&str>, rows: &[HostLoginRow]) -> Result<Option<String>, WebReplyError> {
  let Some(link) = link.filter(|link| on_login_page(link) && sudo_target_id(Some(link)).is_none()) else {
    return Ok(None);
  };
  let Some(name) = login_target_name(Some(link)) else {
    return Ok(None);
  };
  if !rows.iter().any(|row| row.name == name) {
    return Err(refuse(
      StatusCode::BAD_REQUEST,
      format!("waiting link {link:?} names login {name:?}, which is not a configured /host-auth login row"),
    ));
  }
  Ok(Some(name))
}

/// The write gate of `web status set`. Each login link is parsed against the catalog, and each login item that the
/// write adds or changes is checked through the shared row check, the checks run concurrently, and one refusal names
/// the item's login. A login item that the stored list already holds by its id is not checked again.
pub(crate) async fn gate_written_items(
  features: &FeatureContext,
  stored: &[WaitingItem],
  items: &[WaitingItem],
) -> Result<(), WebReplyError> {
  // A sudo item waits only while its request holds the operator's decision; a settled request refuses the write.
  let sudo_ids: Vec<String> = items.iter().filter_map(|item| sudo_target_id(item.link.as_deref())).collect();
  if !sudo_ids.is_empty() {
    let is_pending = features.hooks.sudo_request_readers().map_err(WebReplyError::Failed)?.is_pending;
    for id in &sudo_ids {
      if !is_pending(id).map_err(WebReplyError::Failed)? {
        return Err(refuse(StatusCode::BAD_REQUEST, format!("sudo request {id:?} is not pending, so it cannot wait")));
      }
    }
  }
  if !items.iter().any(|item| item.link.as_deref().is_some_and(on_login_page)) {
    return Ok(());
  }
  let rows = catalog(features)?;
  let stored_ids: HashSet<String> = stored.iter().map(waiting_id::item_id).collect();
  let mut checked: Vec<String> = Vec::new();
  for item in items {
    let Some(name) = parse_login_target(item.link.as_deref(), &rows)? else {
      continue;
    };
    if !stored_ids.contains(&waiting_id::item_id(item)) && !checked.contains(&name) {
      checked.push(name);
    }
  }
  let check = features.hooks.host_row_readers().map_err(WebReplyError::Failed)?.check;
  let verdicts = join_all(checked.iter().map(|name| check_login(features, check, name))).await;
  verdicts.into_iter().collect()
}

/// Run the shared row check of one login and judge its answer. The check's wait is bounded by the readback timeout.
async fn check_login(features: &FeatureContext, check: HostRowCheckFn, name: &str) -> Result<(), WebReplyError> {
  let id = format!("login:{name}");
  let limit = Duration::from_secs(READBACK_TIMEOUT_SEC);
  match tokio::time::timeout(limit, check(features, &id)).await {
    Err(_) => Err(refuse(
      StatusCode::SERVICE_UNAVAILABLE,
      format!("login {name:?} did not answer within {READBACK_TIMEOUT_SEC} seconds; retry the write later"),
    )),
    Ok(Err(error)) => Err(WebReplyError::Failed(error)),
    Ok(Ok(None)) => Err(WebReplyError::Failed(anyhow!("login {name:?} is not in the /host-auth table"))),
    Ok(Ok(Some((state, finding)))) => judge(features, name, state, finding).await,
  }
}

/// The write gate's rule for one check answer. A login that is valid, or whose check cannot run, refuses the write
/// (409), and so does a check that the Start ended. A check that times out, or a host that does not answer, refuses it
/// for a later retry (503). A login whose check confirms a failure stores the item. Any other answer is an error.
async fn judge(features: &FeatureContext, name: &str, state: RowState, finding: Finding) -> Result<(), WebReplyError> {
  match (state, finding) {
    (RowState::Ok, _) => {
      Err(refuse(StatusCode::CONFLICT, format!("login {name:?} is already valid, so it has no approval to wait for")))
    }
    (RowState::Broken, Finding::CannotRun) => {
      let detail = catalog(features)?.into_iter().find(|row| row.name == name).map(|row| row.detail);
      let first_line = detail.unwrap_or_default();
      Err(refuse(
        StatusCode::CONFLICT,
        format!("login {name:?} cannot run its check: {}", first_line.lines().next().unwrap_or_default()),
      ))
    }
    (RowState::NeedsUser, Finding::Check { exit: None }) => Err(refuse(
      StatusCode::SERVICE_UNAVAILABLE,
      format!("login {name:?} timed out: its check did not finish within {READBACK_TIMEOUT_SEC} seconds"),
    )),
    (RowState::Unreachable, Finding::Probe(ProbeStatus::Unreachable)) => {
      Err(refuse(StatusCode::SERVICE_UNAVAILABLE, format!("login {name:?}: its host did not answer the probe")))
    }
    (RowState::NeedsUser, Finding::Check { exit: Some(_) } | Finding::Probe(_)) => Ok(()),
    (RowState::Unchecked, Finding::Superseded) => Err(refuse(
      StatusCode::CONFLICT,
      format!("login {name:?} has an attempt in progress, so its check left no result"),
    )),
    (state, finding) => Err(WebReplyError::Failed(anyhow!(
      "login {name:?}: the check {finding:?} leaves its row {}, which the write gate has no rule for",
      state.id()
    ))),
  }
}

/// Whether the login's cached state answers a stored item since `since`: the row is valid, or its approval is later
/// than the item's start.
fn answered(rows: &[HostLoginRow], login: &str, since: Option<&str>) -> anyhow::Result<bool> {
  let Some(row) = rows.iter().find(|row| row.name == login) else {
    return Ok(false);
  };
  if row.state == RowState::Ok {
    return Ok(true);
  }
  let (Some(approved), Some(since)) = (row.approved_at.as_deref(), since) else {
    return Ok(false);
  };
  Ok(UtcDateTime::parse(approved)? > UtcDateTime::parse(since)?)
}

/// Mark each waiting item of one stored list with the login row it names (`login_target`, or null), and drop a login
/// item that the catalog answers, and a sudo item whose request no longer waits. Returns the login items that stay, each
/// with its row name.
fn annotate(
  rows: &[HostLoginRow],
  is_pending: SudoIsPendingFn,
  items: &mut Vec<Value>,
) -> anyhow::Result<Vec<(String, Value)>> {
  let mut kept = Vec::new();
  let mut stays = Vec::with_capacity(items.len());
  for mut item in items.drain(..) {
    if let Some(id) = sudo_target_id(item["link"].as_str()) {
      if is_pending(&id)? {
        stays.push(item);
      }
      continue;
    }
    let Some(login) = login_target_name(item["link"].as_str()) else {
      stays.push(item);
      continue;
    };
    item["login_target"] = json!(login);
    if answered(rows, &login, item["since"].as_str())? {
      continue;
    }
    kept.push((login, item.clone()));
    stays.push(item);
  }
  *items = stays;
  Ok(kept)
}

/// One login item of the tree and the session or cron task that holds it.
struct Source {
  login: String,
  kind: &'static str,
  session_id: String,
  name: Option<String>,
  task: Option<String>,
  item: Value,
}

/// The status read's login view, applied in place. A stored login item that the catalog answers leaves its list. Each
/// remaining login item carries its row name as `login_target`. The login items of the tree merge into one row per
/// login, and the row names the session's own item when the session holds one, with every source it merges. Returns the
/// rows.
pub(crate) fn merge(
  features: &FeatureContext,
  own: Option<&mut Value>,
  own_id: &str,
  own_name: &str,
  descendants: &mut [Value],
  derived: &mut [Value],
) -> Result<Vec<Value>, WebReplyError> {
  let rows = catalog(features)?;
  let is_pending = features.hooks.sudo_request_readers().map_err(WebReplyError::Failed)?.is_pending;
  merge_rows(&rows, is_pending, own, own_id, own_name, descendants, derived)
}

/// `merge` over the login catalog and the sudo reader that the caller holds.
fn merge_rows(
  rows: &[HostLoginRow],
  is_pending: SudoIsPendingFn,
  own: Option<&mut Value>,
  own_id: &str,
  own_name: &str,
  descendants: &mut [Value],
  derived: &mut [Value],
) -> Result<Vec<Value>, WebReplyError> {
  let mut names: HashMap<String, Option<String>> = HashMap::from([(own_id.to_string(), Some(own_name.to_string()))]);
  let mut found = Vec::new();
  if let Some(own) = own {
    let items = own[WAITING_FIELD].as_array_mut().expect("a status payload has a waiting list");
    for (login, item) in annotate(rows, is_pending, items)? {
      let source = Source {
        login,
        kind: SESSION_SOURCE,
        session_id: own_id.to_string(),
        name: Some(own_name.to_string()),
        task: None,
        item,
      };
      found.push(source);
    }
  }
  for row in descendants.iter_mut() {
    let session_id = row["session_id"].as_str().unwrap_or_default().to_string();
    let name = row["name"].as_str().map(str::to_string);
    names.insert(session_id.clone(), name.clone());
    let items = row[WAITING_FIELD].as_array_mut().expect("a descendant row has a waiting list");
    for (login, item) in annotate(rows, is_pending, items)? {
      found.push(Source {
        login,
        kind: SESSION_SOURCE,
        session_id: session_id.clone(),
        name: name.clone(),
        task: None,
        item,
      });
    }
  }
  for item in derived.iter_mut() {
    let Some(login) = login_target_name(item["link"].as_str()) else {
      continue;
    };
    item["login_target"] = json!(login);
    let session_id = item["session_id"].as_str().unwrap_or_default().to_string();
    let name = names.get(&session_id).cloned().flatten();
    let task = item["task"].as_str().map(str::to_string);
    found.push(Source { login, kind: CRON_SOURCE, session_id, name, task, item: item.clone() });
  }
  let mut by_login: BTreeMap<String, Vec<Source>> = BTreeMap::new();
  for source in found {
    by_login.entry(source.login.clone()).or_default().push(source);
  }
  by_login.iter().map(|(login, sources)| merged_row(login, sources, own_id)).collect()
}

/// The row of one login: its own item when the session holds one, otherwise its first source, and the earliest shown
/// time of its sources, which is the time the row's age counts from.
fn merged_row(login: &str, sources: &[Source], own_id: &str) -> Result<Value, WebReplyError> {
  let own = sources.iter().find(|source| source.kind == SESSION_SOURCE && source.session_id == own_id);
  let lead = own.unwrap_or(&sources[0]);
  let starts = sources.iter().filter_map(|source| source.item["shown_since"].as_str());
  let earliest =
    starts.map(UtcDateTime::parse).collect::<Result<Vec<_>, _>>().map_err(anyhow::Error::from)?.into_iter().min();
  let listed: Vec<Value> = sources
    .iter()
    .map(
      |source| json!({"kind": source.kind, "session_id": source.session_id, "name": source.name, "task": source.task}),
    )
    .collect();
  Ok(json!({
    "login": login,
    "link": login_row_link(login),
    "text": lead.item["text"],
    "context": lead.item["context"],
    "shown_since": earliest.map(UtcDateTime::to_str),
    "own_item": own.map(|source| source.item.clone()),
    "sources": listed,
  }))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(name: &str, state: RowState, approved: Option<&str>) -> HostLoginRow {
    HostLoginRow {
      name: name.to_string(),
      alias: Some(name.to_string()),
      state,
      detail: String::new(),
      approved_at: approved.map(str::to_string),
    }
  }

  fn item(text: &str, link: Option<&str>, since: &str) -> Value {
    json!({
      "text": text, "context": null, "link": link, "since": since, "shown_since": since, "item_id": text,
      "answered": false,
    })
  }

  fn always_pending(_id: &str) -> anyhow::Result<bool> {
    Ok(true)
  }

  fn settled(_id: &str) -> anyhow::Result<bool> {
    Ok(false)
  }

  #[test]
  fn a_sudo_link_names_a_request_and_no_login_row() {
    let link = Some("/host-auth#sudo:sr_a1b2c3d4e5f6");
    assert_eq!(sudo_target_id(link).as_deref(), Some("sr_a1b2c3d4e5f6"));
    assert_eq!(login_target_name(link), None);
    assert_eq!(sudo_target_id(Some("/host-auth#sudo:")), None);
    assert_eq!(parse_login_target(link, &[]).expect("a sudo link is not a login row"), None);
    assert!(is_panel_row(link), "a sudo item is a panel row, so the sidebar counts none");
  }

  #[test]
  fn a_sudo_item_stays_only_while_its_request_is_pending() {
    let link = "/host-auth#sudo:sr_a1b2c3d4e5f6";
    let mut items = vec![item("approve", Some(link), "2026-12-04T09:10:00+00:00")];
    annotate(&[], always_pending, &mut items).expect("the item parses");
    assert_eq!(items.len(), 1);
    annotate(&[], settled, &mut items).expect("the item parses");
    assert!(items.is_empty(), "a settled request hides its item");
  }

  #[test]
  fn a_login_link_names_its_row_in_relative_and_absolute_form() {
    for link in ["/host-auth#login:rancher", "https://host.example.internal:18498/host-auth#login:rancher"] {
      assert_eq!(login_target_name(Some(link)).as_deref(), Some("rancher"), "{link}");
    }
  }

  #[test]
  fn a_link_off_the_page_or_without_a_row_names_no_login() {
    for link in [
      None,
      Some("/host-auth"),
      Some("/host-auth#login:"),
      Some("/host-auth#other"),
      Some("/host-auth/extra#login:rancher"),
      Some("/?session=abc#login:rancher"),
    ] {
      assert_eq!(login_target_name(link), None, "{link:?}");
    }
  }

  #[test]
  fn the_write_refuses_an_unknown_name_and_accepts_a_configured_row() {
    let rows = [row("rancher", RowState::NeedsUser, None)];
    assert_eq!(parse_login_target(Some("/host-auth#login:rancher"), &rows).unwrap().as_deref(), Some("rancher"));
    assert_eq!(parse_login_target(Some("/?session=abc"), &rows).unwrap(), None);
    assert_eq!(parse_login_target(Some("/host-auth"), &rows).unwrap(), None, "a bare page link names no row");
    let error = parse_login_target(Some("/host-auth#login:okta"), &rows).expect_err("an unknown row is refused");
    assert!(matches!(error, WebReplyError::Refused { status: StatusCode::BAD_REQUEST, .. }));
  }

  #[tokio::test]
  async fn a_judged_check_answer_maps_to_its_status() {
    let features = crate::test_support::Home::new().features;
    let refused = |state, finding| {
      let features = &features;
      async move {
        match judge(features, "rancher", state, finding).await {
          Ok(()) => None,
          Err(WebReplyError::Refused { status, .. }) => Some(status),
          Err(WebReplyError::Failed(error)) => panic!("an expected answer fails: {error:#}"),
        }
      }
    };
    assert_eq!(refused(RowState::Ok, Finding::Check { exit: Some(0) }).await, Some(StatusCode::CONFLICT));
    assert_eq!(
      refused(RowState::NeedsUser, Finding::Check { exit: None }).await,
      Some(StatusCode::SERVICE_UNAVAILABLE)
    );
    assert_eq!(refused(RowState::NeedsUser, Finding::Check { exit: Some(1) }).await, None);
    assert_eq!(refused(RowState::NeedsUser, Finding::Probe(ProbeStatus::NeedsOkta)).await, None);
    assert_eq!(refused(RowState::Unchecked, Finding::Superseded).await, Some(StatusCode::CONFLICT));
  }

  #[test]
  fn a_login_row_hides_a_stored_item_that_its_cached_state_answers() {
    let rows =
      [row("rancher", RowState::Ok, None), row("okta", RowState::NeedsUser, Some("2026-12-04T10:05:00+00:00"))];
    let mut items = vec![
      item("rancher waits", Some("/host-auth#login:rancher"), "2026-12-04T09:10:00+00:00"),
      item("okta is stale", Some("/host-auth#login:okta"), "2026-12-04T09:10:00+00:00"),
      item("okta is newer", Some("/host-auth#login:okta"), "2026-12-04T10:30:00+00:00"),
      item("plain", None, "2026-12-04T09:10:00+00:00"),
    ];
    let kept = annotate(&rows, always_pending, &mut items).expect("the stored items parse");
    let texts: Vec<&str> = items.iter().map(|item| item["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["okta is newer", "plain"]);
    assert_eq!(kept.len(), 1);
    assert_eq!(items[0]["login_target"], json!("okta"));
    assert_eq!(items[1]["login_target"], Value::Null);
  }

  #[test]
  fn one_login_merges_its_own_item_its_descendant_and_its_cron_source_into_one_row() {
    let rows = [row("rancher", RowState::NeedsUser, None)];
    let mut own = json!({"waiting": [
      item("Rancher approval", Some("/host-auth#login:rancher"), "2026-12-04T09:10:00+00:00"),
      item("Review the plan", None, "2026-12-04T09:00:00+00:00"),
    ]});
    let mut descendants = vec![json!({
      "session_id": "child-a", "name": "child A",
      "waiting": [item("Rancher for child", Some("/host-auth#login:rancher"), "2026-12-04T09:20:00+00:00")],
    })];
    let mut derived = vec![json!({
      "session_id": "child-a", "text": "Approve the ssh login to rancher on /host-auth",
      "context": null, "link": "/host-auth#login:rancher", "since": "2026-12-04T09:30:00+00:00",
      "shown_since": "2026-12-04T09:30:00+00:00", "task": "nightly",
    })];
    let login_rows = merge_rows(&rows, always_pending, Some(&mut own), "own", "root", &mut descendants, &mut derived)
      .expect("the tree merges");
    assert_eq!(login_rows.len(), 1, "{login_rows:?}");
    let merged = &login_rows[0];
    assert_eq!(merged["login"], json!("rancher"));
    assert_eq!(merged["link"], json!("/host-auth#login:rancher"));
    assert_eq!(merged["own_item"]["text"], json!("Rancher approval"));
    assert_eq!(merged["shown_since"], json!(UtcDateTime::parse("2026-12-04T09:10:00+00:00").unwrap().to_str()));
    let sources = merged["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 3, "{sources:?}");
    assert_eq!(sources[0]["name"], json!("root"));
    assert_eq!(sources[1]["name"], json!("child A"));
    assert_eq!(sources[2]["kind"], json!("cron"));
    assert_eq!(sources[2]["task"], json!("nightly"));
    assert_eq!(own["waiting"][1]["login_target"], Value::Null, "a non-login item stays as it was");
  }

  #[test]
  fn a_login_with_no_own_item_has_no_checkbox_and_its_items_stay_indicator_only() {
    let rows = [row("rancher", RowState::NeedsUser, None)];
    let mut descendants = vec![json!({
      "session_id": "child-b", "name": "child B",
      "waiting": [item("Rancher for B", Some("/host-auth#login:rancher"), "2026-12-04T09:20:00+00:00")],
    })];
    let login_rows =
      merge_rows(&rows, always_pending, None, "own", "root", &mut descendants, &mut []).expect("the tree merges");
    assert_eq!(login_rows[0]["own_item"], Value::Null);
    assert_eq!(login_rows[0]["sources"][0]["session_id"], json!("child-b"));
  }
}
