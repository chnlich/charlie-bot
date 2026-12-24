//! The archived notice of a status read: the answer's [`ARCHIVED_FIELD`] and the line `web status show` prints for it.
//! Both are computed at read time from the task's close facts and the session's metadata.

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::response::field;
use charliebot_core::text_repr;
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use serde_json::{Value, json};

use crate::reply::WebReplyError;

/// The status answer carries this field for an archived session only.
pub(crate) const ARCHIVED_FIELD: &str = "archived";

/// The field's value: the `at` and `by` of the close fact that archives the session, and the `ancestor` that holds that
/// fact when the session's own task is open. `closed` is the node [`Store::status_subtree`] names. A session that only
/// its metadata marks archived has no close fact, so all three are null. None for a session that is not archived.
pub(super) fn payload(
  store: &Store,
  session_id: &str,
  metadata_archived: bool,
  closed: Option<&SessionMetadata>,
) -> Result<Option<Value>, WebReplyError> {
  let Some(node) = closed else {
    return Ok(metadata_archived.then(|| json!({"at": null, "by": null, "ancestor": null})));
  };
  let close = store.status_latest_close(&node.id)?;
  // A timestamp that does not parse is shown as recorded.
  let at = close.at.map(|at| UtcDateTime::parse(&at).map_or(at, UtcDateTime::to_str));
  let ancestor = (node.id != session_id).then(|| json!({"session_id": node.id, "name": node.name}));
  Ok(Some(json!({"at": at, "by": close.actor, "ancestor": ancestor})))
}

/// The first line of an archived session's status, with the parts that the records hold.
pub(crate) fn line(archived: &Value) -> Result<String, CliExit> {
  let mut line = "Archived".to_string();
  let ancestor = field(archived, "ancestor")?;
  if !ancestor.is_null() {
    line.push_str(&format!(
      " with ancestor {} ({}), closed",
      text_repr::value_str(field(ancestor, "name")?),
      text_repr::value_str(field(ancestor, "session_id")?)
    ));
  }
  let at = field(archived, "at")?;
  if !at.is_null() {
    line.push_str(&format!(" {}", text_repr::value_str(at)));
  }
  let by = field(archived, "by")?;
  if !by.is_null() {
    line.push_str(&format!(" by {}", text_repr::value_str(by)));
  }
  line.push_str(". The status below is the last one stored.");
  Ok(line)
}
