//! The ids of a cron fire: the firing reference `cron:<task>:<firing>`, which is a sequence's `owner_ref` and a
//! trigger's input id, the round request id that appends `:leaf`, and the retry input id that appends `:retry`. A task
//! name carries no colon, so it ends at the first colon after the prefix.

/// The prefix of every firing reference and round request id. A delegation outside a bound task may not carry it, so a
/// round in flight is only ever a scheduled task's.
pub const CRON_REQUEST_ID_PREFIX: &str = "cron:";
/// The suffix of a retry's input id. The retry keeps the task's prefix, so the task's skip rules read it as the task's
/// queued input.
pub const RETRY_SUFFIX: &str = ":retry";
/// The suffix that marks a round's leaf request id.
const ROUND_REQUEST_SUFFIX: &str = ":leaf";

/// The firing reference of `task`'s `firing`.
pub fn firing_ref(task: &str, firing: &str) -> String {
  format!("{}{firing}", input_prefix(task))
}

/// The prefix of the input id of every trigger input that `task` fires: `cron:<task>:`. It names exactly one task.
pub fn input_prefix(task: &str) -> String {
  format!("{CRON_REQUEST_ID_PREFIX}{task}:")
}

/// The task name and firing in a firing reference, or `None` for a reference in another format.
pub fn parse_firing_ref(reference: &str) -> Option<(&str, &str)> {
  let rest = reference.strip_prefix(CRON_REQUEST_ID_PREFIX)?;
  rest.split_once(':').filter(|(task, firing)| !task.is_empty() && !firing.is_empty())
}

/// The request id of the worker session a round creates. The session's creation fact stores it, so
/// `round_request_task` reads the creating task back.
pub fn round_request_id(task: &str, firing: &str) -> String {
  format!("{}{ROUND_REQUEST_SUFFIX}", firing_ref(task, firing))
}

/// The task name in a round's request id, or `None` for any other request id.
pub fn round_request_task(request_id: &str) -> Option<&str> {
  parse_firing_ref(request_id.strip_suffix(ROUND_REQUEST_SUFFIX)?).map(|(task, _)| task)
}

#[cfg(test)]
mod tests {
  use super::*;

  const FIRING: &str = "2026-11-06T03:00:00-08:00";

  #[test]
  fn a_firing_reference_parses_back_to_its_task_and_firing() {
    let reference = firing_ref("nightly", FIRING);
    assert_eq!(reference, "cron:nightly:2026-11-06T03:00:00-08:00");
    assert_eq!(parse_firing_ref(&reference), Some(("nightly", FIRING)));
    assert_eq!(parse_firing_ref("nightly"), None);
    assert_eq!(parse_firing_ref("cron:nightly:"), None);
  }

  #[test]
  fn a_round_request_id_names_the_task_that_created_the_round() {
    let request_id = round_request_id("nightly", FIRING);
    assert_eq!(request_id, "cron:nightly:2026-11-06T03:00:00-08:00:leaf");
    assert_eq!(round_request_task(&request_id), Some("nightly"));
    assert_eq!(round_request_task(&firing_ref("nightly", FIRING)), None);
  }
}
