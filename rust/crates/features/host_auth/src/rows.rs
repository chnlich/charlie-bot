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
use charliebot_services::host_row::{HostLoginRow, LoginRenewal};
use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};

use crate::attention::{Finding, RowState, classify_row_attention};
use crate::browser_login::{self, LiveAttempt};
use crate::checking::{self, CheckGuard};
use crate::claude_row;
use crate::config::{BrowserLoginConfig, in_check_mode, within_renew_limit};
use crate::debug_message;
use crate::host_auth::{self, AliasNotInConfig, ProbeAnswer, State};
use crate::label_parts::split_label;
use crate::login_state::{self, LinkMatch, LoginState, LoginStatus};
use crate::probe::ProbeStatus;
use crate::readback_rule;
use crate::readback_task;
use crate::route_paths::{LOGIN_INPUT_PATH, LOGIN_START_PATH, ROW_CHECK_PATH, ROW_PATH};
use crate::row::{Row, asks_user, host_command, next_step};
use crate::ssh_config::SshHosts;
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

/// The alias that lists the state entry of the host which `alias` names. With no readable ssh config, `alias` itself.
fn entry_alias<'a>(ssh_hosts: Option<&'a SshHosts>, alias: &'a str) -> &'a str {
  ssh_hosts.and_then(|hosts| hosts.listed_as(alias)).unwrap_or(alias)
}

/// Whether the login that renews the host listed as `listed` is on demand.
pub(crate) fn renewed_on_demand(
  logins: &[BrowserLoginConfig],
  ssh_hosts: Option<&SshHosts>,
  listed: &str,
) -> bool {
  logins.iter().any(|login| {
    login.on_demand
      && login
        .host
        .as_deref()
        .is_some_and(|alias| alias == listed || entry_alias(ssh_hosts, alias) == listed)
  })
}

/// The row of a configured login. A host-bound login's availability is its host's probe, unless its own check stands
/// broken, which a failed start does. A login with no host shows its own check. A stored link failure then breaks a row
/// that needs a login: a login that works has nothing to approve, so its failure counts for nothing. A login whose alias
/// the readable ssh config does not hold is broken whatever the state file holds.
fn login_row<'a>(
  state: &State,
  hosts: &[&Map<String, Value>],
  ssh_hosts: Option<&SshHosts>,
  login: &'a BrowserLoginConfig,
  live: Option<LiveAttempt>,
  now: OffsetDateTime,
) -> anyhow::Result<Row<'a>> {
  let record = login_state::login_state(state, &login.name)?;
  let host = match &login.host {
    Some(alias) => host_of(hosts, entry_alias(ssh_hosts, alias))?,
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
    alias_missing: false,
    renewable_after: None,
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
    let ends_at;
    (row.state, row.detail, ends_at) = claude_row::state(config_dir, now);
    row.expires_at = ends_at.or(row.expires_at);
    row.checked_at = None;
  } else if row.state == RowState::NeedsUser && record.link_match == Some(LinkMatch::Fail) {
    row.state = classify_row_attention(Finding::LinkNotFound);
    row.detail = LINK_NOT_FOUND_DETAIL.to_string();
  }
  if let (Some(alias), Some(ssh_hosts)) = (&login.host, ssh_hosts)
    && ssh_hosts.position(alias).is_none()
  {
    let missing = AliasNotInConfig { alias: alias.clone() };
    row.state = RowState::Broken;
    row.detail = format!("browser login {:?}: {missing}", login.name);
    row.checked_at = None;
    row.stale = false;
    row.alias_missing = true;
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
fn login_row_state(
  state_path: &Path,
  ssh_hosts: Option<&SshHosts>,
  login: &BrowserLoginConfig,
) -> anyhow::Result<RowState> {
  let state = host_auth::read_state(state_path)?;
  let hosts = host_auth::host_entries(&state)?;
  Ok(login_row(&state, &hosts, ssh_hosts, login, None, timestamps::utc_now())?.state)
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
    alias_missing: false,
    renewable_after: None,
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
  ssh_hosts: Option<&SshHosts>,
  logins: &[BrowserLoginConfig],
  check_hosts: &[String],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<Value>> {
  let mut table: Vec<(usize, Row)> =
    config_order(state, ssh_hosts, logins, now)?.into_iter().enumerate().collect();
  for (_, row) in &mut table {
    if let Some(login) = row.login
      && in_check_mode(login, check_hosts)
    {
      row.approved_at = approval_of(state, logins, check_hosts, login)?;
      row.expires_at = expiry_of(login.lifetime_sec, row.approved_at.as_deref())?;
      if renew_soon(row, now) {
        row.renewable_after = row.expires_at.map(cell_time).transpose()?;
      }
    }
  }
  table.sort_by_key(|(_, row)| table_order(row, now));
  table.iter().map(|(position, row)| row_json(row, *position, now)).collect()
}

/// The table's rows in config order: the logins, then the ssh hosts that no login renews.
pub(crate) fn config_order<'a>(
  state: &State,
  ssh_hosts: Option<&SshHosts>,
  logins: &'a [BrowserLoginConfig],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<Row<'a>>> {
  let hosts = host_auth::host_entries(state)?;
  let mut table: Vec<Row> = Vec::new();
  for login in logins {
    let live = browser_login::live_attempt(&login.name);
    table.push(login_row(state, &hosts, ssh_hosts, login, live, now)?);
  }
  for entry in &hosts {
    let listed = host_auth::alias_of(entry)?;
    let renewed = logins
      .iter()
      .filter_map(|login| login.host.as_deref())
      .any(|alias| alias == listed || entry_alias(ssh_hosts, alias) == listed);
    if !renewed {
      table.push(host_row(entry, now)?);
    }
  }
  Ok(table)
}

/// Whether the row's login needs renewing soon: the login is not on demand, the row is otherwise available, and its
/// end lies within the renew limit ([`within_renew_limit`]).
fn renew_soon(row: &Row, now: OffsetDateTime) -> bool {
  let Some(expires) = row.expires_at else {
    return false;
  };
  let lifetime_sec = row.login.and_then(|login| login.lifetime_sec);
  !row.on_demand() && row.state == RowState::Ok && within_renew_limit(lifetime_sec, expires, now)
}

/// What the row says about renewing its login while it reads `ok`: the one verdict the page's `expiry_soon` mark,
/// the watch registration, the wait, the ask and the message share.
/// A login bound to an ssh host reads [`LoginRenewal::Held`] in the renew window: its row reads `ok` because the host
/// accepts connections, so a Start gets in without a link and renews nothing (Tailscale check mode, and an ssh login
/// router). Any other login in the window reads [`LoginRenewal::Due`]. A login whose end passed under a cached `ok`
/// from before that end reads [`LoginRenewal::Overdue`], a host-bound one too. A check that read `ok` after the end
/// shows a login that works whatever end is recorded, as after a renewal in a terminal. A Claude row stores no check
/// time: its file is read live, so its end stands. Every other row reads `None`.
fn renewal(row: &Row, now: OffsetDateTime) -> anyhow::Result<Option<LoginRenewal>> {
  let Some(ends_at) = row.expires_at else {
    return Ok(None);
  };
  if row.state != RowState::Ok || row.on_demand() {
    return Ok(None);
  }
  if ends_at <= now {
    let checked_at = row.checked_at.as_deref().map(timestamps::parse).transpose()?;
    let read_since_end = checked_at.is_some_and(|at| at > ends_at);
    return Ok((!read_since_end).then_some(LoginRenewal::Overdue { ends_at }));
  }
  if !renew_soon(row, now) {
    return Ok(None);
  }
  let host_bound = row.login.is_some_and(|login| login.host.is_some());
  Ok(Some(if host_bound { LoginRenewal::Held } else { LoginRenewal::Due { ends_at } }))
}

/// The table's sort key, the rule `orderOf` in host_auth.html repeats from the row's `state`, `on_demand`,
/// `expiry_soon`, `expires_unix` and `position`. The groups are: needs the user, broken or unreachable, renew soon (which
/// sorts by its expiry), on demand and ended, not checked, available with an expiry (which sorts by it), available
/// without one, on demand and available. A row on demand asks for nothing, so it needs the user in no group and never
/// renews soon. The expiry counts in whole seconds, the precision the page sorts at. The sort is stable, so config order
/// breaks the rest of each tie.
fn table_order(row: &Row, now: OffsetDateTime) -> (u8, Option<i64>) {
  let expires = row.expires_at.map(OffsetDateTime::unix_timestamp);
  match row.state {
    RowState::NeedsUser if row.on_demand() => (3, None),
    RowState::NeedsUser => (0, None),
    RowState::Broken | RowState::Unreachable => (1, None),
    RowState::Ok if renew_soon(row, now) => (2, expires),
    RowState::Unchecked => (4, None),
    RowState::Ok if row.on_demand() => (7, None),
    RowState::Ok if expires.is_some() => (5, expires),
    RowState::Ok => (6, None),
  }
}

/// The row of `id` in the table, or `None` when the table has no such row.
pub fn row(
  state: &State,
  ssh_hosts: Option<&SshHosts>,
  logins: &[BrowserLoginConfig],
  check_hosts: &[String],
  id: &str,
  now: OffsetDateTime,
) -> anyhow::Result<Option<Value>> {
  Ok(
    rows(state, ssh_hosts, logins, check_hosts, now)?
      .into_iter()
      .find(|row| row["id"] == json!(id)),
  )
}

/// The approval time that the rows and the Start answer count `login`'s end from. For a Tailscale check-mode login it
/// is the newest recorded approval among the check-mode logins of `logins` with the same lifetime, its own included.
/// Any other login has its own.
///
/// Observed on 2026-12-29: after an approval on one check-mode host, a new connection to another host under the same
/// check rule worked without an approval of its own. The config names no check rule, so an equal lifetime stands for it.
fn approval_of(
  state: &State,
  logins: &[BrowserLoginConfig],
  check_hosts: &[String],
  login: &BrowserLoginConfig,
) -> anyhow::Result<Option<String>> {
  if !in_check_mode(login, check_hosts) {
    return Ok(login_state::login_state(state, &login.name)?.last_approved_at);
  }
  let mut newest: Option<(OffsetDateTime, String)> = None;
  for other in logins {
    if !in_check_mode(other, check_hosts) || other.lifetime_sec != login.lifetime_sec {
      continue;
    }
    let Some(approved) = login_state::login_state(state, &other.name)?.last_approved_at else {
      continue;
    };
    let at = timestamps::parse(&approved)?;
    if newest.as_ref().is_none_or(|(newest_at, _)| at > *newest_at) {
      newest = Some((at, approved));
    }
  }
  Ok(newest.map(|(_, approved)| approved))
}

/// The recorded approval end of a Tailscale check-mode login, as the row shows it, while that end lies ahead. `None`
/// for any other login.
pub(crate) fn pending_check_end(
  state: &State,
  logins: &[BrowserLoginConfig],
  login: &BrowserLoginConfig,
  check_hosts: &[String],
  now: OffsetDateTime,
) -> anyhow::Result<Option<String>> {
  if !in_check_mode(login, check_hosts) {
    return Ok(None);
  }
  let approved = approval_of(state, logins, check_hosts, login)?;
  expiry_of(login.lifetime_sec, approved.as_deref())?
    .filter(|end| *end > now)
    .map(cell_time)
    .transpose()
}

/// The ids of the rows that need the user, the rows that are broken, and the logins due for renewal. The lists share
/// no row: a due login still reads `ok`.
pub fn summary(rows: &[Value], due: &[String]) -> Value {
  let ids = |wanted: fn(&Value) -> bool| {
    rows.iter().filter(|row| wanted(row)).map(|row| row["id"].clone()).collect::<Vec<Value>>()
  };
  json!({
    (RowState::NeedsUser.id()): ids(|row| {
      asks_user(row["state"].as_str().unwrap_or_default(), row["on_demand"] == json!(true))
    }),
    (RowState::Broken.id()): ids(|row| row["state"] == json!(RowState::Broken.id())),
    "due_for_renewal": due,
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
          probe_waiting_login(state_path, config_path, login).await?;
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

/// The configured login rows as the cached state gives them, in config order, with no live probe. `check_hosts` is the
/// `host_auth.tailscale_check_hosts` list: a row on a listed alias counts its end from the newest approval of its check rule, the end the page's
/// `renewable_after` names.
pub fn catalog(
  state: &State,
  ssh_hosts: Option<&SshHosts>,
  logins: &[BrowserLoginConfig],
  check_hosts: &[String],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<HostLoginRow>> {
  let hosts = host_auth::host_entries(state)?;
  logins
    .iter()
    .map(|login| {
      let mut row = login_row(state, &hosts, ssh_hosts, login, None, now)?;
      if in_check_mode(login, check_hosts) {
        let approved = approval_of(state, logins, check_hosts, login)?;
        row.expires_at = expiry_of(login.lifetime_sec, approved.as_deref())?;
      }
      let renewal = renewal(&row, now)?;
      Ok(HostLoginRow {
        name: login.name.clone(),
        label: login.label.clone(),
        alias: login.host.clone(),
        state: row.state,
        detail: row.detail,
        approved_at: row.approved_at,
        renewal,
      })
    })
    .collect()
}

/// The ids of the login rows whose login is due for renewal or has passed its end under the cached `ok`, in config
/// order: the `summary` list the daily check watches beside `needs_user`.
pub fn renewal_due(
  state: &State,
  ssh_hosts: Option<&SshHosts>,
  logins: &[BrowserLoginConfig],
  check_hosts: &[String],
  now: OffsetDateTime,
) -> anyhow::Result<Vec<String>> {
  Ok(
    catalog(state, ssh_hosts, logins, check_hosts, now)?
      .into_iter()
      .filter(|row| {
        matches!(row.renewal, Some(LoginRenewal::Due { .. } | LoginRenewal::Overdue { .. }))
      })
      .map(|row| login_row_id(&row.name))
      .collect(),
  )
}

/// The link probe of a login whose row shows that it needs approval. A passing check that ends the need during the probe
/// drops its answer. The final state check and write share one locked read of the state, so a passing check cannot race
/// with a stale probe result. A row in any other state skips the probe, so a probe never records a link failure for a login that
/// works. A probe that finds a concurrent wait has no result, and it records nothing. The answer is whether the probe
/// ran.
async fn probe_waiting_login(
  state_path: &Path,
  config_path: &Path,
  login: &BrowserLoginConfig,
) -> anyhow::Result<bool> {
  let ssh_hosts = host_auth::readable_ssh_hosts(config_path);
  if login_row_state(state_path, ssh_hosts.as_ref(), login)? != RowState::NeedsUser {
    return Ok(false);
  }
  let Some(matched) = browser_login::probe_link(login).await? else {
    return Ok(true);
  };
  login_state::record_link_match_if(state_path, &login.name, matched, |state| {
    let hosts = host_auth::host_entries(state)?;
    let row = login_row(state, &hosts, ssh_hosts.as_ref(), login, None, timestamps::utc_now())?;
    Ok(row.state == RowState::NeedsUser)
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
  let expires = expires_text(row, now)?;
  let expiry_soon = renew_soon(row, now);
  let state_label = match (row.stale, expiry_soon, row.on_demand(), row.state) {
    (true, ..) => "Unknown",
    (false, true, ..) => "Renew soon",
    (false, false, true, RowState::Ok) => "Available · on demand",
    (false, false, true, RowState::NeedsUser) => "Ended · on demand",
    (false, false, ..) => row.state.label(),
  };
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
  let label = row.label();
  let (label_name, label_note) = split_label(label);
  let kind = if row.login.is_some() { "login" } else { "host" };
  let login = row.login;
  Ok(json!({
    "id": row.id,
    "kind": kind,
    "name": row.name,
    "alias": row.alias,
    "hostname": row.hostname,
    "label_name": label_name,
    "label_note": label_note,
    "state": row.state.id(),
    "state_label": state_label,
    "detail": row.detail,
    "checked_text": checked_text,
    "approved_text": approved,
    "expires_text": expires,
    "expires_unix": row.expires_at.map(|expires| expires.unix_timestamp()),
    "expiry_soon": expiry_soon,
    "on_demand": row.on_demand(),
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

/// The Approval expires cell. A passed expiry reads as ended whatever the row's state: the state comes from the row's
/// check alone.
fn expires_text(row: &Row, now: OffsetDateTime) -> anyhow::Result<String> {
  let Some(login) = row.login else {
    return Ok(NO_BROWSER_LOGIN.to_string());
  };
  let Some(expires) = row.expires_at else {
    let missing = if login.lifetime_sec.is_some() { NO_APPROVAL } else { NO_LIFETIME };
    return Ok(missing.to_string());
  };
  let when = cell_time(expires)?;
  let left = (expires - now).whole_seconds();
  Ok(if left <= 0 {
    format!("{when}\nended {} ago", format_remaining(-left))
  } else {
    format!("{when}\nin {}", format_remaining(left))
  })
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
#[path = "rows_tests.rs"]
mod tests;
