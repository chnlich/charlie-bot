//! One open descendant's stored status for an ancestor's status read. An unreadable `web_status` or click fold is
//! logged with the descendant's id and skipped, so one corrupt session never fails the read of its ancestors.

use charliebot_agents::model_pool::POOL_MEMBER_FIELD;
use charliebot_core::config::{CharlieBotConfig, LabelStyle};
use charliebot_store::Store;
use charliebot_store::metadata::SessionMetadata;
use serde_json::Value;

use super::stored::{StatusDescendant, stored_status};
use crate::reply::WebReplyError;

/// The stored status and click fold of one open descendant of `ancestor_session_id`, or `None` when the descendant
/// stores no status or its status or click fold is unreadable. An unreadable read is logged with the descendant's id,
/// so the corrupt session is named while the ancestor's read serves every healthy row.
pub(super) fn descendant_status(
  store: &Store,
  config: &CharlieBotConfig,
  ancestor_session_id: &str,
  meta: SessionMetadata,
) -> Option<StatusDescendant> {
  let descendant_id = meta.id.clone();
  match stored_descendant(store, config, &descendant_id, meta) {
    Ok(descendant) => descendant,
    Err(error) => {
      tracing::error!(
        session_id = %descendant_id,
        ancestor_session_id = %ancestor_session_id,
        error = ?error,
        "web_status_read_failed"
      );
      None
    }
  }
}

/// The descendant's row data, or the failure its unreadable status or click fold raises.
fn stored_descendant(
  store: &Store,
  config: &CharlieBotConfig,
  descendant_id: &str,
  meta: SessionMetadata,
) -> Result<Option<StatusDescendant>, WebReplyError> {
  let backend_label = config.backends.pool(&meta.backend).map(|_| {
    let member = meta.extra(POOL_MEMBER_FIELD).and_then(Value::as_str).unwrap_or_default();
    config.backends.session_model_label(&meta.backend, member, LabelStyle::Compact)
  });
  let Some(status) = stored_status(&meta)? else {
    return Ok(None);
  };
  // The click fold needs earlier clicks that remain valid for these waiting items.
  let clicked =
    if status.waiting.is_empty() { Vec::new() } else { store.status_clicked(descendant_id)? };
  Ok(Some(StatusDescendant {
    session_id: descendant_id.to_string(),
    metadata: meta,
    status,
    clicked,
    backend_label,
  }))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_services::hooks::OpenWaitingRow;
  use charliebot_store::metadata::UtcDateTime;
  use serde_json::{Value, json};

  use super::super::{WebReplyError, read_status, set_status};
  use crate::test_support::{Home, set_derived_waiting};

  /// Writes `web_status` into the session's metadata file directly, the way a write that bypasses the store's slot
  /// gate leaves it: the file parses, but the stored status does not.
  fn write_raw_status(home: &Home, session_id: &str, web_status: Value) {
    let path = home.features.store.metadata_path(session_id);
    let mut meta: Value =
      serde_json::from_str(&fs::read_to_string(&path).expect("the metadata reads"))
        .expect("the metadata is JSON");
    meta["web_status"] = web_status;
    fs::write(&path, serde_json::to_string(&meta).expect("the metadata serializes"))
      .expect("the metadata writes");
  }

  /// The refusal detail of a failed status read.
  fn failure(error: WebReplyError) -> String {
    match error {
      WebReplyError::Failed(error) => error.to_string(),
      other => panic!("expected a failure, got {other:?}"),
    }
  }

  /// A derived Waiting on you row held by `session_id`.
  fn derived_row(session_id: &str) -> OpenWaitingRow {
    OpenWaitingRow {
      session_id: session_id.to_string(),
      text: "derived decision".to_string(),
      context: None,
      link: None,
      since: UtcDateTime::parse("2026-11-07T00:00:00Z").unwrap(),
      task: None,
    }
  }

  /// The incident shape: one descendant stores `web_status.waiting` as strings, not items. Its own read fails naming
  /// it; every ancestor's read serves the healthy rows and still counts the corrupt session as open.
  #[tokio::test]
  async fn an_unreadable_descendant_status_stays_on_that_session() {
    let home = Home::status_only();
    home.seed_manager("grandparent", None);
    home.seed_manager("parent", Some("grandparent"));
    home.seed_manager("corrupt", Some("parent"));
    home.seed_manager("sibling", Some("parent"));
    write_raw_status(&home, "corrupt", json!({"waiting": ["waiting on pipeline"]}));
    set_status(&home.features, "parent", r#"{"now": "Parent step"}"#)
      .await
      .expect("the parent sets");
    set_status(&home.features, "sibling", r#"{"now": "Sibling step"}"#)
      .await
      .expect("the sibling sets");
    set_derived_waiting(&home.root(), vec![derived_row("corrupt")]);

    let error = read_status(&home.features, "corrupt")
      .await
      .expect_err("the corrupt session's own read fails");
    let detail = failure(error);
    assert!(detail.contains("corrupt") && detail.contains("unreadable web status"), "{detail}");

    for ancestor in ["parent", "grandparent"] {
      let body = read_status(&home.features, ancestor).await.expect("the ancestor's read answers");
      let children: Vec<&str> = body["children"]
        .as_array()
        .expect("children list")
        .iter()
        .map(|row| row["session_id"].as_str().unwrap())
        .collect();
      assert!(!children.contains(&"corrupt"), "{ancestor}: {children:?}");
      assert!(
        body["derived_waiting"]
          .as_array()
          .expect("derived list")
          .iter()
          .any(|row| { row["session_id"] == "corrupt" && row["text"] == "derived decision" })
      );
    }
    let parent = read_status(&home.features, "parent").await.expect("the parent read answers");
    assert_eq!(parent["web_status"]["now"], json!("Parent step"));
    let children: Vec<&str> = parent["children"]
      .as_array()
      .expect("children list")
      .iter()
      .map(|row| row["session_id"].as_str().unwrap())
      .collect();
    assert_eq!(children, ["sibling"]);
    assert_eq!(parent["children"][0]["now"], json!("Sibling step"));
  }

  /// A `web_status` that is not an object at all isolates the same way.
  #[tokio::test]
  async fn a_non_object_status_stays_on_that_session() {
    let home = Home::status_only();
    home.seed_manager("root", None);
    home.seed_manager("corrupt", Some("root"));
    home.seed_manager("sibling", Some("root"));
    write_raw_status(&home, "corrupt", json!("corrupt"));
    set_status(&home.features, "sibling", r#"{"now": "Sibling step"}"#)
      .await
      .expect("the sibling sets");

    let error = read_status(&home.features, "corrupt")
      .await
      .expect_err("the corrupt session's own read fails");
    assert!(failure(error).contains("unreadable web status"));

    let body = read_status(&home.features, "root").await.expect("the root's read answers");
    let children: Vec<&str> = body["children"]
      .as_array()
      .expect("children list")
      .iter()
      .map(|row| row["session_id"].as_str().unwrap())
      .collect();
    assert_eq!(children, ["sibling"]);
  }
}
