//! The status table's rows: one per configured browser login, then one per ssh host that no login renews.
//!
//! A row is built from the state file, the config and the live attempts, by the one function the page, the status route
//! and the row route share. A row's state is the classification of its latest check, from `attention`. A stored link
//! failure makes a row broken only while that check says a login is needed. `stale_ok` turns an `ok` that could
//! not be renewed into an unchecked row. A check runs through [`check_row`], which persists its result
//! before it answers.

use std::future::Future;
use std::io;
use std::path::Path;

use anyhow::{Context, bail};
use charliebot_compat::host_auth_page::{LOGIN_ROW_PREFIX, login_row_id};
use charliebot_services::host_row::HostLoginRow;
use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};

use crate::attention::{Finding, RowState, classify_row_attention};
use crate::browser_login::{self, LiveAttempt};
use crate::checking::{self, CheckGuard};
use crate::claude_row;
use crate::config::{BrowserLoginConfig, login_bound_to};
use crate::debug_message;
use crate::host_auth::{self, ProbeAnswer, State};
use crate::login_state::{self, LinkMatch, LoginState, LoginStatus};
use crate::probe::ProbeStatus;
use crate::readback_rule;
use crate::readback_task;
use crate::route_paths::{LOGIN_INPUT_PATH, LOGIN_START_PATH, ROW_CHECK_PATH, ROW_PATH};
use crate::row::{Row, host_command, next_step};
use crate::stale_ok::mark_stale;
use crate::timestamps::{self, LocalFormat, isoformat};

/// The detail of a row whose link probe found no approval link.
const LINK_NOT_FOUND_DETAIL: &str = "The link probe found no approval link: the login command is missing, did not start, or printed no matching link.";

/// A row's id: `login:<name>` for a configured login, `host:<alias>` for an ssh host that no login renews.
enum RowId<'a> {
  Login(&'a str),
  Host(&'a str),
}

fn parse_id(id: &str) -> Option<RowId<'_>> {
  if let Some(name) = id.strip_prefix(LOGIN_ROW_PREFIX) {
    return Some(RowId::Login(name));
  }
  match id.split_once(':')? {
    ("host", alias) => Some(RowId::Host(alias)),
    _ => None,
  }
}

/// The text of an empty cell: a dash, and the reason the row has no value.
const NO_BROWSER_LOGIN: &str = "— no browser login for this host";
const NO_APPROVAL: &str = "— no approval recorded";
const NO_LIFETIME: &str = "— no lifetime configured";

/// The state a login's own status stands for.
fn state_of_status(status: LoginStatus) -> RowState {
  match status {
    LoginStatus::Ok => RowState::Ok,
    LoginStatus::NeedsUser => RowState::NeedsUser,
    LoginStatus::Broken => RowState::Broken,
  }
}

/// The host entry of `alias`, when the state holds one.
fn host_of<'s>(
  hosts: &[&'s Map<String, Value>],
  alias: &str,
) -> anyhow::Result<Option<&'s Map<String, Value>>> {
  for entry in hosts {
    if host_auth::alias_of(entry)? == alias {
      return Ok(Some(entry));
    }
  }
  Ok(None)
}

/// The row of a configured login. A host-bound login's availability is its host's probe, unless its own check stands
/// broken, which a failed start does. A login with no host shows its own check. A stored link failure then breaks a row
/// that needs a login: a login that works has nothing to approve, so its failure counts for nothing.
fn login_row<'a>(
  state: &State,
  hosts: &[&Map<String, Value>],
  login: &'a BrowserLoginConfig,
  live: Option<LiveAttempt>,
  now: OffsetDateTime,
) -> anyhow::Result<Row<'a>> {
  let record = login_state::login_state(state, &login.name)?;
  let host = match &login.host {
    Some(alias) => host_of(hosts, alias)?,
    None => None,
  };
  let mut row = Row {
    id: login_row_id(&login.name),
    name: login.name.clone(),
    alias: login.host.clone(),
    hostname: host
      .and_then(|entry| entry.get("hostname"))
      .and_then(Value::as_str)
      .map(str::to_string),
    login: Some(login),
    state: RowState::Unchecked,
    detail: String::new(),
    checked_at: None,
    approved_at: record.last_approved_at.clone(),
    expires_at: expiry_of(login.lifetime_sec, record.last_approved_at.as_deref())?,
    record: record.clone(),
    live,
    stale: false,
  };
  match (&login.host, host) {
    (Some(_), host) => match (record.status, host) {
      (Some(LoginStatus::Broken), _) => {
        row.state = RowState::Broken;
        row.detail = record.detail.clone().unwrap_or_default();
        row.checked_at = record.last_check_at.clone();
      }
      (_, Some(entry)) => {
        if let Some(status) = host_auth::opt_str(entry, "status")? {
          row.state = probe_row_state(status)?;
          row.detail = host_auth::opt_str(entry, "detail")?.unwrap_or("").to_string();
          row.checked_at = host_auth::opt_str(entry, "last_probe_at")?.map(str::to_string);
          mark_stale(&mut row, entry, now)?;
        }
      }
      (_, None) => {}
    },
    (None, _) => {
      if let Some(status) = record.status {
        row.state = state_of_status(status);
        row.detail = record.detail.clone().unwrap_or_default();
        row.checked_at = record.last_check_at.clone();
      }
    }
  }
  if let Some(config_dir) = &login.claude_config_dir {
    // The credentials file alone states a Claude row, so what a Start or check stored does not count.
    (row.state, row.detail) = claude_row::state(config_dir, now);
    row.checked_at = None;
  } else if row.state == RowState::NeedsUser && record.link_match == Some(LinkMatch::Fail) {
    row.state = classify_row_attention(Finding::LinkNotFound);
    row.detail = LINK_NOT_FOUND_DETAIL.to_string();
  }
  Ok(row)
}

/// The state of a row whose host answers with the stored `status` word. A word that no probe writes fails the read:
/// the state file then holds a verdict this build does not know.
fn probe_row_state(status: &str) -> anyhow::Result<RowState> {
  let verdict = ProbeStatus::from_word(status)
    .with_context(|| format!("no probe verdict is named {status:?}"))?;
  Ok(classify_row_attention(Finding::Probe(verdict)))
}

/// The state of `login`'s row as its stored check and host verdict leave it now, with a stored link failure applied.
fn login_row_state(state_path: &Path, login: &BrowserLoginConfig) -> anyhow::Result<RowState> {
  let state = host_auth::read_state(state_path)?;
  let hosts = host_auth::host_entries(&state)?;
  Ok(login_row(&state, &hosts, login, None, timestamps::utc_now())?.state)
}

/// The row of an ssh host that no login renews. Its state is the host's probe.
fn host_row(entry: &Map<String, Value>, now: OffsetDateTime) -> anyhow::Result<Row<'static>> {
  let alias = host_auth::alias_of(entry)?.to_string();
  let mut row = Row {
    id: format!("host:{alias}"),
    name: alias.clone(),
    alias: Some(alias),
    hostname: entry.get("hostname").and_then(Value::as_str).map(str::to_string),
    login: None,
    state: RowState::Unchecked,
    detail: String::new(),
    checked_at: None,
    approved_at: None,
    expires_at: None,
    record: LoginState::default(),
    live: None,
    stale: false,
  };
  if let Some(status) = host_auth::opt_str(entry, "status")? {
    row.state = probe_row_state(status)?;
    row.detail = host_auth::opt_str(entry, "detail")?.unwrap_or("").to_string();
    row.checked_at = host_auth::opt_str(entry, "last_probe_at")?.map(str::to_string);
    mark_stale(&mut row, entry, now)?;
  }
  Ok(row)
}

/// The rows of the table in the order `table_order` gives. Each row carries its config position, which breaks every tie.
pub fn rows(
  state: &State,
  logins: &[BrowserLoginConfig],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<Value>> {
  let mut table: Vec<(usize, Row)> =
    config_order(state, logins, now)?.into_iter().enumerate().collect();
  table.sort_by_key(|(_, row)| table_order(row));
  table.iter().map(|(position, row)| row_json(row, *position, now)).collect()
}

/// The table's rows in config order: the logins, then the ssh hosts that no login renews.
pub(crate) fn config_order<'a>(
  state: &State,
  logins: &'a [BrowserLoginConfig],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<Row<'a>>> {
  let hosts = host_auth::host_entries(state)?;
  let mut table: Vec<Row> = Vec::new();
  for login in logins {
    let live = browser_login::live_attempt(&login.name);
    table.push(login_row(state, &hosts, login, live, now)?);
  }
  for entry in &hosts {
    if login_bound_to(logins, host_auth::alias_of(entry)?).is_none() {
      table.push(host_row(entry, now)?);
    }
  }
  Ok(table)
}

/// The table's sort key, the rule `orderOf` in host_auth.html repeats from the row's `state`, `expires_unix` and
/// `position`. The groups are: needs the user, broken or unreachable, not checked, available with an expiry (which sorts
/// by it), available without one. The expiry counts in whole seconds, the precision the page sorts at. The sort is
/// stable, so config order breaks the rest of each tie.
fn table_order(row: &Row) -> (u8, Option<i64>) {
  match (row.state, row.expires_at) {
    (RowState::NeedsUser, _) => (0, None),
    (RowState::Broken | RowState::Unreachable, _) => (1, None),
    (RowState::Unchecked, _) => (2, None),
    (RowState::Ok, Some(expires)) => (3, Some(expires.unix_timestamp())),
    (RowState::Ok, None) => (4, None),
  }
}

/// The row of `id` in the table, or `None` when the table has no such row.
pub fn row(
  state: &State,
  logins: &[BrowserLoginConfig],
  id: &str,
  now: OffsetDateTime,
) -> anyhow::Result<Option<Value>> {
  Ok(rows(state, logins, now)?.into_iter().find(|row| row["id"] == json!(id)))
}

/// The ids of the rows that need the user and the rows that are broken. The two lists share no row.
pub fn summary(rows: &[Value]) -> Value {
  let ids = |wanted: &str| {
    rows
      .iter()
      .filter(|row| row["state"] == json!(wanted))
      .map(|row| row["id"].clone())
      .collect::<Vec<Value>>()
  };
  json!({
    (RowState::NeedsUser.id()): ids(RowState::NeedsUser.id()),
    (RowState::Broken.id()): ids(RowState::Broken.id()),
  })
}

/// Whether `id` is the row of a configured login.
pub fn is_login_row(id: &str, logins: &[BrowserLoginConfig]) -> bool {
  matches!(parse_id(id), Some(RowId::Login(name)) if logins.iter().any(|login| login.name == name))
}

/// `check_row`: run the row's check, persist what it found, and answer the finding with the state it leaves the row in.
/// The answer is `None` when the table has no such row. A host row, and a host-bound login, check with the single-host
/// probe that `probe` runs, and the finding is its verdict. An alias that the ssh config does not hold fails with
/// [`host_auth::AliasNotInConfig`] after the state drops that host, before any Tailscale answer, and a host-bound
/// login's failure names the login. A login with no host runs its readback, and the finding is the one the readback
/// recorded. With `link_probe`, a login row that shows as needing approval also records its link probe, and a login row
/// in any other state skips the probe; a probe that a Start or another check of the row holds off is logged and skipped.
/// A host row, which has no login, refuses the request. A host row or a login on a Tailscale check-mode host runs no
/// check that opens a connection and answers `NothingRead`. A host-less login with a live Start runs no readback and
/// answers `Superseded`. Neither writes anything, so the row keeps its last state, and a check with either answer runs
/// no link probe.
pub async fn check_row<P, F>(
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  tailscale_hosts: &[String],
  id: &str,
  link_probe: bool,
  probe: P,
) -> anyhow::Result<Option<(RowState, Finding)>>
where
  P: Fn(String) -> F,
  F: Future<Output = io::Result<(i32, String)>>,
{
  let Some(target) = parse_id(id) else {
    return Ok(None);
  };
  if link_probe && !matches!(target, RowId::Login(_)) {
    bail!("row {id} has no login whose link to probe");
  }
  let finding = match target {
    RowId::Login(name) => {
      let Some(login) = logins.iter().find(|login| login.name == name) else {
        return Ok(None);
      };
      // A Claude row's check reads its file and runs no process: no readback and no link probe.
      if let Some(config_dir) = &login.claude_config_dir {
        let finding = claude_row::check(config_dir, timestamps::utc_now());
        return Ok(Some((classify_row_attention(finding), finding)));
      }
      if let Some(alias) = &login.host {
        host_auth::config_host_position(state_path, config_path, alias)
          .with_context(|| format!("browser login {name:?}"))?;
      }
      if login.host.as_ref().is_some_and(|host| tailscale_hosts.contains(host)) {
        return Ok(Some((classify_row_attention(Finding::NothingRead), Finding::NothingRead)));
      }
      // A host-less login's readback reads what its login writes, so a check during a live Start runs none.
      if login.host.is_none() && browser_login::live_attempt(name).is_some() {
        tracing::info!(login = name, "browser_login_readback_skipped");
        return Ok(Some((classify_row_attention(Finding::Superseded), Finding::Superseded)));
      }
      let finding = match &login.host {
        Some(alias) => {
          let _checking = CheckGuard::start(id);
          let answer = host_auth::probe_alias_with(
            state_path,
            config_path,
            alias,
            std::slice::from_ref(login),
            probe,
          );
          probe_finding(&answer.await.with_context(|| format!("browser login {name:?}"))?)?
        }
        None => {
          // The readback task marks the row as checking itself, so a request that goes away leaves no check unowned.
          let rules =
            readback_rule::profile_facts(logins, tailscale_hosts).map_err(anyhow::Error::msg)?;
          readback_task::spawn_row_check(state_path, login, &rules)
            .await
            .context("the readback check task did not finish")??
        }
      };
      // A check that read nothing, because a Start ended it or a Tailscale check-mode host has no open master, runs no
      // link probe either, since that probe may open the connection the check refused.
      if link_probe && !matches!(finding, Finding::Superseded | Finding::NothingRead) {
        if browser_login::live_attempt(name).is_some() || checking::is_checking(id) {
          tracing::info!(login = name, "browser_login_link_probe_skipped");
        } else {
          let _checking = CheckGuard::start(id);
          probe_waiting_login(state_path, login).await?;
        }
      }
      finding
    }
    RowId::Host(alias) => {
      host_auth::config_host_position(state_path, config_path, alias)?;
      if tailscale_hosts.iter().any(|host| host == alias) {
        return Ok(Some((classify_row_attention(Finding::NothingRead), Finding::NothingRead)));
      }
      let _checking = CheckGuard::start(id);
      probe_finding(
        &host_auth::probe_alias_with(state_path, config_path, alias, &[], probe).await?,
      )?
    }
  };
  Ok(Some((classify_row_attention(finding), finding)))
}

/// The finding of one host probe: the verdict that the host's record names.
fn probe_finding(answer: &ProbeAnswer) -> anyhow::Result<Finding> {
  let word = answer.login.status.as_str();
  let verdict =
    ProbeStatus::from_word(word).with_context(|| format!("no probe verdict is named {word:?}"))?;
  Ok(Finding::Probe(verdict))
}

/// The configured login rows as the cached state gives them, in config order, with no live probe.
pub fn catalog(
  state: &State,
  logins: &[BrowserLoginConfig],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<HostLoginRow>> {
  let hosts = host_auth::host_entries(state)?;
  logins
    .iter()
    .map(|login| {
      let row = login_row(state, &hosts, login, None, now)?;
      Ok(HostLoginRow {
        name: login.name.clone(),
        label: login.label.clone(),
        alias: login.host.clone(),
        state: row.state,
        detail: row.detail,
        approved_at: row.approved_at,
      })
    })
    .collect()
}

/// The link probe of a login whose row shows that it needs approval. A passing check that ends the need during the probe
/// drops its answer. The final state check and write share one locked read of the state, so a passing check cannot race
/// with a stale probe result. A row in any other state skips the probe, so a probe never records a link failure for a login that
/// works. A probe that finds a concurrent wait has no result, and it records nothing. The answer is whether the probe
/// ran.
async fn probe_waiting_login(
  state_path: &Path,
  login: &BrowserLoginConfig,
) -> anyhow::Result<bool> {
  if login_row_state(state_path, login)? != RowState::NeedsUser {
    return Ok(false);
  }
  let Some(matched) = browser_login::probe_link(login).await? else {
    return Ok(true);
  };
  login_state::record_link_match_if(state_path, &login.name, matched, |state| {
    let hosts = host_auth::host_entries(state)?;
    Ok(login_row(state, &hosts, login, None, timestamps::utc_now())?.state == RowState::NeedsUser)
  })
  .await?;
  Ok(true)
}

/// A row's busy state: the live work that its controls wait on.
/// `web/features/host_auth/templates/host_auth.html` reads the `busy` text, so keep `as_str` in step with it.
#[derive(Clone, Copy)]
enum RowBusy {
  Login,
  Check,
  Idle,
}

impl RowBusy {
  /// The `busy` text of the row's JSON: `login`, `check`, or an empty string when the row is idle.
  fn as_str(self) -> &'static str {
    match self {
      RowBusy::Login => "login",
      RowBusy::Check => "check",
      RowBusy::Idle => "",
    }
  }
}

/// The row's JSON. The page renders its first paint from these fields, and the row route answers them on each refresh.
/// Every text field is ready to show. `expires_unix` and `position` are the sort keys of `table_order`.
fn row_json(row: &Row, position: usize, now: OffsetDateTime) -> anyhow::Result<Value> {
  let approved = approved_text(row, now)?;
  let (expires, expiry_soon) = expires_text(row, now)?;
  let checking = checking::is_checking(&row.id);
  let debug_message = debug_message::message(row)?;
  let busy = match (&row.live, checking) {
    (Some(_), _) => RowBusy::Login,
    (None, true) => RowBusy::Check,
    (None, false) => RowBusy::Idle,
  };
  let checked_text = match &row.checked_at {
    Some(checked) => format!("Checked {}", local_text(checked)?),
    None => String::new(),
  };
  let attempt = row.record.last_attempt.as_ref();
  let last_text = match attempt {
    Some(record) => {
      let label = record.display_label();
      match &record.finished_at {
        Some(finished) => format!("Last attempt: {label}, finished {}.", local_text(finished)?),
        None => format!("Last attempt: {label}."),
      }
    }
    None => String::new(),
  };
  let last_output = match attempt {
    Some(record) if !record.readback_output.is_empty() => record.readback_output.clone(),
    Some(record) => record.last_line.clone(),
    None => String::new(),
  };
  let live = row.live.as_ref();
  let live_text = live.map_or_else(String::new, |attempt| {
    format!(
      "In progress: {}. User code: {}.",
      attempt.phase.label(),
      code_or_none(attempt.user_code())
    )
  });
  // A check shows on its row's button, so the busy line names only a login.
  let busy_text = match busy {
    RowBusy::Login => "A login is in progress.",
    RowBusy::Check | RowBusy::Idle => "",
  };
  let kind = if row.login.is_some() { "login" } else { "host" };
  let login = row.login;
  Ok(json!({
    "id": row.id,
    "kind": kind,
    "name": row.name,
    "alias": row.alias,
    "hostname": row.hostname,
    "label": row.label(),
    "state": row.state.id(),
    "state_label": if row.stale { "Unknown" } else { row.state.label() },
    "detail": row.detail,
    "checked_text": checked_text,
    "approved_text": approved,
    "expires_text": expires,
    "expires_unix": row.expires_at.map(|expires| expires.unix_timestamp()),
    "expiry_soon": expiry_soon,
    "position": position,
    "next": next_step(row),
    "copy_command": host_command(row),
    "debug_message": debug_message,
    "live": live.is_some(),
    "live_text": live_text,
    "live_link": live.and_then(|attempt| attempt.approval_url.clone()).unwrap_or_default(),
    "input_open": live.is_some_and(|attempt| attempt.input_open),
    "input_prompt": login.and_then(|login| login.input_prompt.clone()).unwrap_or_default(),
    "last": attempt.is_some(),
    "last_text": last_text,
    "last_output": last_output,
    "busy": busy.as_str(),
    "busy_text": busy_text,
    "check_url": ROW_CHECK_PATH.replace("{id}", &row.id),
    "row_url": ROW_PATH.replace("{id}", &row.id),
    "start_url": login.map(|login| LOGIN_START_PATH.replace("{name}", &login.name)),
    "input_url": login
      .filter(|login| login.input_prompt.is_some())
      .map(|login| LOGIN_INPUT_PATH.replace("{name}", &login.name)),
  }))
}

fn code_or_none(code: &str) -> &str {
  if code.is_empty() { "not in the link yet" } else { code }
}

/// The instant a login's approval lapses: its last approval plus its configured lifetime. None when the login sets no
/// lifetime, or has no approval to count from.
fn expiry_of(
  lifetime_sec: Option<u64>,
  approved_at: Option<&str>,
) -> anyhow::Result<Option<OffsetDateTime>> {
  let (Some(lifetime), Some(approved)) = (lifetime_sec, approved_at) else {
    return Ok(None);
  };
  Ok(Some(timestamps::parse(approved)? + Duration::seconds(i64::try_from(lifetime)?)))
}

/// The Last approved cell: the approval's local time on one line, and how long ago it was on the next. A host row has
/// no login to approve, and a login with no approval has no time to show.
fn approved_text(row: &Row, now: OffsetDateTime) -> anyhow::Result<String> {
  if row.login.is_none() {
    return Ok(NO_BROWSER_LOGIN.to_string());
  }
  let Some(approved) = row.approved_at.as_deref() else {
    return Ok(NO_APPROVAL.to_string());
  };
  let approved = timestamps::parse(approved)?;
  let ago = format_remaining((now - approved).whole_seconds());
  Ok(format!("{}\n{ago} ago", cell_time(approved)?))
}

/// The local time of a cell. The zone stays on its time's line, so a line break falls only between the date and the time.
fn cell_time(instant: OffsetDateTime) -> anyhow::Result<String> {
  let text = local_text(&isoformat(instant))?;
  let (date_time, zone) = text.rsplit_once(' ').with_context(|| format!("{text:?} has no zone"))?;
  Ok(format!("{date_time}\u{a0}{zone}"))
}

/// The Approval expires cell, and whether the login needs renewing soon: under a quarter of its lifetime left, and at
/// most a day. The expiry is the approval plus the lifetime, so a passed expiry reads as ended whatever the row's state:
/// the state comes from the row's check alone.
fn expires_text(row: &Row, now: OffsetDateTime) -> anyhow::Result<(String, bool)> {
  let Some(login) = row.login else {
    return Ok((NO_BROWSER_LOGIN.to_string(), false));
  };
  let Some(lifetime) = login.lifetime_sec else {
    return Ok((NO_LIFETIME.to_string(), false));
  };
  let Some(expires) = row.expires_at else {
    return Ok((NO_APPROVAL.to_string(), false));
  };
  let when = cell_time(expires)?;
  let left = (expires - now).whole_seconds();
  if left <= 0 {
    return Ok((format!("{when}\nended {} ago", format_remaining(-left)), false));
  }
  let renew_below = (i64::try_from(lifetime)? / 4).min(24 * 3600);
  Ok((format!("{when}\nin {}", format_remaining(left)), left < renew_below))
}

/// The stored instant in the server's zone, as the page shows it.
fn local_text(stamp: &str) -> anyhow::Result<String> {
  Ok(timestamps::local_timestamp(Some(stamp), LocalFormat::DateZone)?.unwrap_or_default())
}

/// The countdown in its two most significant units.
pub fn format_remaining(seconds: i64) -> String {
  let (days, rest) = (seconds / 86400, seconds % 86400);
  let (hours, rest) = (rest / 3600, rest % 3600);
  let minutes = rest / 60;
  if days != 0 {
    format!("{days} d {hours} h")
  } else if hours != 0 {
    format!("{hours} h {minutes} m")
  } else {
    format!("{minutes} m")
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_row_broken_by_a_stored_link_failure_runs_no_link_probe_and_keeps_the_failure() {
    let dir = tempfile::tempdir().expect("a temporary home");
    let state_path = dir.path().join("host_auth.json");
    let mut state = crate::state_file::empty_state();
    state.insert(
      "hosts".to_string(),
      json!([{"alias": "host1", "hostname": "host1.example.internal", "status": "router-rejected", "detail": ""}]),
    );
    state.insert("logins".to_string(), json!({"router-host1": {"link_match": "fail"}}));
    crate::state_file::save_state(&state, &state_path).expect("the state writes");
    let login: BrowserLoginConfig = serde_json::from_value(json!({
      "name": "router-host1",
      "label": "host1 login router",
      "host": "host1",
      "login_command": ["/nonexistent/login"],
      "approval_url_pattern": "https://device\\.example\\S*",
      "readback_command": ["/bin/true"],
    }))
    .expect("the login config parses");

    let ran = probe_waiting_login(&state_path, &login)
      .await
      .expect("a broken row skips its probe without an error");
    assert!(!ran, "a broken row does not probe");
    let kept = crate::state_file::read_state(&state_path).expect("the state reads");
    assert_eq!(
      login_state::login_state(&kept, "router-host1").expect("the record reads").link_match,
      Some(LinkMatch::Fail)
    );
  }

  #[tokio::test]
  async fn a_row_that_needs_approval_runs_its_link_probe() {
    let _slot_lock = crate::test_support::round_slot_lock().lock().await;
    let dir = tempfile::tempdir().expect("a temporary home");
    let state_path = dir.path().join("host_auth.json");
    let mut state = crate::state_file::empty_state();
    state.insert(
      "hosts".to_string(),
      json!([{"alias": "host1", "hostname": "host1.example.internal", "status": "router-rejected", "detail": ""}]),
    );
    crate::state_file::save_state(&state, &state_path).expect("the state writes");
    let login: BrowserLoginConfig = serde_json::from_value(json!({
      "name": "router-host1",
      "label": "host1 login router",
      "host": "host1",
      "login_command": ["/nonexistent/login"],
      "approval_url_pattern": "https://device\\.example\\S*",
      "readback_command": ["/bin/true"],
    }))
    .expect("the login config parses");

    let ran =
      probe_waiting_login(&state_path, &login).await.expect("a row that needs approval probes");
    assert!(ran, "a row that needs approval runs its probe");
    let kept = crate::state_file::read_state(&state_path).expect("the state reads");
    assert_eq!(
      login_state::login_state(&kept, "router-host1").expect("the record reads").link_match,
      Some(LinkMatch::Fail),
      "the probe ran: its missing login command records a failed link"
    );
  }

  #[test]
  fn the_countdown_shows_its_two_largest_units() {
    assert_eq!(format_remaining(3 * 86400 + 21 * 3600 + 59), "3 d 21 h");
    assert_eq!(format_remaining(12 * 3600 + 36 * 60 + 5), "12 h 36 m");
    assert_eq!(format_remaining(9 * 60 + 30), "9 m");
  }

  #[test]
  fn a_row_id_names_a_login_or_a_host_and_nothing_else() {
    assert!(matches!(parse_id("login:router-host1"), Some(RowId::Login("router-host1"))));
    assert!(matches!(parse_id("host:host0"), Some(RowId::Host("host0"))));
    assert!(parse_id("hosts:host0").is_none());
    assert!(parse_id("host0").is_none());
  }

  #[test]
  fn a_stored_link_failure_breaks_only_a_row_that_needs_a_login() {
    let now = timestamps::parse("2026-11-18T16:00:00+00:00").expect("the stamp parses");
    let config = |name: &str| -> BrowserLoginConfig {
      serde_json::from_value(json!({
        "name": name,
        "label": name,
        "login_command": ["/bin/true"],
        "approval_url_pattern": "https://device\\.example\\S*",
        "readback_command": ["/bin/true"],
      }))
      .expect("the login config parses")
    };
    let logins = vec![config("working"), config("needing")];
    let mut state = crate::state_file::empty_state();
    let checked = "2026-11-18T16:00:00+00:00";
    state.insert(
      "logins".to_string(),
      json!({
        "working": {"status": "ok", "detail": "valid", "last_check_at": checked, "link_match": "fail"},
        "needing": {"status": "needs_user", "detail": "not logged in", "last_check_at": checked, "link_match": "fail"},
      }),
    );
    let table = rows(&state, &logins, now).expect("the rows build");
    let row_of = |id: &str| {
      table.iter().find(|row| row["id"] == json!(id)).expect("the row is listed").clone()
    };
    assert_eq!(
      row_of("login:working")["state"],
      json!("ok"),
      "a passing check is not broken by its link failure"
    );
    let needing = row_of("login:needing");
    assert_eq!(
      needing["state"],
      json!("broken"),
      "a row that needs a login with a failed link probe is broken"
    );
    assert_eq!(needing["detail"], json!(LINK_NOT_FOUND_DETAIL));
  }

  #[test]
  fn the_status_route_summary_lists_each_row_once() {
    let rows = vec![
      json!({"id": "login:a", "state": "needs_user"}),
      json!({"id": "login:b", "state": "broken"}),
      json!({"id": "host:c", "state": "unreachable"}),
      json!({"id": "host:d", "state": "ok"}),
    ];
    assert_eq!(summary(&rows), json!({"needs_user": ["login:a"], "broken": ["login:b"]}));
  }

  /// The table of one login named `login`, with its stored status and last approval, and the hosts in `hosts`.
  fn table_of(
    lifetime: Option<u64>,
    status: &str,
    approved: Option<&str>,
    now: OffsetDateTime,
  ) -> Vec<Value> {
    let logins = vec![login_config("login", lifetime)];
    let mut state = crate::state_file::empty_state();
    state.insert(
      "logins".to_string(),
      json!({"login": {"status": status, "detail": "", "last_approved_at": approved}}),
    );
    rows(&state, &logins, now).expect("the rows build")
  }

  fn login_config(name: &str, lifetime: Option<u64>) -> BrowserLoginConfig {
    serde_json::from_value(json!({
      "name": name,
      "label": name,
      "login_command": ["/bin/true"],
      "approval_url_pattern": "https://device\\.example\\S*",
      "readback_command": ["/bin/true"],
      "lifetime_sec": lifetime,
    }))
    .expect("the login config parses")
  }

  #[test]
  fn a_login_with_a_lifetime_and_an_approval_shows_both_times() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let approved = now - Duration::seconds(2 * 86400 + 9 * 3600);
    let row = table_of(Some(7 * 86400), "ok", Some(&isoformat(approved)), now).remove(0);
    assert!(
      row["approved_text"].as_str().expect("the text").ends_with("\n2 d 9 h ago"),
      "{}",
      row["approved_text"]
    );
    let expires = row["expires_text"].as_str().expect("the text");
    assert!(expires.ends_with("\nin 4 d 15 h"), "{expires}");
    assert_eq!(
      row["expires_unix"],
      json!((approved + Duration::seconds(7 * 86400)).unix_timestamp())
    );
    assert_eq!(row["expiry_soon"], json!(false));
  }

  #[test]
  fn an_approval_without_a_lifetime_shows_its_time_and_a_dash_for_the_expiry() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let approved = now - Duration::seconds(5400);
    let row = table_of(None, "ok", Some(&isoformat(approved)), now).remove(0);
    assert!(
      row["approved_text"].as_str().expect("the text").ends_with("\n1 h 30 m ago"),
      "{}",
      row["approved_text"]
    );
    assert_eq!(row["expires_text"], json!(NO_LIFETIME));
    assert_eq!(row["expires_unix"], json!(null));
  }

  #[test]
  fn a_login_never_approved_shows_the_reason_in_each_cell() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let with_lifetime = table_of(Some(86400), "needs_user", None, now).remove(0);
    assert_eq!(with_lifetime["approved_text"], json!(NO_APPROVAL));
    assert_eq!(with_lifetime["expires_text"], json!(NO_APPROVAL));
    let without_lifetime = table_of(None, "needs_user", None, now).remove(0);
    assert_eq!(without_lifetime["approved_text"], json!(NO_APPROVAL));
    assert_eq!(
      without_lifetime["expires_text"],
      json!(NO_LIFETIME),
      "the lifetime is the first missing input"
    );
  }

  #[test]
  fn a_host_row_without_a_login_shows_no_browser_login_in_both_cells() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let mut state = crate::state_file::empty_state();
    state.insert(
      "hosts".to_string(),
      json!([{"alias": "host0", "hostname": "host0.example.internal", "status": "ok"}]),
    );
    let row = rows(&state, &[], now).expect("the rows build").remove(0);
    assert_eq!(row["copy_command"], json!(""), "an available host asks for no command");
    assert_eq!(row["approved_text"], json!(NO_BROWSER_LOGIN));
    assert_eq!(row["expires_text"], json!(NO_BROWSER_LOGIN));
    assert_eq!(row["expires_unix"], json!(null));
  }

  #[test]
  fn a_lifetime_that_passed_reads_ended_and_stays_available_while_the_check_passes() {
    let now = timestamps::parse("2026-11-20T00:00:00+00:00").expect("the stamp parses");
    let approved = Some("2026-11-18T00:16:29+00:00");
    let row = table_of(Some(86400), "ok", approved, now).remove(0);
    assert_eq!(
      row["state"],
      json!("ok"),
      "a passed lifetime with a passing check is still available"
    );
    assert!(
      row["expires_text"].as_str().expect("the text").ends_with("\nended 23 h 43 m ago"),
      "{}",
      row["expires_text"]
    );
    assert_eq!(row["expiry_soon"], json!(false));
    let row = table_of(Some(86400), "needs_user", approved, now).remove(0);
    assert_eq!(row["state"], json!("needs_user"), "a row that no longer answers is not available");
    assert!(
      row["expires_text"].as_str().expect("the text").ends_with("\nended 23 h 43 m ago"),
      "{}",
      row["expires_text"]
    );
  }

  fn last_attempt_row(already_signed_in: bool) -> Value {
    let now = timestamps::parse("2026-12-10T21:00:00+00:00").expect("the stamp parses");
    let logins = vec![login_config("login", None)];
    let mut last_attempt = json!({
      "outcome": "approved",
      "started_at": "2026-12-10T20:00:00+00:00",
      "finished_at": "2026-12-10T20:01:00+00:00",
      "last_line": "",
      "readback_exit": 0,
      "readback_output": ""
    });
    if already_signed_in {
      last_attempt["already_signed_in"] = json!(true);
    }
    let mut state = crate::state_file::empty_state();
    state.insert(
      "logins".to_string(),
      json!({"login": {
        "status": "ok",
        "last_approved_at": "2026-12-10T19:00:00+00:00",
        "last_attempt": last_attempt
      }}),
    );
    rows(&state, &logins, now).expect("the rows build").remove(0)
  }

  #[test]
  fn a_signed_in_attempt_keeps_its_label_in_the_row_and_debug_message() {
    let row = last_attempt_row(true);
    assert!(
      row["last_text"]
        .as_str()
        .expect("the row text")
        .starts_with("Last attempt: already signed in, finished ")
    );
    assert!(
      row["debug_message"]
        .as_str()
        .expect("the debug message")
        .contains("Last attempt: already signed in\n"),
      "{}",
      row["debug_message"]
    );
  }

  #[test]
  fn a_real_approval_keeps_its_label_in_the_row_and_debug_message() {
    let row = last_attempt_row(false);
    assert!(
      row["last_text"]
        .as_str()
        .expect("the row text")
        .starts_with("Last attempt: approved, finished ")
    );
    assert!(
      row["debug_message"]
        .as_str()
        .expect("the debug message")
        .contains("Last attempt: approved\n"),
      "{}",
      row["debug_message"]
    );
  }

  #[test]
  fn a_login_is_soon_under_a_quarter_of_its_lifetime_and_at_most_a_day() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let soon_with = |lifetime: i64, left: i64| {
      let approved = now - Duration::seconds(lifetime - left);
      let row = table_of(
        Some(u64::try_from(lifetime).expect("a lifetime")),
        "ok",
        Some(&isoformat(approved)),
        now,
      );
      row[0]["expiry_soon"].as_bool().expect("the flag")
    };
    assert!(!soon_with(86400, 23 * 3600), "23 h left of a day-long login is not soon");
    assert!(soon_with(86400, 5 * 3600), "5 h left of a day-long login is soon");
    assert!(soon_with(7 * 86400, 23 * 3600), "23 h left of a week-long login is soon");
    assert!(
      !soon_with(7 * 86400, 30 * 3600),
      "the flag caps at 24 h, so 30 h left of a week-long login is not soon"
    );
  }

  #[test]
  fn the_table_lists_needs_user_then_attention_then_unchecked_then_by_expiry_in_config_order() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let ago = |seconds: i64| isoformat(now - Duration::seconds(seconds));
    let logins = vec![
      login_config("unchecked", None),
      login_config("ok-late", Some(7 * 86400)),
      login_config("needs", None),
      login_config("ok-early", Some(86400)),
      login_config("ok-passed", Some(86400)),
      login_config("ok-none", None),
      login_config("broken", Some(86400)),
      login_config("ok-none-2", None),
    ];
    let mut state = crate::state_file::empty_state();
    state.insert(
      "logins".to_string(),
      json!({
        "ok-late": {"status": "ok", "last_approved_at": ago(86400)},
        "needs": {"status": "needs_user", "last_approved_at": null},
        "ok-early": {"status": "ok", "last_approved_at": ago(20 * 3600)},
        "ok-passed": {"status": "ok", "last_approved_at": ago(3 * 86400)},
        "ok-none": {"status": "ok"},
        "broken": {"status": "broken", "last_approved_at": ago(2 * 86400)},
        "ok-none-2": {"status": "ok"},
      }),
    );
    state.insert(
      "hosts".to_string(),
      json!([
        {"alias": "host0", "hostname": "host0.example.internal", "status": "ok"},
        {"alias": "host9", "hostname": "host9.example.internal", "status": "unreachable"},
      ]),
    );
    let table = rows(&state, &logins, now).expect("the rows build");
    let ids: Vec<&str> = table.iter().map(|row| row["id"].as_str().expect("the id")).collect();
    assert_eq!(
      ids,
      [
        "login:needs",
        "login:broken",
        "host:host9",
        "login:unchecked",
        "login:ok-passed",
        "login:ok-early",
        "login:ok-late",
        "login:ok-none",
        "login:ok-none-2",
        "host:host0",
      ]
    );
    let position = |id: &str| {
      table.iter().find(|row| row["id"] == json!(id)).expect("the row")["position"].clone()
    };
    assert_eq!(position("login:needs"), json!(2), "a row keeps its config position");
    assert_eq!(position("host:host9"), json!(9), "host rows follow the logins");
  }

  #[test]
  fn a_host_row_that_needs_the_user_carries_the_command_its_next_step_names() {
    let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
    let mut state = crate::state_file::empty_state();
    state.insert(
      "hosts".to_string(),
      json!([{"alias": "host0", "hostname": "host0.example.internal", "status": "needs-okta"}]),
    );
    let row = rows(&state, &[], now).expect("the rows build").remove(0);
    assert_eq!(row["copy_command"], json!("ssh host0 true"));
    assert!(row["next"].as_str().expect("the next step").contains("ssh host0 true"));
  }

  #[test]
  fn a_status_that_is_not_a_probe_verdict_is_refused() {
    assert_eq!(probe_row_state("ok").expect("a probe verdict"), RowState::Ok);
    assert!(probe_row_state("no-such-verdict").is_err());
  }
}
