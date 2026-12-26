//! What the selection does with a slot whose account state — its login list, quota buckets or usage reading — cannot
//! be read: only the failed operation and the safe class of its cause are logged, the slot is left out alone, and the
//! selection goes on.

use charliebot_core::config::BackendOption;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::slot::Slot;

use crate::slot_skip::{Skip, left_out, slot_text};

/// The reason code of a slot whose account state cannot be read.
pub const REASON_UNREADABLE: &str = "unreadable";

/// The error line every unreadable account state logs, so one search finds them all.
pub const UNREADABLE_EVENT: &str = "account_state_unreadable";

/// A failed account-state read: which read failed and the safe class of its cause.
pub(super) struct Unreadable {
  /// What could not be read, in the words the log line and the skip text carry.
  what: &'static str,
  /// The safe class of the cause, from [`cause_class`].
  class: String,
}

impl Unreadable {
  /// The failure of the account-state read `what` names.
  pub(super) fn new(what: &'static str, error: &anyhow::Error) -> Self {
    Self { what, class: cause_class(error) }
  }
}

/// The safe class of a failed account-state read's cause: `io:<kind>` for an I/O error — a `serde_json` I/O failure
/// included — `serde:<category>@<line>:<column>` for any other `serde_json` error, and `unclassified` for any other
/// cause. It never carries a path, a value or error text.
pub fn cause_class(error: &anyhow::Error) -> String {
  let mut json = None;
  for cause in error.chain() {
    if let Some(io) = cause.downcast_ref::<std::io::Error>() {
      let kind = io.kind();
      return format!("io:{kind:?}");
    }
    json = json.or_else(|| cause.downcast_ref::<serde_json::Error>());
  }
  let Some(json) = json else { return "unclassified".to_string() };
  match json.io_error_kind() {
    Some(kind) => format!("io:{kind:?}"),
    None => format!("serde:{:?}@{}:{}", json.classify(), json.line(), json.column()),
  }
}

/// The value of an account-state read of `slot`, or `None` with the failure logged.
pub(super) fn logged<T>(slot: &Slot, read: anyhow::Result<T>) -> Option<T> {
  read.inspect_err(|error| log(slot, "account state unreadable", &cause_class(error))).ok()
}

/// The skip of a slot whose account state cannot be read: the failure is logged and the slot is left out with no
/// recovery.
pub(super) fn skip(slot: &Slot, failed: Unreadable) -> Skip {
  log(slot, failed.what, &failed.class);
  left_out(slot, &format!("{} ({})", failed.what, failed.class), REASON_UNREADABLE, None)
}

/// The skip of an option whose login list cannot be read: it names no login.
pub(super) fn unlisted(option: &BackendOption, error: &anyhow::Error) -> Skip {
  skip(
    &Slot { option_id: option.id.clone(), account_label: None },
    Unreadable::new("login list unreadable", error),
  )
}

fn log(slot: &Slot, what: &'static str, class: &str) {
  tracing::error!(
    target: AGENTS_LOG_TARGET,
    slot = %slot_text(slot),
    error = what,
    cause = class,
    "{UNREADABLE_EVENT}"
  );
}
