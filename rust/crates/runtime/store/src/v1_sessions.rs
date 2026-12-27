//! The report of a home that still contains v1 session metadata. The task-tree index build finds them in the metadata
//! it reads, so the start and the configuration check open no session directory for it.

use std::path::Path;
use std::sync::atomic::Ordering;

use serde_json::Value;

use charliebot_core::logging::STORE_LOG_TARGET;

use crate::Store;
use crate::v1_session_conversion::{CONVERSION_SCRIPT, V1_SESSION_CONVERSION_GUIDANCE};

/// Whether `session_dir` holds a metadata object with no non-null `profile` field.
pub(crate) fn is_v1_session(session_dir: &Path) -> bool {
  crate::metadata::read_metadata_value(&crate::layout::metadata_path(session_dir)).is_ok_and(
    |metadata| {
      metadata.as_object().is_some_and(|object| object.get("profile").is_none_or(Value::is_null))
    },
  )
}

impl Store {
  /// Log the error that names the v1 sessions an index build found, once per count.
  pub(crate) fn report_v1_sessions(&self, count: usize) {
    if self.reported_v1_sessions.swap(count, Ordering::Relaxed) == count || count == 0 {
      return;
    }
    let home = self.cfg.charliebot_home.display();
    let noun = if count == 1 { "session" } else { "sessions" };
    let error = format!(
      "{home} holds {count} v1 {noun}: a v1 session's metadata.json has no profile, and the server lists only sessions with a profile. Stop every writer of the home; {V1_SESSION_CONVERSION_GUIDANCE}\nFor this home the two commands are:\n  uv run python {CONVERSION_SCRIPT} dry-run --home {home}\n  uv run python {CONVERSION_SCRIPT} apply --home {home}"
    );
    tracing::error!(target: STORE_LOG_TARGET, error, "v1_sessions_found");
  }
}
