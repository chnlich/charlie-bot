//! The automatic continuation of an ACP turn: a rejected prompt that the dialect marks recoverable leaves the codec
//! owing the session one more prompt, at once or after a wait. A rejection that takes no continuation ends its prompt
//! as usual.
//!
//! A continuation that waits is held back until the delivery state ends the wait. Its end derives from the rejection,
//! the session and request ids and the time of the output, so a restarted codec reads the same end again.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::Path;
use std::time::SystemTime;

use anyhow::Context;
use charliebot_core::event_types;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::event_builders::make_system_message_event;

/// The prompt text that continues a session.
pub(crate) const CONTINUE_PROMPT: &str = "continue";

/// How a dialect continues the session after one rejected prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Continuation {
  /// At once, for the first such rejection of a turn.
  Once,
  /// At `until`, for at most the wait bound the codec's dialect sets, rejections in a row. `limit` names the refusing
  /// limit in the run's log, and `cools_until` is when the member recovers, for a limit that keeps other runs off it
  /// until then.
  Wait { limit: &'static str, until: SystemTime, cools_until: Option<SystemTime> },
}

/// What the codec does with a rejection that a continuation covers.
#[derive(Debug, PartialEq, Eq)]
enum Taken {
  /// This rejection starts its continuation.
  Started,
  /// An owed or already written continuation covers it.
  Covered,
}

#[derive(Default)]
pub(crate) struct Recovery {
  /// Whether an at-once rejection has been read.
  seen_once: bool,
  /// The waits since the last answered prompt or inference.
  waits: usize,
  /// Whether a continuation still awaits its write.
  owed: bool,
  /// The end of the wait that the owed continuation sits behind.
  wait: Option<SystemTime>,
  /// The request ids of the written continuations.
  continuations: BTreeSet<u64>,
  /// A logged continuation covers all prompts rejected together before its write.
  restored: BTreeSet<u64>,
  counted: BTreeSet<u64>,
  /// The errored requests that an earlier process's output already held at a restart, and when that output was last
  /// written: their waits count from then.
  replayed: Option<(SystemTime, BTreeSet<u64>)>,
}

impl Recovery {
  /// Keeps the requests that the output at `path`, read as `lines`, answered with an error, with the time of its last
  /// write. An output that does not exist holds none.
  pub(crate) fn replay(&mut self, path: &Path, lines: &[Value]) -> anyhow::Result<()> {
    let written = match std::fs::metadata(path) {
      Ok(metadata) => metadata.modified()?,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
      Err(error) => {
        return Err(error).with_context(|| format!("reading the agent output {}", path.display()));
      }
    };
    let ids = lines
      .iter()
      .filter(|line| line.get("error").is_some())
      .filter_map(|line| line.get("id").and_then(Value::as_u64))
      .collect();
    self.replayed = Some((written, ids));
    Ok(())
  }

  /// Reads the rejection `error` of request `id` in `session`. `max_waits` is the most waits in a row the session
  /// takes, which the dialect sets. `continuation_of` is the dialect's answer for a rejection at a time, with a random
  /// part. `None` when the rejection ends its prompt; otherwise the run's log line of a continuation that this
  /// rejection starts, or no line when another one covers it.
  pub(crate) fn reject(
    &mut self,
    session: &Option<String>,
    id: u64,
    error: &Value,
    max_waits: usize,
    continuation_of: impl FnOnce(SystemTime, f64) -> Option<Continuation>,
  ) -> Option<Option<Value>> {
    let now = match &self.replayed {
      Some((at, ids)) if ids.contains(&id) => *at,
      _ => SystemTime::now(),
    };
    let continuation = continuation_of(now, draw(session, id))?;
    let taken = self.take_over(id, continuation, max_waits)?;
    Some((taken == Taken::Started).then(|| continuation_event(continuation, error)))
  }

  /// Takes over the recoverable rejection of request `rejected`, or returns `None` when it ends its prompt. A restarted
  /// codec that already holds the written continuation of a rejection owes nothing when it reads the rejection again.
  fn take_over(
    &mut self,
    rejected: u64,
    continuation: Continuation,
    max_waits: usize,
  ) -> Option<Taken> {
    let written = self.restored.range(rejected + 1..).next().copied();
    let until = match continuation {
      Continuation::Once => {
        if self.seen_once {
          return None;
        }
        self.seen_once = true;
        if self.owed {
          return Some(Taken::Covered);
        }
        None
      }
      Continuation::Wait { until, .. } => {
        if self.wait.is_some() || written.is_some_and(|id| self.counted.contains(&id)) {
          return Some(Taken::Covered);
        }
        if self.waits >= max_waits {
          return None;
        }
        self.waits += 1;
        Some(until)
      }
    };
    if let Some(id) = written {
      self.counted.insert(id);
      return Some(Taken::Covered);
    }
    self.owed = true;
    self.wait = until;
    Some(Taken::Started)
  }

  /// An accepted prompt or an answered inference starts the count of waits again.
  pub(crate) fn answered(&mut self) {
    self.waits = 0;
  }

  pub(crate) fn owed(&self) -> bool {
    self.owed
  }

  /// The end of the running wait.
  pub(crate) fn wait(&self) -> Option<SystemTime> {
    self.wait
  }

  pub(crate) fn end_wait(&mut self) {
    self.wait = None;
  }

  pub(crate) fn written(&mut self, id: u64) {
    self.owed = false;
    self.continuations.insert(id);
  }

  /// A continuation that an earlier process wrote.
  pub(crate) fn restore(&mut self, id: u64) {
    self.written(id);
    self.restored.insert(id);
  }

  pub(crate) fn is_continuation(&self, id: u64) -> bool {
    self.continuations.contains(&id)
  }
}

/// The random part of the wait after request `id`, the same for every reader of this session's rejection.
fn draw(session: &Option<String>, id: u64) -> f64 {
  let mut hasher = DefaultHasher::new();
  session.hash(&mut hasher);
  id.hash(&mut hasher);
  (hasher.finish() % 1_000_000) as f64 / 1_000_000.0
}

/// The run's log line of a continuation that starts.
fn continuation_event(continuation: Continuation, error: &Value) -> Value {
  let cause = error.get("message").and_then(Value::as_str).unwrap_or_default();
  match continuation {
    Continuation::Once => make_system_message_event(&format!(
      "The agent rejected the prompt ({cause}). Continuing the same session once."
    )),
    Continuation::Wait { limit, until, cools_until } => {
      let until = OffsetDateTime::from(until);
      let mut event = make_system_message_event(&format!(
        "The agent hit the {limit}. The run waits and goes on in the same session at {:02}:{:02}:{:02} UTC.",
        until.hour(),
        until.minute(),
        until.second()
      ));
      if let Some(cools_until) = cools_until {
        event[event_types::COOLS_UNTIL] =
          json!(charliebot_core::timefmt::isoformat(OffsetDateTime::from(cools_until)));
      }
      event
    }
  }
}
