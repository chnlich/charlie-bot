//! The state file and the probe round.
//!
//! A round probes every host whose backoff has run out, publishes the result to `<home>/host_auth.json`, and holds
//! the `probe_running` claim while it probes. The remote side sees one read-only command per probe. A probe that
//! changes a host to `ok` from a router rejection or an interactive check approves the host's bound login.

use std::collections::HashMap;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::future::Future;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::{home, ssh};
use charliebot_services::hooks::HostLogin;
use futures_util::future::join_all;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::config::{self, BrowserLoginConfig, login_bound_to};
use crate::login_state;
use crate::probe::{ProbeStatus, build_detail, classify, probe_host_fresh};
use crate::ssh_config::{self, SshHosts};
use crate::tailscale_borrow::{self, Borrow};
use crate::timestamps::{self, isoformat};

#[cfg(test)]
pub use crate::state_file::empty_state;
#[cfg(test)]
pub(crate) use crate::state_file::save_state;
pub use crate::state_file::{
  PROBE_INTERVAL_SEC, RoundSlot, State, load_state, read_state, update_state,
};

pub const BLOCKED_BACKOFF_SEC: i64 = 21600;

pub const STATE_FILENAME: &str = "host_auth.json";

/// The state file of this profile and the operator's ssh config: the two paths a round reads.
pub fn default_paths() -> anyhow::Result<(PathBuf, PathBuf)> {
  Ok((default_state_path()?, ssh_config_path()))
}

pub fn default_state_path() -> anyhow::Result<PathBuf> {
  Ok(home::charliebot_home_dir()?.join(STATE_FILENAME))
}

/// The operator's ssh config, whose `Host` blocks name the probed aliases.
pub fn ssh_config_path() -> PathBuf {
  ssh::ssh_dir().join("config")
}

/// The verdict that the entry's stored `status` word names, or `None` when the entry holds no probe verdict.
fn stored_verdict(entry: &Map<String, Value>) -> Option<ProbeStatus> {
  entry.get("status").and_then(Value::as_str).and_then(ProbeStatus::from_word)
}

/// `host_due`: whether the host's backoff has run out. A host with no record, or with no probe yet, is always due.
pub fn host_due(entry: Option<&Map<String, Value>>, now: OffsetDateTime) -> anyhow::Result<bool> {
  let Some(entry) = entry else {
    return Ok(true);
  };
  let Some(last) = opt_str(entry, "last_probe_at")? else {
    return Ok(true);
  };
  let held = stored_verdict(entry) == Some(ProbeStatus::NeedsOkta);
  let period = if held { BLOCKED_BACKOFF_SEC } else { PROBE_INTERVAL_SEC };
  let last = timestamps::parse(last)?;
  Ok((now - last).whole_microseconds() >= i128::from(period) * 1_000_000)
}

/// `apply_probe_result`: fold one probe into the host's entry. Returns whether the probe approves the host's login: the
/// answer is `ok` and the host held a router rejection or an interactive check before it.
pub fn apply_probe_result(
  entry: &mut Map<String, Value>,
  status: ProbeStatus,
  detail: &str,
  probed: &str,
) -> bool {
  let previous = stored_verdict(entry);
  entry.insert("status".to_string(), json!(status.as_str()));
  entry.insert("detail".to_string(), json!(detail));
  entry.insert("last_probe_at".to_string(), json!(probed));
  tailscale_borrow::clear_skip(entry);
  if status == ProbeStatus::Ok {
    entry.insert("last_ok_at".to_string(), json!(probed));
    entry.remove("dm_status");
  }
  if previous != Some(status) {
    entry.insert("last_change_at".to_string(), json!(probed));
  }
  status == ProbeStatus::Ok
    && matches!(previous, Some(ProbeStatus::RouterRejected | ProbeStatus::NeedsInteractiveAuth))
}

/// `fold_probe`: apply one probe to the host at `index`, which `names` are the aliases of. A probe that approves the host
/// records the approval on each login bound to one of them, when `stamp_approval` is set. An ok probe clears such a
/// login's stored `broken` status and its stored link result, since the host answering ok is the login's availability. The records are part of the same state
/// write. A probe that started before the stored verdict's probe is dropped: a round and a cron gate probe the same host
/// concurrently, and the earlier answer must not overwrite the later one.
fn fold_probe(
  state: &mut State,
  logins: &[BrowserLoginConfig],
  index: usize,
  names: &[&str],
  verdict: (ProbeStatus, &str),
  probed: &str,
  stamp_approval: bool,
) -> anyhow::Result<()> {
  let entry = host_entry_mut(state, index)?;
  if let Some(stored) = opt_str(entry, "last_probe_at")?
    && timestamps::parse(stored)? > timestamps::parse(probed)?
  {
    return Ok(());
  }
  let approved = apply_probe_result(entry, verdict.0, verdict.1, probed);
  for name in names.iter().filter_map(|alias| login_bound_to(logins, alias)) {
    if approved && stamp_approval {
      login_state::change_login(state, name, |record| {
        record.last_approved_at = Some(probed.to_string())
      })?;
    }
    if verdict.0 == ProbeStatus::Ok {
      login_state::clear_broken(state, name)?;
      login_state::clear_after_host_ok(state, name)?;
    }
  }
  Ok(())
}

/// The string at `key`, or `None` when the key is absent or null. Any other type is an error.
pub fn opt_str<'a>(entry: &'a Map<String, Value>, key: &str) -> anyhow::Result<Option<&'a str>> {
  match entry.get(key) {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(text)) => Ok(Some(text)),
    Some(other) => anyhow::bail!("host entry field {key} holds {other}, not a string"),
  }
}

/// The host entries of the state, in file order.
pub fn host_entries(state: &State) -> anyhow::Result<Vec<&Map<String, Value>>> {
  let hosts =
    state.get("hosts").and_then(Value::as_array).context("the state holds no host list")?;
  hosts.iter().map(|entry| entry.as_object().context("a host entry is not an object")).collect()
}

pub fn alias_of(entry: &Map<String, Value>) -> anyhow::Result<&str> {
  entry.get("alias").and_then(Value::as_str).context("a host entry has no string alias")
}

/// The login record of a host that a probe has answered, or `None` for a host no probe has answered yet.
fn host_login(entry: &Map<String, Value>) -> anyhow::Result<Option<HostLogin>> {
  let alias = alias_of(entry)?;
  let Some(status) = opt_str(entry, "status")? else {
    return Ok(None);
  };
  let detail = opt_str(entry, "detail")?
    .with_context(|| format!("host {alias} has a status but no detail"))?;
  let last_change_at = opt_str(entry, "last_change_at")?
    .with_context(|| format!("host {alias} has a status but no last_change_at"))?;
  Ok(Some(HostLogin {
    alias: alias.to_string(),
    status: status.to_string(),
    detail: detail.to_string(),
    last_change_at: last_change_at.to_string(),
    awaits_approval: stored_verdict(entry).is_some_and(ProbeStatus::awaits_approval),
  }))
}

/// The login records of the probed hosts, in state order. A host that the ssh config names by several aliases has one
/// record per alias, so a reader finds it under the alias it holds.
pub fn host_logins(state: &State, ssh_hosts: Option<&SshHosts>) -> anyhow::Result<Vec<HostLogin>> {
  let mut logins = Vec::new();
  for entry in host_entries(state)? {
    let Some(login) = host_login(entry)? else {
      continue;
    };
    if let Some(hosts) = ssh_hosts
      && let Some(position) = hosts.position(&login.alias)
    {
      let others = hosts.names(position).filter(|name| *name != login.alias);
      logins.extend(others.map(|name| HostLogin { alias: name.to_string(), ..login.clone() }));
    }
    logins.push(login);
  }
  Ok(logins)
}

fn new_entry(alias: &str, hostname: &str) -> Map<String, Value> {
  let Value::Object(entry) = json!({
    "alias": alias,
    "hostname": hostname,
    "status": null,
    "detail": "",
    "last_probe_at": null,
    "last_change_at": null,
    "last_ok_at": null,
  }) else {
    unreachable!("an object literal builds an object");
  };
  entry
}

/// `state`'s host list, rebuilt in config order. The config alone decides the set. An existing entry keeps
/// its history and takes the config's `HostName`.
fn merge_hosts(state: &mut State, host_list: &[(String, String)]) -> anyhow::Result<()> {
  let mut previous: HashMap<String, Map<String, Value>> = HashMap::new();
  for entry in host_entries(state)? {
    previous.insert(alias_of(entry)?.to_string(), entry.clone());
  }
  let mut merged = Vec::with_capacity(host_list.len());
  for (alias, hostname) in host_list {
    let mut entry = previous.remove(alias.as_str()).unwrap_or_else(|| new_entry(alias, hostname));
    entry.insert("hostname".to_string(), json!(hostname));
    merged.push(Value::Object(entry));
  }
  state.insert("hosts".to_string(), Value::Array(merged));
  state.insert("interval_sec".to_string(), json!(PROBE_INTERVAL_SEC));
  Ok(())
}

fn host_entry_mut(state: &mut State, index: usize) -> anyhow::Result<&mut Map<String, Value>> {
  let hosts =
    state.get_mut("hosts").and_then(Value::as_array_mut).context("the state holds no host list")?;
  hosts
    .get_mut(index)
    .and_then(Value::as_object_mut)
    .context("a merged host entry is not an object")
}

/// The indices, in config order, of the hosts this round probes: all of them when `force`, else those due.
fn due_indices(
  state: &State,
  host_list: &[(String, String)],
  force: bool,
  now: OffsetDateTime,
) -> anyhow::Result<Vec<usize>> {
  let mut entries: HashMap<&str, &Map<String, Value>> = HashMap::new();
  for entry in host_entries(state)? {
    entries.insert(alias_of(entry)?, entry);
  }
  let mut due = Vec::new();
  let indexed_hosts = host_list.iter().enumerate();
  for (index, (alias, _)) in indexed_hosts {
    if force || host_due(entries.get(alias.as_str()).copied(), now)? {
      due.push(index);
    }
  }
  Ok(due)
}

/// The ssh config's hosts. A missing file holds none. The file is read as UTF-8.
fn read_config_hosts(path: &Path) -> anyhow::Result<SshHosts> {
  match fs::read_to_string(path) {
    Ok(text) => ssh_config::parse_hosts(&text),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(SshHosts::default()),
    Err(error) => Err(error.into()),
  }
}

/// The ssh config's hosts for a read that judges no alias without the file: `None` when the file is absent or cannot be
/// read.
pub fn readable_ssh_hosts(path: &Path) -> Option<SshHosts> {
  match fs::read_to_string(path)
    .map_err(anyhow::Error::from)
    .and_then(|text| ssh_config::parse_hosts(&text))
  {
    Ok(hosts) => Some(hosts),
    Err(error) => {
      tracing::debug!(path = %path.display(), error = %format!("{error:#}"), "host_auth_ssh_config_unread");
      None
    }
  }
}

/// The aliases of the hosts in Tailscale's check mode: the listed ones, and every other alias of the same hosts, so no
/// second name opens a connection that the listed name would not.
pub fn check_mode_hosts(cfg: &CharlieBotConfig, config_path: &Path) -> Vec<String> {
  let listed = config::tailscale_check_hosts(cfg);
  match readable_ssh_hosts(config_path) {
    Some(hosts) => hosts.with_every_name(&listed),
    None => listed,
  }
}

/// `probe_running` while a round probes. The round sets it in its first locked write, and the round's last write clears it.
/// A drop clears it too when the round ends early, so a cancelled or failed round never leaves it set.
struct ProbeClaim<'a> {
  path: &'a Path,
  released: bool,
}

impl<'a> ProbeClaim<'a> {
  fn new(path: &'a Path) -> ProbeClaim<'a> {
    ProbeClaim { path, released: false }
  }

  /// The round's last write: `change` applies to the fresh state, and the claim is cleared in the same write.
  fn finish<T>(
    mut self,
    change: impl FnOnce(&mut State) -> anyhow::Result<T>,
  ) -> anyhow::Result<T> {
    let result = update_state(self.path, |state| {
      state.insert("probe_running".to_string(), json!(false));
      let result = change(state)?;
      Ok((true, result))
    })?;
    self.released = true;
    Ok(result)
  }
}

impl Drop for ProbeClaim<'_> {
  fn drop(&mut self) {
    if self.released {
      return;
    }
    let cleared = update_state(self.path, |state| {
      state.insert("probe_running".to_string(), json!(false));
      Ok((true, ()))
    });
    if let Err(error) = cleared {
      tracing::error!(path = %self.path.display(), error = %format!("{error:#}"), "host_auth_probe_claim_clear_failed");
    }
  }
}

/// `run_round`: probe the hosts that are due (every host when `force`), then publish the state. The listed hosts answer
/// through `borrow`, and the other hosts through a fresh connection.
pub async fn run_round(
  force: bool,
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  borrow: &Borrow,
) -> anyhow::Result<State> {
  run_round_with(force, state_path, config_path, logins, borrow, probe_host_fresh).await
}

/// [`run_round`] with the probe as a parameter, so the round can be driven without ssh.
pub async fn run_round_with<P, F>(
  force: bool,
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  borrow: &Borrow,
  probe: P,
) -> anyhow::Result<State>
where
  P: Fn(String) -> F,
  F: Future<Output = io::Result<(i32, String)>>,
{
  run_round_with_now(force, state_path, config_path, logins, borrow, timestamps::utc_now(), probe)
    .await
}

/// [`run_round_with`] with an explicit clock, for paused-clock verification. A listed host with no open master is not
/// probed: its entry keeps its last probe and records the skip reason.
pub async fn run_round_with_now<P, F>(
  force: bool,
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  borrow: &Borrow,
  now: OffsetDateTime,
  probe: P,
) -> anyhow::Result<State>
where
  P: Fn(String) -> F,
  F: Future<Output = io::Result<(i32, String)>>,
{
  let ssh_hosts = read_config_hosts(config_path)?;
  let host_list = ssh_hosts.hosts();
  // The due set and the claim come from one locked read, so a verdict that a cron gate wrote a moment before is not probed
  // again on its account.
  let (due, state) = update_state(state_path, |state| {
    let due = due_indices(state, host_list, force, now)?;
    if due.is_empty() {
      merge_hosts(state, host_list)?;
    }
    state.insert("probe_running".to_string(), json!(!due.is_empty()));
    Ok((true, (due, state.clone())))
  })?;
  if due.is_empty() {
    tracing::info!(hosts = host_list.len(), probed = 0, forced = force, "host_auth_probe_round");
    return Ok(state);
  }
  // No write lock is held across the probes: a cron gate's probe writes its verdict while they run.
  let claim = ProbeClaim::new(state_path);
  // A host with a bound login is probed under the alias that the login states.
  let probed_as = |index: usize| {
    ssh_hosts
      .names(index)
      .find(|name| login_bound_to(logins, name).is_some())
      .unwrap_or(&host_list[index].0)
  };
  let results = join_all(due.iter().map(|&index| borrow.answer(&probe, probed_as(index))))
    .await
    .into_iter()
    .collect::<io::Result<Vec<_>>>()?;
  let probed = isoformat(now);
  let state = claim.finish(|state| {
    merge_hosts(state, host_list)?;
    for (&index, result) in due.iter().zip(&results) {
      let Some((returncode, output)) = result else {
        tailscale_borrow::record_skip(host_entry_mut(state, index)?);
        continue;
      };
      fold_probe(
        state,
        logins,
        index,
        &ssh_hosts.names(index).collect::<Vec<_>>(),
        (classify(*returncode, output), &build_detail(*returncode, output)),
        &probed,
        true,
      )?;
    }
    // The header's last probe is the round's time only when a probe ran; a round that only skipped listed hosts keeps it.
    if results.iter().any(Option::is_some) {
      state.insert("probed_at".to_string(), json!(probed));
    }
    Ok(state.clone())
  })?;
  tracing::info!(
    hosts = host_list.len(),
    probed = due.len(),
    forced = force,
    "host_auth_probe_round"
  );
  Ok(state)
}

/// The answer of one single-host probe: the host's record, and the probe's return code.
#[derive(Debug)]
pub struct ProbeAnswer {
  pub login: HostLogin,
  pub returncode: i32,
}

/// `probe_alias_with`: probe one host of the ssh config over a new connection, then write its verdict into the state
/// and return the host's record. A verdict that approves the host records the approval on the login bound to it in
/// `logins`. The verdict is written under the state's write lock, after the state is read there, so a round that writes
/// meanwhile cannot publish a state that drops this verdict. No lock is held across the probe.
pub async fn probe_alias_with<P, F>(
  state_path: &Path,
  config_path: &Path,
  alias: &str,
  logins: &[BrowserLoginConfig],
  probe: P,
) -> anyhow::Result<ProbeAnswer>
where
  P: Fn(String) -> F,
  F: Future<Output = io::Result<(i32, String)>>,
{
  probe_alias_stamping(state_path, config_path, alias, logins, probe, true).await
}

/// A probe of an ssh alias that the config does not hold. No connection is made. The state has already dropped the
/// alias: the config alone decides the listed hosts.
#[derive(Debug)]
pub struct AliasNotInConfig {
  pub alias: String,
}

impl Display for AliasNotInConfig {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    write!(f, "host alias {:?} is not in the ssh config", self.alias)
  }
}

impl std::error::Error for AliasNotInConfig {}

/// Writes the state's host list from `host_list`. The state is read under the write lock, so a verdict that a round or a
/// gate writes meanwhile is kept.
fn sync_hosts(state_path: &Path, host_list: &[(String, String)]) -> anyhow::Result<()> {
  update_state(state_path, |state| {
    merge_hosts(state, host_list)?;
    Ok((true, ()))
  })
}

/// The ssh config's hosts, and the position of the one that `alias` names. An alias that the config does not hold syncs the
/// state's host list from the config, which drops the alias, and fails with [`AliasNotInConfig`]. No connection is made.
pub(crate) fn config_host_position(
  state_path: &Path,
  config_path: &Path,
  alias: &str,
) -> anyhow::Result<(SshHosts, usize)> {
  let ssh_hosts = read_config_hosts(config_path)?;
  match ssh_hosts.position(alias) {
    Some(index) => Ok((ssh_hosts, index)),
    None => {
      sync_hosts(state_path, ssh_hosts.hosts())?;
      Err(AliasNotInConfig { alias: alias.to_string() }.into())
    }
  }
}

/// `probe_alias_stamping`: `probe_alias_with`, where `stamp_approval` says whether an approving verdict records the
/// approval on the bound login. A check of a login that is already signed in passes false: a use of its key is no new
/// approval, so the login's approval time stays. An alias that the config does not hold fails with [`AliasNotInConfig`]
/// before any probe runs.
pub(crate) async fn probe_alias_stamping<P, F>(
  state_path: &Path,
  config_path: &Path,
  alias: &str,
  logins: &[BrowserLoginConfig],
  probe: P,
  stamp_approval: bool,
) -> anyhow::Result<ProbeAnswer>
where
  P: Fn(String) -> F,
  F: Future<Output = io::Result<(i32, String)>>,
{
  let (ssh_hosts, index) = config_host_position(state_path, config_path, alias)?;
  // The probe runs with no lock held. Its verdict is folded into the state read under the write lock.
  let (returncode, output) = probe(alias.to_string()).await?;
  let verdict = classify(returncode, &output);
  let detail = build_detail(returncode, &output);
  let probed = isoformat(timestamps::utc_now());
  let login = update_state(state_path, |state| {
    merge_hosts(state, ssh_hosts.hosts())?;
    let names: Vec<&str> = ssh_hosts.names(index).collect();
    fold_probe(state, logins, index, &names, (verdict, &detail), &probed, stamp_approval)?;
    let stored =
      host_login(host_entries(state)?[index])?.context("the probed host holds no verdict")?;
    let login = HostLogin { alias: alias.to_string(), ..stored };
    Ok((true, login))
  })?;
  Ok(ProbeAnswer { login, returncode })
}

#[cfg(test)]
#[path = "host_auth_tests.rs"]
mod tests;
