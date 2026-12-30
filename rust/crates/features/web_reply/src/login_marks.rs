//! The sessions that hold a login ask, kept in process memory for the sidebar's waiting flag. A login ask is derived
//! from the open `login` watches and the cron host gate, so no session stores it, and the listing, the row refresh and
//! the status poll must not scan for it. Two reads publish here: the [`LoginMarks`] service, every
//! [`REFRESH_INTERVAL`], and each Status view read, so the flag and the view a page opens agree. A source whose read
//! fails keeps its last published rows. A session that gains or loses an ask has its sidebar row marked dirty, and a
//! change of a login row notifies the open Status views of its holder and the holder's ancestors.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use charliebot_services::FeatureContext;
use charliebot_services::hooks::{OpenWaitingRow, Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use futures_util::future::BoxFuture;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::status::notify_pages;
use crate::status_record::visible_rows;

/// The wait between two refreshes. With the page's status poll, a mark follows its ask within one minute.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// The rows one source last published, and the ticket of the read that gave them.
#[derive(Default)]
struct Published {
  ticket: u64,
  rows: Vec<OpenWaitingRow>,
}

/// The published rows of each source, for each profile home.
type Homes = HashMap<PathBuf, BTreeMap<&'static str, Published>>;

static HOMES: LazyLock<Mutex<Homes>> = LazyLock::new(Mutex::default);
static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);

fn homes() -> MutexGuard<'static, Homes> {
  HOMES.lock().expect("the login asks lock is never poisoned")
}

/// The ticket of a read that starts now. A publish with an older ticket than the source's last one is dropped, so a
/// slow read never replaces what a later one found.
pub(crate) fn ticket() -> u64 {
  NEXT_TICKET.fetch_add(1, Ordering::Relaxed)
}

/// Whether the session holds a login ask.
pub(crate) fn holds(home: &Path, session_id: &str) -> bool {
  homes().get(home).is_some_and(|sources| holders(sources).contains(session_id))
}

/// The rows `source` last published.
pub(crate) fn last_known(home: &Path, source: &str) -> Vec<OpenWaitingRow> {
  homes()
    .get(home)
    .and_then(|sources| sources.get(source))
    .map(|published| published.rows.clone())
    .unwrap_or_default()
}

fn holders(sources: &BTreeMap<&'static str, Published>) -> BTreeSet<String> {
  sources.values().flat_map(|source| &source.rows).map(|row| row.session_id.clone()).collect()
}

/// What a page draws of a login row: its holder, its login and its text.
fn drawn(rows: &[OpenWaitingRow]) -> BTreeSet<(&str, Option<&str>, &str)> {
  rows.iter().map(|row| (row.session_id.as_str(), row.link.as_deref(), row.text.as_str())).collect()
}

/// Replace the rows of `source` with what the read of `ticket` found, and tell the sidebar and the open pages what
/// changed. A session a chat thread opened holds no mark: it asks in its own thread, so its rows stay out as the
/// status read's do.
pub(crate) async fn publish(
  features: &FeatureContext,
  source: &'static str,
  ticket: u64,
  rows: &[OpenWaitingRow],
) {
  let rows = visible_rows(features, rows.to_vec());
  let changed: BTreeSet<String> = {
    let mut homes = homes();
    let sources = homes.entry(features.store.config().charliebot_home.clone()).or_default();
    if sources.get(source).is_some_and(|published| published.ticket > ticket) {
      return;
    }
    let before = holders(sources);
    let published = sources.entry(source).or_default();
    let changed = drawn(&published.rows)
      .symmetric_difference(&drawn(&rows))
      .map(|(session_id, ..)| session_id.to_string())
      .collect();
    *published = Published { ticket, rows };
    for session_id in before.symmetric_difference(&holders(sources)) {
      mark_sidebar_dirty(session_id);
    }
    changed
  };
  for session_id in changed {
    if let Err(error) = notify_pages(features, &session_id, true).await {
      tracing::warn!(session_id, error = ?error, "login_ask_notice_failed");
    }
  }
}

/// Read every login source once and publish what it found. The readers read files, so each runs on a blocking thread.
pub async fn refresh(features: &Arc<FeatureContext>) {
  for (source, read) in features.hooks.login_waiting_readers() {
    let ticket = ticket();
    let reader_features = Arc::clone(features);
    let runtime = Handle::current();
    let joined =
      tokio::task::spawn_blocking(move || runtime.block_on(read(&reader_features))).await;
    match joined.map_err(anyhow::Error::from).and_then(|rows| rows) {
      Ok(rows) => publish(features, source, ticket, &rows).await,
      Err(error) => {
        tracing::error!(source, error = %format!("{error:#}"), "login_ask_refresh_failed");
      }
    }
  }
}

/// The service that refreshes the login asks while the server is ready.
#[derive(Default)]
pub(crate) struct LoginMarks {
  task: Mutex<Option<JoinHandle<()>>>,
}

impl Service for LoginMarks {
  fn name(&self) -> &'static str {
    "login_marks"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let features = Arc::clone(&context.features);
      let task = tokio::spawn(async move {
        if !features.services.startup_stop.ready().await {
          return;
        }
        loop {
          refresh(&features).await;
          tokio::time::sleep(REFRESH_INTERVAL).await;
        }
      });
      *self.task.lock().expect("the login marks task lock is never poisoned") = Some(task);
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the login marks task lock is never poisoned").take();
      if let Some(task) = task {
        cancel_and_wait(task).await?;
      }
      Ok(())
    })
  }
}
