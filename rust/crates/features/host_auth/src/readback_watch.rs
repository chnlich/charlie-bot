//! The log line of a check that held the router or the sandbox ended: refused, timed out, showing a login's sign, or slow.
//!
//! A check writes at most one line, the first of these that holds: `refused`, `timed_out`, `login_sign`, `slow`. The line
//! names the row, the reason, and the rule, program or sign it turned on. It never carries the check's output, which can
//! hold a token. A check that finished quickly, showed no sign, and was not refused writes nothing.

use std::time::Duration;

use regex::Regex;

use crate::probe;
use crate::readback_rule::RuleFacts;
use crate::readback_sandbox::Readback;

/// A check that runs at least this long is slow. The router's own timeout is 30 seconds.
const SLOW_READBACK: Duration = Duration::from_secs(10);

/// The text a router prints for a second authorization while one is pending. The router's wording, matched as printed.
pub const CONCURRENT_WAIT_PREFIX: &str =
  "A previous Okta authorization is still waiting for browser confirmation";

/// One flagged check: the reason, the rule or sign it turned on, the detail, the exit code if it exited, and its time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flag {
  pub reason: &'static str,
  pub rule: Option<&'static str>,
  pub detail: String,
  pub exit: Option<i32>,
  pub elapsed: Duration,
}

/// `flag_of`: the line a check writes, or `None` for a check that writes none.
pub fn flag_of(readback: &Readback, elapsed: Duration, facts: &RuleFacts) -> Option<Flag> {
  match readback {
    Readback::Refused(refusal) => Some(Flag {
      reason: "refused",
      rule: Some(refusal.rule),
      detail: refusal.program.clone(),
      exit: None,
      elapsed,
    }),
    Readback::TimedOut { .. } => {
      Some(Flag { reason: "timed_out", rule: None, detail: String::new(), exit: None, elapsed })
    }
    Readback::Exited { code, output } => {
      if let Some(sign) = login_sign(output, facts) {
        return Some(Flag {
          reason: "login_sign",
          rule: None,
          detail: sign,
          exit: Some(*code),
          elapsed,
        });
      }
      (elapsed >= SLOW_READBACK).then(|| Flag {
        reason: "slow",
        rule: None,
        detail: String::new(),
        exit: Some(*code),
        elapsed,
      })
    }
    Readback::CannotRun { .. } => None,
  }
}

/// The login sign of an output: the router's concurrent-wait text, a host probe's approval marker, or an approval link of
/// any login. The detail names the sign: the link's login, when it is a link.
fn login_sign(output: &str, facts: &RuleFacts) -> Option<String> {
  if output.contains(CONCURRENT_WAIT_PREFIX) {
    return Some("router wait".to_string());
  }
  if probe::classify(0, output).awaits_approval() {
    return Some("probe marker".to_string());
  }
  facts.logins.iter().find_map(|login| {
    let pattern = Regex::new(&login.approval_url_pattern).ok()?;
    output
      .lines()
      .any(|line| pattern.is_match(line))
      .then(|| format!("approval link of {}", login.name))
  })
}

/// `report`: write the line a flagged check owes, from the task that owns the check's process.
pub fn report(login: &str, readback: &Readback, elapsed: Duration, facts: &RuleFacts) {
  let Some(flag) = flag_of(readback, elapsed, facts) else { return };
  tracing::warn!(
    login,
    reason = flag.reason,
    rule = flag.rule.unwrap_or(""),
    detail = %flag.detail,
    duration_ms = flag.elapsed.as_millis() as u64,
    exit = flag.exit.map(|code| code.to_string()).unwrap_or_default(),
    "browser_login_readback_flagged"
  );
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;
  use crate::readback_rule::{LoginFacts, Refusal};

  fn facts() -> RuleFacts {
    RuleFacts {
      profile_home: PathBuf::from("/opt/profile"),
      logins: vec![LoginFacts {
        name: "other-row".to_string(),
        argv: vec!["/bin/true".to_string()],
        approval_url_pattern: "https://device\\.example\\S*".to_string(),
      }],
      tailscale_hosts: Vec::new(),
    }
  }

  fn exited(output: &str) -> Readback {
    Readback::Exited { code: 1, output: output.to_string() }
  }

  #[test]
  fn a_refusal_a_timeout_a_sign_and_a_slow_check_each_name_their_reason() {
    let refused = Readback::Refused(Refusal {
      rule: "R1",
      what: "ssh with BatchMode no".into(),
      program: "/usr/bin/ssh".into(),
    });
    let flag = flag_of(&refused, Duration::from_secs(1), &facts()).expect("a refusal is flagged");
    assert_eq!(
      (flag.reason, flag.rule, flag.detail.as_str()),
      ("refused", Some("R1"), "/usr/bin/ssh")
    );

    let timed = Readback::TimedOut { after_sec: 30 };
    assert_eq!(
      flag_of(&timed, Duration::from_secs(30), &facts()).expect("a timeout").reason,
      "timed_out"
    );

    let sign = flag_of(&exited("https://device.example/abc"), Duration::from_secs(1), &facts())
      .expect("a link");
    assert_eq!((sign.reason, sign.detail.as_str()), ("login_sign", "approval link of other-row"));

    let slow = flag_of(&exited("fine"), Duration::from_secs(12), &facts()).expect("a slow check");
    assert_eq!((slow.reason, slow.exit), ("slow", Some(1)));
  }

  #[test]
  fn a_quick_quiet_check_and_a_check_that_could_not_run_write_no_line() {
    assert!(flag_of(&exited("ok"), Duration::from_secs(2), &facts()).is_none());
    let cannot = Readback::CannotRun { reason: "missing file".into() };
    assert!(flag_of(&cannot, Duration::from_secs(2), &facts()).is_none());
  }

  #[test]
  fn a_router_wait_text_is_a_login_sign_and_wins_over_slowness() {
    let waiting = format!("{CONCURRENT_WAIT_PREFIX}, so the login router refused this one");
    let flag =
      flag_of(&exited(&waiting), Duration::from_secs(20), &facts()).expect("the router wait");
    assert_eq!((flag.reason, flag.detail.as_str()), ("login_sign", "router wait"));
  }
}
