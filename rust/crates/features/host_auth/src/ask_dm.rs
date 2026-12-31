//! The direct message of a login ask: one per login when an open session starts to wait for the user to log in.
//!
//! A login ask is a `needs_user` login row, or one whose login is due for renewal, that an open session watches. The
//! login's record keeps `ask_waited_at` from the message until the ask ends: the row stops asking — it reads `ok` and
//! its login is not due — or no open session has waited on the row for [`ASK_END_AFTER`]. A login due for renewal
//! sends a message that names the login's end rather than a session's wait. A login bound to an ssh host, which is
//! never due, shares the `needs_user` message with the host's own: whichever goes first stands for both, and the host's `dm_status` then holds
//! [`HOST_TOLD_BY_ASK`].

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Context;
use charliebot_compat::host_auth_page::login_row_link;
use charliebot_compat::session_links::session_page_path;
use charliebot_core::config::HOST_AUTH_SECTION_KEY;
use charliebot_services::FeatureContext;
use charliebot_services::host_row::{HostLoginRow, LoginRenewal, LoginWait};
use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};

use crate::attention::RowState;
use crate::config::{BrowserLoginConfig, HostAuthConfig, browser_logins, tailscale_check_hosts};
use crate::host_auth::{self, State};
use crate::login_state;
use crate::probe::ProbeStatus;
use crate::rows;
use crate::ssh_config::SshHosts;
use crate::timestamps::{self, isoformat};

/// The `dm_status` of a host whose wait a login ask's message stands for. No probe verdict has this word, so the host
/// sends nothing while it is stored, and a probe that reads `ok` removes it.
pub(crate) const HOST_TOLD_BY_ASK: &str = "login-ask";

/// How long no open session may wait on a row before its told ask has ended.
const ASK_END_AFTER: Duration = Duration::minutes(10);

const NAME_CHARS: usize = 60;
const MESSAGE_CHARS: usize = 300;
const LABEL_CHARS: usize = 80;

/// The rows as `state` leaves them now.
struct Catalog<'a> {
  ssh_hosts: Option<SshHosts>,
  logins: &'a [BrowserLoginConfig],
  check_hosts: &'a [String],
  now: OffsetDateTime,
}

impl Catalog<'_> {
  fn rows(&self, state: &State) -> anyhow::Result<Vec<HostLoginRow>> {
    rows::catalog(state, self.ssh_hosts.as_ref(), self.logins, self.check_hosts, self.now)
  }

  /// The alias that lists the state entry of the host that the row is bound to.
  fn host_of<'r>(&'r self, row: &'r HostLoginRow) -> Option<&'r str> {
    let alias = row.alias.as_deref()?;
    Some(self.ssh_hosts.as_ref().and_then(|hosts| hosts.listed_as(alias)).unwrap_or(alias))
  }
}

/// One round of the login asks: ends the told asks that are over, then sends the message of each ask not told yet.
/// Returns the hosts that a waiting login row covers, which get no host message of their own. A failed send is logged
/// and left for the next round.
pub(crate) async fn ask_step(
  features: &FeatureContext,
  state_path: &Path,
  config_path: &Path,
  now: OffsetDateTime,
) -> anyhow::Result<HashSet<String>> {
  let cfg = features.config.get()?;
  let logins = browser_logins(&cfg)?;
  if logins.is_empty() {
    return Ok(HashSet::new());
  }
  let waits: HashMap<String, LoginWait> = features.hooks.login_waits_reader()?(features)
    .await?
    .into_iter()
    .map(|wait| (wait.login.clone(), wait))
    .collect();
  let check_hosts = tailscale_check_hosts(&cfg);
  let catalog = Catalog {
    ssh_hosts: host_auth::readable_ssh_hosts(config_path),
    logins: &logins,
    check_hosts: &check_hosts,
    now,
  };
  end_and_refresh(state_path, &catalog, &waits)?;

  let settings = cfg.section::<HostAuthConfig>(HOST_AUTH_SECTION_KEY);
  let user = settings
    .slack_dm_user
    .as_deref()
    .filter(|user| settings.enable_slack_dm && !user.trim().is_empty());
  let public_url = cfg.server.public_url.as_deref().unwrap_or("").trim_end_matches('/');
  let state = host_auth::read_state(state_path)?;
  let mut covered = HashSet::new();
  for row in catalog.rows(&state)? {
    let due = matches!(row.renewal, Some(LoginRenewal::Due { .. }));
    let Some(wait) = waits.get(&row.name).filter(|_| row.asks()) else {
      continue;
    };
    let host = catalog.host_of(&row);
    covered.extend(host.map(str::to_string));
    let Some(user) = user else {
      continue;
    };
    if login_state::login_state(&state, &row.name)?.ask_waited_at.is_some() {
      continue;
    }
    if !host_message_sent(&state, host)? {
      let text = if due {
        due_message(user, public_url, &catalog, &row)
      } else {
        message(user, public_url, wait, &row.label)
      };
      let sent = match features.hooks.user_dm_sender() {
        Ok(user_dm) => user_dm(features, user, &text).await,
        Err(error) => Err(error),
      };
      match sent {
        Ok(ts) => tracing::info!(ts = %ts, login = %row.name, "host_auth_login_ask_dm_sent"),
        Err(error) => {
          tracing::error!(login = %row.name, error = %format!("{error:#}"), "host_auth_login_ask_dm_failed");
          continue;
        }
      }
    }
    mark_told(state_path, &catalog, &row.name)?;
  }
  Ok(covered)
}

/// The end of each told ask that is over, and the new waiting time of each one that a session still waits on.
fn end_and_refresh(
  state_path: &Path,
  catalog: &Catalog<'_>,
  waits: &HashMap<String, LoginWait>,
) -> anyhow::Result<()> {
  host_auth::update_state(state_path, |state| {
    let mut changed = false;
    for row in catalog.rows(state)? {
      let Some(waited_at) = login_state::login_state(state, &row.name)?.ask_waited_at else {
        continue;
      };
      let next = if row.state == RowState::Ok && !row.asks() {
        None
      } else if waits.contains_key(&row.name) {
        Some(isoformat(catalog.now))
      } else if catalog.now - timestamps::parse(&waited_at)? >= ASK_END_AFTER {
        None
      } else {
        continue;
      };
      login_state::change_login(state, &row.name, |record| record.ask_waited_at = next)?;
      changed = true;
    }
    Ok((changed, ()))
  })
}

/// The host entry of `alias` in the state.
fn host_entry<'s>(
  state: &'s mut State,
  alias: &str,
) -> anyhow::Result<Option<&'s mut Map<String, Value>>> {
  let hosts =
    state.get_mut("hosts").and_then(Value::as_array_mut).context("hosts array in state")?;
  Ok(
    hosts
      .iter_mut()
      .filter_map(Value::as_object_mut)
      .find(|entry| entry.get("alias").and_then(Value::as_str) == Some(alias)),
  )
}

/// Whether the host's own message already went out for the wait that the host is in.
fn host_message_sent(state: &State, host: Option<&str>) -> anyhow::Result<bool> {
  let Some(host) = host else {
    return Ok(false);
  };
  for entry in host_auth::host_entries(state)? {
    if host_auth::alias_of(entry)? == host {
      let told = host_auth::opt_str(entry, "dm_status")?;
      return Ok(told.is_some_and(|word| word != HOST_TOLD_BY_ASK));
    }
  }
  Ok(false)
}

/// The mark of a told ask, written to the state read now and only while the ask still holds: a row that stopped
/// asking during the send keeps no mark. A bound host that waits, or that its own message told, is marked as told by
/// this ask.
fn mark_told(state_path: &Path, catalog: &Catalog<'_>, name: &str) -> anyhow::Result<()> {
  host_auth::update_state(state_path, |state| {
    let rows = catalog.rows(state)?;
    let Some(row) = rows.iter().find(|row| row.name == name && row.asks()) else {
      return Ok((false, ()));
    };
    login_state::change_login(state, name, |record| {
      record.ask_waited_at = Some(isoformat(catalog.now));
    })?;
    if let Some(host) = catalog.host_of(row)
      && let Some(entry) = host_entry(state, host)?
    {
      let awaits = host_auth::opt_str(entry, "status")?
        .and_then(ProbeStatus::from_word)
        .is_some_and(ProbeStatus::awaits_approval);
      if awaits || entry.contains_key("dm_status") {
        entry.insert("dm_status".to_string(), json!(HOST_TOLD_BY_ASK));
      }
    }
    Ok((true, ()))
  })
}

/// `text` on one line, cut to `limit` characters, with Slack's three control characters escaped.
fn slack_text(text: &str, limit: usize) -> String {
  let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
  let cut = match line.char_indices().nth(limit) {
    Some((end, _)) => format!("{}...", &line[..end]),
    None => line,
  };
  cut.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Slack's link form. A `|` in the name would read as the form's separator.
fn slack_link(url: &str, name: &str, limit: usize) -> String {
  format!("<{url}|{}>", slack_text(name, limit).replace('|', "¦"))
}

fn message(user: &str, public_url: &str, wait: &LoginWait, label: &str) -> String {
  let session = slack_link(
    &format!("{public_url}{}", session_page_path(&wait.session_id)),
    &wait.session_name,
    NAME_CHARS,
  );
  let login =
    slack_link(&format!("{public_url}{}", login_row_link(&wait.login)), label, LABEL_CHARS);
  format!(
    "<@{user}> {session} is waiting for your login.\n{}\nLog in: {login}",
    slack_text(&wait.message, MESSAGE_CHARS)
  )
}

/// The message of a login due for renewal: the login still works and names its end, not a session's wait.
fn due_message(user: &str, public_url: &str, catalog: &Catalog<'_>, row: &HostLoginRow) -> String {
  let login =
    slack_link(&format!("{public_url}{}", login_row_link(&row.name)), &row.label, LABEL_CHARS);
  let label = slack_text(&row.label, LABEL_CHARS);
  match row.renewal.as_ref().and_then(|renewal| renewal.ends_text(catalog.now)) {
    Some(ends) => format!("<@{user}> {label} still works. {ends}\nLog in: {login}"),
    None => format!("<@{user}> {label} still works and is due for renewal.\nLog in: {login}"),
  }
}

#[cfg(test)]
#[path = "ask_dm_tests.rs"]
mod tests;
