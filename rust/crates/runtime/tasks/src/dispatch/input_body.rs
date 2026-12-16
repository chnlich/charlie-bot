//! The body check of a task input: an input has a body when it has text or an uploaded file.
//!
//! Admission calls `refuse_bodiless` before it appends an input, so an input with neither reaches no turn. The check
//! stores nothing; it reads only the admitted text, the input's name and the uploads its fields name.

use charliebot_store::{StoreError, StoreResult};
use serde_json::Value;

/// Refuse a task input with no text and no uploaded file. The error names the input's type and `named`, its id.
pub(super) fn refuse_bodiless(
  event_type: &str,
  content: &str,
  named: Option<&str>,
  uploaded_files: Option<&[Value]>,
) -> StoreResult<()> {
  if content.trim().is_empty() && uploaded_files.is_none_or(<[Value]>::is_empty) {
    let named = named.unwrap_or("without an id");
    return Err(StoreError::invalid(format!(
      "{event_type} input {named} has no body: it has no text and no uploaded file, \
       so it is refused before launch"
    )));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types;
  use serde_json::json;

  use super::refuse_bodiless;

  #[test]
  fn blank_text_without_a_file_is_refused_and_the_error_names_the_input() {
    let error = refuse_bodiless(event_types::USER, " \n", Some("blank-message"), None).unwrap_err();
    assert!(error.to_string().contains("blank-message"), "{error}");
    assert!(error.to_string().contains("has no body"), "{error}");
  }

  #[test]
  fn an_uploaded_file_is_a_body_without_text() {
    let files = [json!("notes.txt")];
    refuse_bodiless(event_types::USER, "", Some("files-only"), Some(files.as_slice())).unwrap();
  }
}
