//! The boot marker's file: the start of the last pass that wrote it, the nodes whose pass failed in that pass with
//! another error, and the nodes whose failure was an upstream refusal.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_core::home::boot_recovery_marker_path;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Map, Value};

/// The boot marker: the start of the last pass that wrote it, the nodes whose pass failed in that pass with another
/// error, and the nodes whose failure was an upstream refusal. Every node outside both sets was clean at or after
/// `pass_started_at`, so the next boot may serve its skip verdict from the startup-only skip proof; a node the proof
/// cannot serve keeps the marker's file-age rule. A refused node takes no pass until a manual retry clears it.
pub(crate) struct BootMarker {
  pub(crate) pass_started_at: UtcDateTime,
  pub(crate) failed_sessions: BTreeSet<String>,
  pub(crate) refused_sessions: BTreeSet<String>,
}

/// The last clean pass's marker, or None when the marker is absent or unreadable. None makes the pass check every node
/// in full. Other read errors, such as a permission error, propagate.
pub(crate) fn read_boot_recovery_marker(home: &Path) -> anyhow::Result<Option<BootMarker>> {
  let path = boot_recovery_marker_path(home);
  charliebot_core::read_tally::note(&path);
  let raw = match std::fs::read(&path) {
    Ok(raw) => raw,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
  };
  match parse_boot_recovery_marker(&raw) {
    Ok(marker) => Ok(Some(marker)),
    Err(error_type) => {
      tracing::error!(target: "charliebot_tasks", size = raw.len(), error_type, "boot_recovery_marker_unreadable");
      Ok(None)
    }
  }
}

/// The marker that a file's bytes hold. On failure, the exception name that the boot logs as `error_type`. The boot logs
/// only that name, so the parser's own message is not kept. A marker with no `failed_sessions` or `refused_sessions`
/// key reads that key as no node.
fn parse_boot_recovery_marker(raw: &[u8]) -> Result<BootMarker, &'static str> {
  let text = std::str::from_utf8(raw).map_err(|_| "UnicodeDecodeError")?;
  let payload: Value = serde_json::from_str(text).map_err(|_| "JSONDecodeError")?;
  let Value::Object(fields) = payload else {
    return Err("TypeError");
  };
  let pass_started_at = match fields.get("pass_started_at") {
    None => return Err("KeyError"),
    Some(Value::String(pass_started_at)) => {
      UtcDateTime::parse(pass_started_at).map_err(|_| "ValueError")?
    }
    Some(_) => return Err("TypeError"),
  };
  let failed_sessions = session_id_set(&fields, "failed_sessions")?;
  let refused_sessions = session_id_set(&fields, "refused_sessions")?;
  Ok(BootMarker { pass_started_at, failed_sessions, refused_sessions })
}

/// The marker's session-id list under `key`, as a set. A missing key reads as an empty set.
fn session_id_set(
  fields: &Map<String, Value>,
  key: &str,
) -> Result<BTreeSet<String>, &'static str> {
  match fields.get(key) {
    None => Ok(BTreeSet::new()),
    Some(Value::Array(items)) => items
      .iter()
      .map(|item| match item {
        Value::String(session_id) => Ok(session_id.clone()),
        _ => Err("TypeError"),
      })
      .collect(),
    Some(_) => Err("TypeError"),
  }
}

/// The marker's keys and values. Each session set is present only when non-empty, so a pass that leaves no failed or
/// refused node writes the marker it always has.
pub fn boot_marker_payload(
  pass_started_at: UtcDateTime,
  failed_sessions: &BTreeSet<String>,
  refused_sessions: &BTreeSet<String>,
) -> Map<String, Value> {
  let mut payload = Map::new();
  payload.insert("pass_started_at".to_string(), Value::String(pass_started_at.to_isoformat_text()));
  if !failed_sessions.is_empty() {
    payload.insert("failed_sessions".to_string(), serde_json::json!(failed_sessions));
  }
  if !refused_sessions.is_empty() {
    payload.insert("refused_sessions".to_string(), serde_json::json!(refused_sessions));
  }
  payload
}

/// The text of the marker file that holds `payload`.
pub fn boot_marker_text(payload: Map<String, Value>) -> String {
  charliebot_core::text_repr::json_dumps(
    &Value::Object(payload),
    &charliebot_core::text_repr::DEFAULT_JSON,
  )
}

/// Writes the marker.
pub(crate) fn write_boot_recovery_marker(
  home: &Path,
  pass_started_at: UtcDateTime,
  failed_sessions: &BTreeSet<String>,
  refused_sessions: &BTreeSet<String>,
) -> anyhow::Result<()> {
  let path = boot_recovery_marker_path(home);
  let parent = path.parent().context("boot-recovery marker has no parent directory")?;
  std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
  let text =
    boot_marker_text(boot_marker_payload(pass_started_at, failed_sessions, refused_sessions));
  charliebot_core::fsutil::atomic_write_text_synced(&path, &text)
    .with_context(|| format!("writing {}", path.display()))?;
  Ok(())
}

#[cfg(all(test, feature = "test-hooks"))]
mod tests {
  use std::collections::BTreeSet;

  use charliebot_core::home::boot_recovery_marker_path;
  use charliebot_store::metadata::UtcDateTime;
  use serde_json::{Value, json};

  use super::write_boot_recovery_marker;

  #[test]
  fn the_marker_write_syncs_the_temporary_file_once_before_the_rename() {
    let home = tempfile::tempdir().expect("temporary directory exists");
    let pass_started_at =
      UtcDateTime::parse("2026-10-21T03:00:00.123456+00:00").expect("the synthetic time parses");
    charliebot_core::fsutil::clear_synced_write_steps();

    write_boot_recovery_marker(home.path(), pass_started_at, &BTreeSet::new(), &BTreeSet::new())
      .expect("the marker writes");

    let steps = charliebot_core::fsutil::synced_write_steps();
    assert_eq!(
      steps,
      ["sync", "rename"],
      "the temporary file syncs once, then the rename replaces the marker"
    );
    let marker_path = boot_recovery_marker_path(home.path());
    let marker: Value =
      serde_json::from_slice(&std::fs::read(&marker_path).expect("the marker exists"))
        .expect("the marker is JSON");
    assert_eq!(marker, json!({"pass_started_at": pass_started_at.to_isoformat_text()}));
    assert!(
      !marker_path.with_extension("json.tmp").exists(),
      "the rename consumes the temporary file"
    );
  }
}
