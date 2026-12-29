//! The derived Waiting on you items of a status read. The hooks registry holds one reader for each derived source, and
//! each reader gives the rows that its source derives. A reader that fails leaves the rows of the other readers in
//! place: it gives one row for itself, which names the source and carries the error, and the error is logged. A leaf of
//! the status module that the status read calls through `derived_items`.
//!
//! A login source's rows are published to `login_marks`, and a login source that fails also gives the rows it last
//! published, so the view agrees with the sidebar's flag.

use std::collections::HashSet;

use charliebot_services::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use serde::Serialize;

use crate::login_marks;
use crate::read_timing::ReadTiming;
use crate::reply_shared::WebReplyError;

/// One derived Waiting on you item with the session that holds it. `status` re-exports it.
#[derive(Clone, Debug, Serialize)]
pub struct OpenWaitingItem {
  pub session_id: String,
  pub text: String,
  pub context: Option<String>,
  pub link: Option<String>,
  pub since: UtcDateTime,
  pub task: Option<String>,
}

/// The derived Waiting on you items that the registry's readers give: those held by a session in `holders`, or all of
/// them when `holders` is `None`. A reader that fails leaves the rows of the other readers in place and gives one row
/// for itself (see [`failed_source_item`]), and the error is logged.
pub(super) async fn items(
  features: &FeatureContext,
  read_session: &str,
  holders: Option<&HashSet<String>>,
  mut timing: Option<&mut ReadTiming>,
) -> Result<Vec<OpenWaitingItem>, WebReplyError> {
  let mut items = Vec::new();
  let login_sources: HashSet<&str> =
    features.hooks.login_waiting_readers().map(|(source, _)| source).collect();
  for (source, read) in
    features.hooks.derived_waiting_items_readers().map_err(WebReplyError::Failed)?
  {
    let login = login_sources.contains(source);
    let ticket = login_marks::ticket();
    let rows = match read(features).await {
      Ok(rows) => {
        if login {
          login_marks::publish(features, source, ticket, &rows).await;
        }
        rows
      }
      Err(error) => {
        tracing::error!(source, error = %format!("{error:#}"), "derived_waiting_source_failed");
        items.push(failed_source_item(read_session, source, &error));
        login_marks::last_known(&features.store.config().charliebot_home, source)
      }
    };
    for row in rows {
      if holders.is_none_or(|holders| holders.contains(&row.session_id)) {
        items.push(OpenWaitingItem {
          session_id: row.session_id,
          text: row.text,
          context: row.context,
          link: row.link,
          since: row.since,
          task: row.task,
        });
      }
    }
    if let Some(timing) = timing.as_mut() {
      timing.lap(source);
    }
  }
  Ok(items)
}

/// The row that stands for a derived reader that failed. It is held by the session being read, so it shows on that
/// session's status, and it names the source and carries the error.
fn failed_source_item(read_session: &str, source: &str, error: &anyhow::Error) -> OpenWaitingItem {
  OpenWaitingItem {
    session_id: read_session.to_string(),
    text: format!("The {source} waiting source could not be read"),
    context: Some(format!("{error:#}")),
    link: None,
    since: UtcDateTime::now(),
    task: None,
  }
}
