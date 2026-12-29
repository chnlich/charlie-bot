//! The persisted host-auth state, its write path and the round claim that keeps one probe round running at a time.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use charliebot_core::fsutil;
use charliebot_core::text_repr::{self, JsonStyle};
use serde_json::{Map, Value, json};

/// The standing probe period. A held host is probed at its own backoff period.
pub const PROBE_INTERVAL_SEC: i64 = 1620;

/// The state file's object, with its keys in file order.
pub type State = Map<String, Value>;

/// The state file's layout: JSON with two-space indent, non-ASCII text literal and a trailing newline, written atomically.
const STATE_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ",",
  key_separator: ": ",
  indent: Some(2),
};

/// `empty_state`: the state a fresh install serves.
pub fn empty_state() -> State {
  let Value::Object(state) = json!({
    "probed_at": null,
    "probe_running": false,
    "interval_sec": PROBE_INTERVAL_SEC,
    "hosts": [],
  }) else {
    unreachable!("an object literal builds an object");
  };
  state
}

/// `read_state`: the state file, or the empty state when it is absent. A file that is unreadable, not UTF-8 JSON, or
/// not a state object is an error. A reader that decides on the hosts' verdicts must not take such a file for no hosts.
pub fn read_state(path: &Path) -> anyhow::Result<State> {
  match fs::read(path) {
    Ok(bytes) => {
      parse_state(&bytes).map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
    }
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(empty_state()),
    Err(error) => Err(anyhow::Error::from(error).context(format!("reading {}", path.display()))),
  }
}

/// `load_state`: the state the page and the poller serve. A state file that `read_state` refuses is logged and answered
/// with the empty state.
pub fn load_state(path: &Path) -> State {
  read_state(path).unwrap_or_else(|error| {
    tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "host_auth_state_read_failed");
    empty_state()
  })
}

fn parse_state(bytes: &[u8]) -> Result<State, String> {
  let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
  match serde_json::from_str::<Value>(text).map_err(|error| error.to_string())? {
    Value::Object(state) if state.get("hosts").is_some_and(Value::is_array) => Ok(state),
    _ => Err("state file does not hold a host_auth state object".to_string()),
  }
}

/// `save_state`: publish the state through a temporary file and a rename. A failed write is logged and returned. Only
/// [`update_state`] calls it outside the tests, so every save runs under the write lock.
pub(crate) fn save_state(state: &State, path: &Path) -> anyhow::Result<()> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent)?;
  }
  let text = format!("{}\n", text_repr::json_dumps(&Value::Object(state.clone()), &STATE_JSON));
  if let Err(error) = fsutil::atomic_write_text_renamed(path, &text) {
    tracing::error!(path = %path.display(), error = %error, "host_auth_state_write_failed");
    return Err(error.into());
  }
  Ok(())
}

/// The write lock of the state file. A write is one read, one change and one save under this lock, so two writers never
/// interleave: the later one reads what the earlier one saved. The lock covers file I/O only. It is never held across a
/// probe, a DM or an await, so a waiter waits for a write, not for a round.
static STATE_WRITE: Mutex<()> = Mutex::new(());

/// `update_state`: the one write path for the state file. Under the write lock it reads the state, applies `update`, and
/// saves the state when `update` reports a change. `update` runs under the lock, so it must not block on a probe.
pub fn update_state<T>(
  path: &Path,
  update: impl FnOnce(&mut State) -> anyhow::Result<(bool, T)>,
) -> anyhow::Result<T> {
  let _guard = STATE_WRITE.lock().expect("the state write lock is never poisoned");
  let mut state = read_state(path)?;
  let (changed, result) = update(&mut state)?;
  if changed {
    save_state(&state, path)?;
  }
  Ok(result)
}

/// The process-wide round claim: one probe round runs at a time, across the poller and a manual round. A round holds it
/// from its first write to its last, probes and DM step included. A writer never waits on it, so a cron gate's probe
/// writes its verdict while a round runs. The claim is released when the guard drops, on every path.
static ROUND_CLAIM: AtomicBool = AtomicBool::new(false);

/// A held round claim. Dropping it releases the claim.
pub struct RoundSlot {
  _private: (),
}

impl RoundSlot {
  /// The claim, or `None` while a round holds it.
  pub fn claim() -> Option<RoundSlot> {
    ROUND_CLAIM
      .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
      .ok()
      .map(|_| RoundSlot { _private: () })
  }
}

impl Drop for RoundSlot {
  fn drop(&mut self) {
    ROUND_CLAIM.store(false, Ordering::Release);
  }
}
