//! The derived Waiting on you items of a status read. The hooks registry holds one reader for each derived source, and
//! each reader gives the rows that its source derives. A reader that fails leaves the rows of the other readers in
//! place: it gives one row for itself, which names the source and carries the error, and the error is logged. A leaf of
//! the status module that the status read calls.
//!
//! A login source's rows are published to `login_marks`, and a login source that fails also gives the rows it last
//! published, so the view agrees with the sidebar's flag. A session a chat thread opened shows no derived items: it
//! asks in its own thread, so [`visible_rows`] drops its rows here and `login_marks::publish` drops them again for
//! the flag.

use std::collections::HashSet;

use charliebot_services::FeatureContext;
use charliebot_services::hooks::OpenWaitingRow;
use charliebot_store::metadata::UtcDateTime;

use crate::login_marks;
use crate::read_timing::ReadTiming;
use crate::reply_shared::WebReplyError;
use crate::status_record::visible_rows;

/// The derived Waiting on you items that the registry's readers give: those held by a session in `holders`. A
/// reader that fails leaves the rows of the other readers in place and gives one row for itself (see
/// [`failed_source_item`]), and the error is logged.
pub(super) async fn items(
  features: &FeatureContext,
  read_session: &str,
  holders: &HashSet<String>,
  mut timing: Option<&mut ReadTiming>,
) -> Result<Vec<OpenWaitingRow>, WebReplyError> {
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
    items.extend(rows.into_iter().filter(|row| holders.contains(&row.session_id)));
    if let Some(timing) = timing.as_mut() {
      timing.lap(source);
    }
  }
  Ok(visible_rows(features, items))
}

/// The row that stands for a derived reader that failed. It is held by the session being read, so it shows on that
/// session's status, and it names the source and carries the error.
fn failed_source_item(read_session: &str, source: &str, error: &anyhow::Error) -> OpenWaitingRow {
  OpenWaitingRow {
    session_id: read_session.to_string(),
    text: format!("The {source} waiting source could not be read"),
    context: Some(format!("{error:#}")),
    link: None,
    since: UtcDateTime::now(),
    task: None,
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_services::{RuntimeHooks, test_home};

  use super::*;

  #[tokio::test]
  async fn a_failing_source_gives_one_row_that_names_it_and_the_other_rows_stay() {
    let home = tempfile::tempdir().unwrap();
    let mut hooks = RuntimeHooks::new();
    hooks
      .derived_waiting_items("broken", |_| {
        Box::pin(async { anyhow::bail!("the log is unreadable") })
      })
      .unwrap();
    hooks
      .derived_waiting_items("logins", |_| {
        let row = |session_id| failed_source_item(session_id, "login", &anyhow::anyhow!("a row"));
        Box::pin(async move { Ok(vec![row("held"), row("elsewhere")]) })
      })
      .unwrap();
    let features = test_home::features_over(home.path(), Arc::new(hooks));
    let holders = HashSet::from(["held".to_string()]);
    let rows = items(&features, "read", &holders, None).await.expect("the read succeeds");
    let shown = rows.iter().map(|row| (&*row.session_id, &*row.text, row.context.as_deref()));
    assert_eq!(
      shown.collect::<Vec<_>>(),
      [
        ("read", "The broken waiting source could not be read", Some("the log is unreadable")),
        ("held", "The login waiting source could not be read", Some("a row")),
      ]
    );
  }
}
