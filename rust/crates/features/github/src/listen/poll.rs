//! The poll: once each minute it reads every listened pull request through the host's `gh` login, stores the news in the
//! listening session and ends the listening of a pull request that is over. The listener files are the only state, so a
//! restart loses nothing and repeats nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use charliebot_chat_threads::listener::arrival::BOT_ID;
use charliebot_chat_threads::listener::sender_role::{SENDER_ROLE, SenderRole};
use charliebot_chat_threads::thread_base::{arm_batch_trigger, armed_batch_triggers};
use charliebot_core::config::GITHUB_APP_TOKEN_COMMAND_PATH;
use charliebot_core::event_types::{self, SENDER_USER_ID};
use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_session_api::Handles;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::listener_moved::{self, ReleasedPlace};
use charliebot_store::metadata::{SessionStatus, UtcDateTime};
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{ControlGuard, control_events};
use charliebot_tasks::github_api::{GhOutput, run_host_gh};
use chrono::DateTime;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::news::{self, CONFLICT_KEY, Collected, News};
use super::query::{self, Batch, Read};
use super::{NAME, PullRequestRef, WAKE_PREFIX};

/// The pause between two polls.
const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How long a merged or closed pull request is still listened to, in seconds. The first read after it delivers the news
/// and ends the listening.
const END_AFTER_SECONDS: i64 = 15 * 60;

/// One listened pull request.
struct Listened {
  key: String,
  pull: PullRequestRef,
  file: ListenerFile,
}

/// What the poll keeps between two rounds. Neither field is state of record: a new process starts over from the files.
pub struct Poller {
  /// The epoch second a rate limit lifts at; no query goes out before it.
  paused_until: i64,
  /// Whether a stored message may still lack its wake: at the first round, and after a failed delivery.
  rearm: bool,
}

impl Default for Poller {
  fn default() -> Self {
    Self { paused_until: 0, rearm: true }
  }
}

impl Poller {
  /// One round. `run` runs `gh`. With no listened pull request it sends nothing.
  pub async fn poll<Run, Fut>(&mut self, handles: &Arc<Handles>, run: &Run) -> Result<()>
  where
    Run: Fn(Vec<String>) -> Fut,
    Fut: Future<Output = Result<GhOutput>>,
  {
    let listened = listened_pulls(handles).await?;
    if self.rearm {
      rearm_wakes(handles, &listened).await?;
      self.rearm = false;
    }
    if listened.is_empty() || UtcDateTime::now().into_inner().unix_timestamp() < self.paused_until {
      return Ok(());
    }
    let app_login = handles.features.config.get()?.github.app_login.clone();
    for batch in listened.chunks(query::BATCH) {
      let pulls: Vec<PullRequestRef> = batch.iter().map(|listened| listened.pull.clone()).collect();
      let (viewer, reads) = match query::read(run, &pulls).await {
        Ok(Batch::Reads { viewer, reads }) => (viewer, reads),
        Ok(Batch::RateLimited { reset }) => {
          tracing::warn!(event = "github_poll_rate_limited", reset);
          self.paused_until = reset;
          return Ok(());
        }
        Err(error) => {
          tracing::warn!(event = "github_poll_failed", error = %format!("{error:#}"));
          continue;
        }
      };
      let ours: BTreeSet<String> = std::iter::once(&viewer)
        .chain(app_login.as_ref())
        .map(|login| news::login_key(login))
        .collect();
      for (listened, read) in batch.iter().zip(reads) {
        let applied = match read {
          Read::Found(pull) => apply(handles, listened, &pull, &ours).await,
          Read::NotFound => end(handles, listened, event_types::LISTENER_NOT_FOUND).await,
          Read::Failed(error) => {
            tracing::warn!(event = "github_pull_request_failed", place = %listened.key, error);
            continue;
          }
        };
        if let Err(error) = applied {
          self.rearm = true;
          tracing::error!(
            event = "github_delivery_failed",
            place = %listened.key,
            error = %format!("{error:#}")
          );
        }
      }
    }
    Ok(())
  }
}

/// Every listened pull request whose session is not archived. The places of an archived session are removed, and nothing
/// is delivered to it.
async fn listened_pulls(handles: &Arc<Handles>) -> Result<Vec<Listened>> {
  let store = &handles.features.store;
  let home = store.config().charliebot_home.clone();
  let mut listened = Vec::new();
  for (key, file) in listener_files::list_listeners(&home, NAME)? {
    let guard = store.control_lock_after_tree_index()?.await?;
    if is_archived(handles, &file.session_id)? {
      if listener_files::read_listener(&home, NAME, &key)?
        .is_some_and(|current| current.session_id == file.session_id)
      {
        listener_files::remove_listener(&home, NAME, &key, &guard)?;
        mark_sidebar_dirty(&file.session_id);
        tracing::info!(event = "github_place_of_archived_session_removed", place = %key);
      }
      continue;
    }
    drop(guard);
    let pull = PullRequestRef::from_key(&key)
      .with_context(|| format!("listener key {key} names no pull request"))?;
    listened.push(Listened { key, pull, file });
  }
  Ok(listened)
}

/// Whether the session is archived, by its own status or by an archived ancestor. Under the control lock the answer
/// holds until the lock is released, since an archive commits under it.
fn is_archived(handles: &Arc<Handles>, session_id: &str) -> Result<bool> {
  let store = &handles.features.store;
  let Some(meta) = store.read_metadata_fresh(session_id)? else {
    return Ok(true);
  };
  Ok(meta.status == SessionStatus::Archived || store.archived_of(session_id)?)
}

/// Arm the wake of each session that holds a pull-request message and has none: the store took the message and the
/// process ended, or failed, before the wake was armed.
async fn rearm_wakes(handles: &Arc<Handles>, listened: &[Listened]) -> Result<()> {
  let sessions: BTreeSet<&str> =
    listened.iter().map(|listened| listened.file.session_id.as_str()).collect();
  for session_id in sessions {
    let waiting = handles
      .tasks
      .dispatch
      .pending_inputs(session_id)?
      .iter()
      .any(|event| event.to_value().get(NAME).is_some());
    if waiting && armed_batch_triggers(WAKE_PREFIX, &handles.features, session_id).await?.is_empty()
    {
      wake(handles, session_id).await?;
    }
  }
  Ok(())
}

async fn wake(handles: &Arc<Handles>, session_id: &str) -> Result<()> {
  arm_batch_trigger(NAME, WAKE_PREFIX, handles, session_id, &json!({"platform": NAME})).await?;
  Ok(())
}

/// Deliver the news of one read, and end the listening when the pull request has been over long enough.
async fn apply(
  handles: &Arc<Handles>,
  listened: &Listened,
  pull: &Value,
  ours: &BTreeSet<String>,
) -> Result<()> {
  if deliver(handles, listened, pull, ours).await? {
    wake(handles, &listened.file.session_id).await?;
  }
  if is_over(pull)? {
    end(handles, listened, event_types::LISTENER_REMOVED).await?;
  }
  Ok(())
}

/// Whether the pull request was merged or closed at least `END_AFTER_SECONDS` ago.
fn is_over(pull: &Value) -> Result<bool> {
  if pull["state"] == "OPEN" {
    return Ok(false);
  }
  let at = pull["mergedAt"].as_str().or_else(|| pull["closedAt"].as_str());
  let at = at.context("a pull request that is not open names no time it ended")?;
  let at = DateTime::parse_from_rfc3339(at)?.timestamp();
  Ok(UtcDateTime::now().into_inner().unix_timestamp() - at >= END_AFTER_SECONDS)
}

/// Store the news as inputs of the listening session and record the items in the listener file, under the control lock.
/// The file records an item only after its input is stored, and an input already stored is not stored again. Returns
/// whether an input was appended.
async fn deliver(
  handles: &Arc<Handles>,
  listened: &Listened,
  pull: &Value,
  ours: &BTreeSet<String>,
) -> Result<bool> {
  let store = &handles.features.store;
  let home = store.config().charliebot_home.clone();
  let session_id = listened.file.session_id.as_str();
  let pull_name =
    format!("{}/{}#{}", listened.pull.owner, listened.pull.repo, listened.pull.number);
  let epoch = store.prime_aggregator(session_id).await?;
  let mut appended = Vec::new();
  {
    let guard = store.control_lock_after_tree_index()?.await?;
    let Some(mut file) = listener_files::read_listener(&home, NAME, &listened.key)?
      .filter(|file| file.session_id == session_id)
    else {
      return Ok(false);
    };
    if is_archived(handles, session_id)? {
      return Ok(false);
    }
    let name = file.label.strip_prefix("GitHub ").unwrap_or(&pull_name).to_string();
    let Collected { news, clear_conflict } = news::collect(&name, pull, &file.read_points, ours);
    if news.is_empty() && !clear_conflict {
      return Ok(false);
    }
    let received = UtcDateTime::now().to_isoformat_text();
    let mut read_points: BTreeMap<String, String> = file.read_points.clone();
    if clear_conflict {
      read_points.remove(CONFLICT_KEY);
    }
    for item in news {
      let event = arrival_event(session_id, &listened.key, pull, &item);
      let event_id = event["id"].as_str().unwrap_or_default().to_string();
      if !store.stored_event_present_sync(session_id, &event_id)? {
        appended.push(store.append_chat_event(session_id, event).await?);
      }
      for key in item.items {
        read_points.insert(key, received.clone());
      }
      if let Some(conflict) = item.conflict {
        read_points.insert(CONFLICT_KEY.to_string(), conflict);
      }
    }
    // A skipped duplicate may still be waiting on its sync; the read points commit only once every line on
    // the session's log is durable, so a rolled-back fact cannot mark its news as received.
    guard.wait_appends_durable(&store.chat_events_path(session_id)).await?;
    file.read_points = read_points;
    listener_files::write_listener(&home, NAME, &listened.key, &file, &guard)?;
    guard.release().await?;
  }
  for event in &appended {
    store.announce_appended_event(session_id, event, epoch).await?;
  }
  Ok(!appended.is_empty())
}

/// The `agent_message` input one message stores as. Its event id derives from the place and the item, so two pull
/// requests never share one.
fn arrival_event(session_id: &str, key: &str, pull: &Value, item: &News) -> Value {
  let request_id = format!("{NAME}-arrival:{key}:{}", item.id);
  let mut block = json!({
    (event_types::LISTENER_PLACE): key,
    "message_id": item.id,
    "url": pull["url"],
    (SENDER_ROLE): SenderRole::of(item.bot, false).as_str(),
  });
  block[if item.bot { BOT_ID } else { SENDER_USER_ID }] = json!(item.writer);
  let event_id = control_events::stable_request_event_id(session_id, &request_id);
  control_events::build_control_event(
    event_types::AGENT_MESSAGE,
    control_events::ACTOR_AGENT,
    session_id,
    Some(&event_id),
    Some(UtcDateTime::now()),
    [
      ("content".to_string(), Value::String(item.text.clone())),
      (event_types::REQUEST_ID.to_string(), Value::String(request_id)),
      (event_types::FROM_SESSION_NAME.to_string(), Value::String(item.writer.clone())),
      (NAME.to_string(), block),
    ],
  )
}

/// End the listening to one pull request, with the departure line of `kind`. Unlike a removal by hand, it withdraws no
/// waiting message and cancels no wake.
async fn end(handles: &Arc<Handles>, listened: &Listened, kind: &'static str) -> Result<()> {
  let store = &handles.features.store;
  let home = store.config().charliebot_home.clone();
  let session_id = listened.file.session_id.as_str();
  let epoch = store.prime_aggregator(session_id).await?;
  let appended = {
    let guard: ControlGuard = store.control_lock().await;
    let Some(file) = listener_files::read_listener(&home, NAME, &listened.key)?
      .filter(|file| file.session_id == session_id)
    else {
      return Ok(());
    };
    let place = ReleasedPlace {
      platform: NAME,
      key: &listened.key,
      label: &file.label,
      scope: "pull_request",
      kind,
      to: None,
    };
    let appended =
      listener_moved::release_waiting_inputs(store, &guard, session_id, &place, &[]).await?;
    // The file goes only once the listener_moved record is durable.
    guard.wait_appends_durable(&store.chat_events_path(session_id)).await?;
    listener_files::remove_listener(&home, NAME, &listened.key, &guard)?;
    guard.release().await?;
    appended
  };
  for event in &appended {
    store.announce_appended_event(session_id, event, epoch).await?;
  }
  mark_sidebar_dirty(session_id);
  handles.tasks.completion.recheck_after_listener_left(session_id).await?;
  Ok(())
}

/// The service that polls while the server is ready.
pub struct PullRequestPollService {
  handles: Late<Handles>,
  task: Mutex<Option<JoinHandle<()>>>,
}

impl PullRequestPollService {
  pub fn new(handles: Late<Handles>) -> Self {
    Self { handles, task: Mutex::new(None) }
  }
}

impl Service for PullRequestPollService {
  fn name(&self) -> &'static str {
    "github_pull_requests"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, _context: ServiceContext) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      let handles = self.handles.get();
      let github = handles.features.config.get()?.github.clone();
      if github.app_token_command.is_some() && github.app_login.is_none() {
        tracing::warn!(
          "{GITHUB_APP_TOKEN_COMMAND_PATH} is set and github.app_login is not: the App's posts wake the sessions that listen"
        );
      }
      *self.task.lock().expect("the poll task lock is never poisoned") =
        Some(tokio::spawn(poll_loop(handles)));
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the poll task lock is never poisoned").take();
      if let Some(task) = task {
        cancel_and_wait(task).await?;
      }
      Ok(())
    })
  }
}

async fn poll_loop(handles: Arc<Handles>) {
  if !handles.features.services.startup_stop.ready().await {
    return;
  }
  let home = handles.features.store.config().charliebot_home.clone();
  let run = move |args: Vec<String>| {
    let home = home.clone();
    async move { run_host_gh(&home, &args).await }
  };
  let mut poller = Poller::default();
  loop {
    if let Err(error) = poller.poll(&handles, &run).await {
      tracing::error!(event = "github_poll_error", error = %format!("{error:#}"));
    }
    tokio::time::sleep(POLL_INTERVAL).await;
  }
}
