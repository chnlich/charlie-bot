//! The `login` watch kind and the Waiting on you items its open watches derive.
//!
//! A `login:<name>` watch target names one `host_auth.browser_logins` row. Its wait leg reads the cached row catalog
//! every [`LOGIN_WATCH_POLL`] — the same read `/host-auth` makes, which probes no host — and finishes each row that
//! reads `ok` and is not due for renewal, or reads `unchecked` with an approval later than
//! the trigger's registration. A row that leaves `browser_logins` fails the wait, because it can never recover; `broken`,
//! `unreachable` and other `unchecked` rows keep it waiting until the deadline, as an unreachable host does. A login
//! due for renewal still reads `ok`: its watch ends when a renewal moves its end out of the renew limit, and it keeps
//! the watch — and its ask — when the end passes unrenewed under the cached `ok`. Registration
//! runs each named row's registration check (`HostRowReaders::watch_check`) and refuses a row that does not need the
//! user and is not due for renewal, a login bound to an ssh host that cannot be renewed early, an
//! unknown name, and a row this session already waits on.
//!
//! The derived reader gives one Waiting on you item per row that needs the user or is due for renewal and that an open
//! session's pending `login` watch holds. A watch on one login row ranks before a watch on several, and equals rank by
//! registration time; the ranked first watcher holds the item, and the next takes over when it closes. The item's text
//! is the holder's trigger message; a holder that watches several logins gets `Log in to <label>`, and its message
//! moves to a `Serves:` context line, so each row's item names its own login. A due login's context says it still
//! works and names its end and the time left. Nothing is stored: the item is gone on the
//! next read once no open watcher remains or the row stops asking.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use charliebot_compat::host_auth_page::{login_row_id, login_row_link};
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::OpenWaitingRow;
use charliebot_services::host_row::{
  Finding, HostLoginRow, LoginRenewal, LoginWait, ProbeStatus, READBACK_TIMEOUT_SEC, RowState,
};
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus, WatchTarget};
use futures_util::future::{BoxFuture, join_all};
use time::OffsetDateTime;
use tokio::time::sleep;

use super::model::{
  LoginWatch, TriggerCreateError, TriggerManager, WaitGroupOutcome, remaining_until,
};
use crate::pending_scan::pending_in_listed_sessions;

/// The name of the open `login` watches as a source of Waiting on you items: the key of their derived reader, and the
/// `source` kind of the items that reader gives.
pub const LOGIN_WATCH_SOURCE: &str = "login_watch";
/// The interval between cached login-row reads of a `login` watch.
pub(super) const LOGIN_WATCH_POLL: Duration = Duration::from_secs(60);

/// The distinct `login` watch names of a target list, in first-seen order.
pub(super) fn login_names(targets: &[WatchTarget]) -> Vec<String> {
  let mut names = Vec::new();
  for target in targets {
    if let WatchTarget::Login { name } = target
      && !names.contains(name)
    {
      names.push(name.clone());
    }
  }
  names
}

/// Whether one pending trigger of a session already watches login `name`.
fn watches_login(trigger: &PendingTrigger, name: &str) -> bool {
  trigger
    .watch_targets
    .iter()
    .any(|target| matches!(target, WatchTarget::Login { name: watched } if watched == name))
}

impl TriggerManager {
  /// One login wait group. Every [`LOGIN_WATCH_POLL`] the cached row catalog is read: a row that left
  /// `browser_logins` fails the wait, and the wait completes once every row is finished in the same poll: it reads `ok`
  /// and its login is not due for renewal, or it reads `unchecked` and was approved after the trigger was created (its
  /// `ok` aged out). A row that reads `ok` and then needs the user again keeps the wait going, so every row stays
  /// watched until the leg's deadline. The catalog read probes no host, so a read error is logged and the poll
  /// continues.
  pub(super) async fn wait_with_login(
    &self,
    trigger: &PendingTrigger,
    targets: &[LoginWatch],
  ) -> anyhow::Result<WaitGroupOutcome> {
    let read_rows = self.features.hooks.host_row_readers()?.rows;
    let mut names: Vec<String> = Vec::new();
    for target in targets {
      if !names.contains(&target.name) {
        names.push(target.name.clone());
      }
    }
    let mut waiting = names.clone();
    let mut finished = Vec::new();
    loop {
      if remaining_until(trigger.fire_at).is_zero() {
        break;
      }
      match read_rows(&self.features) {
        Ok(rows) => {
          let mut removed = Vec::new();
          waiting.clear();
          for name in &names {
            match rows.iter().find(|row| row.name == *name) {
              None => removed.push(name.clone()),
              Some(row) if login_finished(row, trigger.created_at)? => {
                let label = login_row_id(name);
                if !finished.contains(&label) {
                  finished.push(label);
                }
              }
              Some(_) => waiting.push(name.clone()),
            }
          }
          if !removed.is_empty() {
            for name in removed {
              finished.push(format!("{} (removed)", login_row_id(&name)));
            }
            return Ok(WaitGroupOutcome {
              finished,
              still_alive: Vec::new(),
              held: Vec::new(),
              remote_ends: Vec::new(),
              renewable: Vec::new(),
              watch_failed: true,
            });
          }
          if waiting.is_empty() {
            return Ok(WaitGroupOutcome {
              finished,
              still_alive: Vec::new(),
              held: Vec::new(),
              remote_ends: Vec::new(),
              renewable: Vec::new(),
              watch_failed: false,
            });
          }
        }
        Err(error) => {
          tracing::warn!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id = %trigger.id,
            error = %format!("{error:#}"),
            "login_watch_rows_read_failed"
          );
        }
      }
      sleep(self.timing.login_poll.min(remaining_until(trigger.fire_at))).await;
    }
    let still_alive = waiting.iter().map(|name| login_row_id(name)).collect();
    // Every row is renewed, ok ones included, so the next leg still watches a row that turned ok.
    let renewable = names.into_iter().map(|name| WatchTarget::Login { name }).collect();
    Ok(WaitGroupOutcome {
      finished,
      still_alive,
      held: Vec::new(),
      remote_ends: Vec::new(),
      renewable,
      watch_failed: false,
    })
  }

  /// The registration check of `login` watch targets: every name must be a configured `host_auth.browser_logins`
  /// row whose registration check still needs the user or whose login is due for renewal. The readbacks run
  /// concurrently, each bounded by the readback timeout; any other answer refuses the registration.
  pub(super) async fn verify_login_watches(
    &self,
    targets: &[WatchTarget],
  ) -> Result<(), TriggerCreateError> {
    let names = login_names(targets);
    if names.is_empty() {
      return Ok(());
    }
    let readers = self.features.hooks.host_row_readers().map_err(TriggerCreateError::Failure)?;
    let rows = (readers.rows)(&self.features).map_err(TriggerCreateError::Failure)?;
    for name in &names {
      if !rows.iter().any(|row| row.name == *name) {
        return Err(TriggerCreateError::Verify(format!(
          "login {name:?} is not a configured /host-auth login row"
        )));
      }
    }
    let checks = names.iter().map(|name| {
      let id = login_row_id(name);
      let check = readers.watch_check;
      let features = Arc::clone(&self.features);
      async move {
        match tokio::time::timeout(Duration::from_secs(READBACK_TIMEOUT_SEC), check(&features, &id)).await {
          Err(_) => Err(TriggerCreateError::Verify(format!(
            "login {name:?} did not answer within {READBACK_TIMEOUT_SEC} seconds; retry the registration"
          ))),
          Ok(Err(error)) => Err(TriggerCreateError::Failure(error)),
          Ok(Ok(answer)) => Ok((name.clone(), answer)),
        }
      }
    });
    let answers = join_all(checks).await;
    // The verdict reads the catalog as the checks leave it: a check that flipped a row to `ok` still names its
    // renewal.
    let fresh = (readers.rows)(&self.features).map_err(TriggerCreateError::Failure)?;
    for answer in answers {
      let (name, found) = answer?;
      let Some(row) = fresh.iter().find(|row| row.name == name) else {
        return Err(TriggerCreateError::Verify(format!(
          "login {name:?} is not a configured /host-auth login row"
        )));
      };
      let Some((state, finding)) = found else {
        return Err(TriggerCreateError::Verify(format!(
          "login {name:?} is not in the /host-auth table"
        )));
      };
      judge_login_check(&name, row, state, finding)?;
    }
    Ok(())
  }
}

/// Whether the wait is over for this row: it reads `ok` and its login is not due for renewal — a renewal, or a login
/// that was never due — or it reads `unchecked` and was approved after the trigger was created (its `ok` aged out). An
/// `ok` row due for renewal, or past its end under the cached `ok`, keeps the wait.
fn login_finished(row: &HostLoginRow, watched_since: UtcDateTime) -> anyhow::Result<bool> {
  Ok(match (row.state, row.approved_at.as_deref()) {
    (RowState::Ok, _) => !row.asks(),
    (RowState::Unchecked, Some(approved)) => UtcDateTime::parse(approved)? > watched_since,
    _ => false,
  })
}

/// The registration rule for one readback answer: the row must read `needs_user` with a finished check or a
/// needs-user probe, or read `ok` with a login due for renewal. Every other answer refuses, and an answer the rule
/// does not name is an error.
fn judge_login_check(
  name: &str,
  row: &HostLoginRow,
  state: RowState,
  finding: Finding,
) -> Result<(), TriggerCreateError> {
  match (state, finding) {
    (RowState::NeedsUser, Finding::Check { exit: Some(_) } | Finding::Probe(_)) => Ok(()),
    (RowState::Ok, _) => match row.renewal {
      Some(LoginRenewal::Due { .. } | LoginRenewal::Overdue { .. }) => Ok(()),
      Some(LoginRenewal::Held) => Err(TriggerCreateError::Verify(format!(
        "login {name:?} cannot be renewed early: while its ssh host accepts connections a login gives no new approval \
         link (a Tailscale check-mode approval has to end first)"
      ))),
      None => Err(TriggerCreateError::Verify(format!(
        "login {name:?} is already valid, so it has no approval to wait for"
      ))),
    },
    (RowState::Broken, Finding::CannotRun) => Err(TriggerCreateError::Verify(format!(
      "login {name:?} cannot run its check: {}",
      row.detail.lines().next().unwrap_or_default()
    ))),
    (RowState::NeedsUser, Finding::Check { exit: None }) => {
      Err(TriggerCreateError::Verify(format!(
        "login {name:?} timed out: its check did not finish within {READBACK_TIMEOUT_SEC} seconds"
      )))
    }
    (RowState::Unreachable, Finding::Probe(ProbeStatus::Unreachable)) => {
      Err(TriggerCreateError::Verify(format!("login {name:?}: its host did not answer the probe")))
    }
    (RowState::Unchecked, Finding::Superseded) => Err(TriggerCreateError::Verify(format!(
      "login {name:?} has an attempt in progress, so its check left no result"
    ))),
    (RowState::Unchecked, Finding::NothingRead) => Err(TriggerCreateError::Verify(format!(
      "login {name:?} has nothing to read: its check reads over an ssh connection to a Tailscale check-mode host, \
       and none is open"
    ))),
    (state, finding) => Err(TriggerCreateError::Failure(anyhow::anyhow!(
      "login {name:?}: the check {finding:?} leaves its row {}, which the login watch has no rule for",
      state.id()
    ))),
  }
}

/// The derived Waiting on you items (`registry.login_waiting_items`): one per login row that needs the user or is due
/// for renewal and that an open session's pending `login` watch holds.
pub(crate) fn derived_waiting_rows(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  Box::pin(derived_rows(features))
}

/// One open watch of a row: the session that registered it, how many login rows its trigger waits on, and when it
/// registered.
struct Watcher {
  session_id: String,
  login_count: usize,
  created_at: UtcDateTime,
  message: String,
}

/// The name and open state of one watching session, resolved once per read.
struct SessionInfo {
  name: String,
  open: bool,
}

/// The session's name and whether it is open, or `None` when it has no session record.
async fn session_info(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Option<SessionInfo>> {
  let Some(meta) = features.store.load_meta(session_id).await? else {
    return Ok(None);
  };
  Ok(Some(SessionInfo {
    name: meta.name,
    open: features.store.status_task_state_off_worker(session_id).await? == "open",
  }))
}

/// The login rows that open sessions watch, in any row state (`registry.login_waits`), each with the session that holds
/// its ask.
pub(crate) fn login_waits(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<LoginWait>>> {
  Box::pin(async move {
    let watched = open_watchers(features, |_| true).await?;
    Ok(
      watched
        .into_iter()
        .map(|(login, mut open)| {
          let (holder, session_name) = open.swap_remove(0);
          LoginWait { login, session_id: holder.session_id, session_name, message: holder.message }
        })
        .collect(),
    )
  })
}

/// The open watchers of each login that `wanted` names, with their session names. A login with none is absent. The
/// watchers of a row rank a single-login watch before a multi-login watch, and equals by registration time, so the
/// first one holds the row's ask.
async fn open_watchers(
  features: &FeatureContext,
  wanted: impl Fn(&str) -> bool,
) -> anyhow::Result<HashMap<String, Vec<(Watcher, String)>>> {
  let sessions_root = features.config.get()?.sessions_dir();
  let pending =
    tokio::task::spawn_blocking(move || pending_in_listed_sessions(&sessions_root)).await??;
  let mut watchers: HashMap<String, Vec<Watcher>> = HashMap::new();
  for trigger in &pending {
    let names = login_names(&trigger.watch_targets);
    let login_count = names.len();
    for name in names {
      if wanted(&name) {
        watchers.entry(name).or_default().push(Watcher {
          session_id: trigger.session_id.clone(),
          login_count,
          created_at: trigger.created_at,
          message: trigger.message.clone(),
        });
      }
    }
  }
  let mut infos: HashMap<String, Option<SessionInfo>> = HashMap::new();
  let mut watched = HashMap::new();
  for (name, candidates) in watchers {
    let mut open = Vec::new();
    for watcher in candidates {
      if !infos.contains_key(&watcher.session_id) {
        infos
          .insert(watcher.session_id.clone(), session_info(features, &watcher.session_id).await?);
      }
      let Some(info) = infos.get(&watcher.session_id).and_then(Option::as_ref) else {
        continue;
      };
      if info.open {
        open.push((watcher, info.name.clone()));
      }
    }
    if open.is_empty() {
      continue;
    }
    open.sort_by(|(a, _), (b, _)| {
      (a.login_count > 1).cmp(&(b.login_count > 1)).then_with(|| a.created_at.cmp(&b.created_at))
    });
    watched.insert(name, open);
  }
  Ok(watched)
}

/// One item per row that needs the user or is due for renewal, with an open watcher, held by the first of its ranked
/// watchers. A due login's context says it still works and names its end and the time left; every other row's is its
/// readback detail.
async fn derived_rows(features: &FeatureContext) -> anyhow::Result<Vec<OpenWaitingRow>> {
  let read_rows = features.hooks.host_row_readers()?.rows;
  let catalog = read_rows(features)?;
  let now = OffsetDateTime::now_utc();
  let asks: HashMap<&str, &HostLoginRow> =
    catalog.iter().filter(|row| row.asks()).map(|row| (row.name.as_str(), row)).collect();
  if asks.is_empty() {
    return Ok(Vec::new());
  }
  let mut rows = Vec::new();
  for (name, open) in open_watchers(features, |name| asks.contains_key(name)).await? {
    let (holder, _) = &open[0];
    let mut others: Vec<&(Watcher, String)> = open[1..].iter().collect();
    others.sort_by_key(|(watcher, _)| watcher.created_at);
    let row = asks[name.as_str()];
    let mut context = if matches!(row.renewal, Some(LoginRenewal::Due { .. })) {
      match row.renewal.and_then(|renewal| renewal.ends_text(now)) {
        Some(ends) => format!("Still works. {ends}"),
        None => "Still works.".to_string(),
      }
    } else {
      format!("Readback: {}", row.detail)
    };
    let text = if holder.login_count > 1 {
      context.push_str(&format!("\nServes: {}", holder.message));
      format!("Log in to {}", row.label)
    } else {
      holder.message.clone()
    };
    if !others.is_empty() {
      context.push_str(&format!("\nAlso waiting ({}):", others.len()));
      for (watcher, name) in &others {
        context.push_str(&format!(
          "\n- {name} · {}: {}",
          short_id(&watcher.session_id),
          watcher.message
        ));
      }
    }
    rows.push(OpenWaitingRow {
      session_id: holder.session_id.clone(),
      text,
      context: Some(context),
      link: Some(login_row_link(&name)),
      since: holder.created_at,
      task: None,
    });
  }
  rows.sort_by(|a, b| a.since.cmp(&b.since).then_with(|| a.session_id.cmp(&b.session_id)));
  Ok(rows)
}

/// The id of a pending trigger in `pending` that already watches login `name`, for the registration refusal.
pub(super) fn watched_trigger_id(pending: &[PendingTrigger], name: &str) -> Option<String> {
  pending
    .iter()
    .filter(|trigger| trigger.status == TriggerStatus::Pending)
    .find(|trigger| watches_login(trigger, name))
    .map(|trigger| trigger.id.clone())
}

/// The first eight characters of a session id, the short form the status views show.
fn short_id(session_id: &str) -> String {
  session_id.chars().take(8).collect()
}
