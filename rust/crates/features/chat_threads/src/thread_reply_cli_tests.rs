use std::cell::RefCell;
use std::collections::VecDeque;

use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::cold_read_answer::parse_questions;
use serde_json::{Map, Value, json};

use super::{Reading, ReplySubmission, run_reply};
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;

struct Calls {
  checks: VecDeque<Value>,
  requests: Vec<(String, Value)>,
}

impl Calls {
  fn new(checks: impl IntoIterator<Item = Value>) -> RefCell<Self> {
    RefCell::new(Self { checks: checks.into_iter().collect(), requests: Vec::new() })
  }

  fn post(&mut self, endpoint: &str, body: Value) -> Result<Value, CliExit> {
    self.requests.push((endpoint.to_string(), body));
    if endpoint.ends_with("reply-check") {
      Ok(self.checks.pop_front().expect("a scripted preflight response remains"))
    } else {
      Ok(json!({"posted": true, "text": "synthetic reply"}))
    }
  }
}

const PLATFORMS: [(&str, &str); 3] = [
  ("/api/internal/feishu/reply-check", "/api/internal/feishu/reply"),
  ("/api/internal/slack/reply-check", "/api/internal/slack/reply"),
  ("/api/internal/discord/reply-check", "/api/internal/discord/reply"),
];

fn read_required() -> Value {
  json!({
    "read_required": true,
    "round": 1,
    "turn_text": "[time] user: synthetic request\n[time] agent: synthetic result",
    "target": "synthetic:thread",
  })
}

fn reading(findings: &[&str]) -> Reading {
  let answer = if findings.is_empty() {
    "(1) none\n(2) none".to_string()
  } else {
    format!(
      "{}\n(2) none",
      findings.iter().map(|finding| format!("(1) {finding}")).collect::<Vec<_>>().join("\n")
    )
  };
  Reading::Verdict {
    backend: "reader-stub".to_string(),
    answer,
    findings: findings.iter().map(|finding| finding.to_string()).collect(),
  }
}

fn no_verdict(reason: &str) -> Reading {
  Reading::NoVerdict(reason.to_string())
}

fn execute(
  check_endpoint: &str,
  post_endpoint: &str,
  text: &str,
  calls: &RefCell<Calls>,
  read: impl FnMut(&str, &str) -> Reading,
) -> Result<Value, CliExit> {
  run_reply(
    ReplySubmission {
      check_endpoint,
      post_endpoint,
      session_id: "session",
      text,
      check_extra: None,
      post_extra: None,
    },
    |endpoint, body| calls.borrow_mut().post(endpoint, body),
    read,
  )
}

#[test]
fn each_platform_holds_a_finding_records_it_and_posts_nothing() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls = Calls::new([read_required()]);
    let result = execute(
      check_endpoint,
      post_endpoint,
      "Synthetic reply states an unchecked result.",
      &calls,
      |_, _| reading(&["Synthetic reply states an unchecked result."]),
    );
    assert_eq!(result.unwrap_err().code, 3, "{check_endpoint}");
    let calls = calls.into_inner();
    assert_eq!(calls.requests.len(), 2, "{check_endpoint}");
    assert_eq!(calls.requests[1].0, COLD_READ_CHECK_PATH, "{check_endpoint}");
    assert_eq!(calls.requests[1].1["name"], "thread_reply", "{check_endpoint}");
    assert_eq!(calls.requests[1].1["findings"].as_array().unwrap().len(), 1, "{check_endpoint}");
    assert!(
      !calls.requests.iter().any(|(endpoint, _)| endpoint == post_endpoint),
      "{check_endpoint}"
    );
  }
}

#[test]
fn a_held_slack_reply_keeps_its_picture_out_of_preflight_and_post() {
  let calls = Calls::new([read_required()]);
  let check_extra = Map::from_iter([("thread".to_string(), json!("synthetic-thread"))]);
  let post_extra = Map::from_iter([
    ("thread".to_string(), json!("synthetic-thread")),
    ("pictures".to_string(), json!(["synthetic-picture-path"])),
  ]);
  let result = run_reply(
    ReplySubmission {
      check_endpoint: "/api/internal/slack/reply-check",
      post_endpoint: "/api/internal/slack/reply",
      session_id: "session",
      text: "Synthetic reply states an unchecked result.",
      check_extra: Some(&check_extra),
      post_extra: Some(&post_extra),
    },
    |endpoint, body| calls.borrow_mut().post(endpoint, body),
    |_, _| reading(&["Synthetic reply states an unchecked result."]),
  );
  assert_eq!(result.unwrap_err().code, 3);
  let calls = calls.into_inner();
  assert_eq!(calls.requests.len(), 2);
  assert_eq!(calls.requests[0].0, "/api/internal/slack/reply-check");
  assert!(calls.requests[0].1.get("pictures").is_none());
  assert_eq!(calls.requests[1].0, COLD_READ_CHECK_PATH);
  assert!(calls.requests[1].1.get("pictures").is_none());
}

#[test]
fn each_platform_posts_after_a_clean_read() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls = Calls::new([read_required()]);
    let result =
      execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| reading(&[]))
        .unwrap();
    assert_eq!(result["posted"], true, "{check_endpoint}");
    let calls = calls.into_inner();
    assert_eq!(calls.requests.len(), 2, "{check_endpoint}");
    assert_eq!(calls.requests[1].0, post_endpoint, "{check_endpoint}");
  }
}

#[test]
fn each_platform_posts_after_two_held_submissions_with_the_recorded_findings_left_on_the_session() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls = Calls::new([
      read_required(),
      read_required(),
      json!({"read_required": false, "findings": ["first finding", "second finding"], "target": "synthetic:thread"}),
    ]);
    let reads = RefCell::new(0);
    for finding in ["first finding", "second finding"] {
      let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
        *reads.borrow_mut() += 1;
        reading(&[finding])
      });
      assert_eq!(result.unwrap_err().code, 3, "{check_endpoint}");
    }
    let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
      panic!("the third submission must not start a reader")
    })
    .unwrap();
    assert_eq!(result["posted"], true, "{check_endpoint}");
    assert_eq!(*reads.borrow(), 2, "{check_endpoint}");
    let calls = calls.into_inner();
    assert_eq!(
      calls.requests.iter().filter(|(endpoint, _)| endpoint == COLD_READ_CHECK_PATH).count(),
      2,
      "{check_endpoint}"
    );
    assert!(
      calls.requests.iter().any(|(endpoint, _)| endpoint == post_endpoint),
      "{check_endpoint}"
    );
  }
}

#[test]
fn each_platform_skips_the_reader_when_no_other_message_requires_one() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls =
      Calls::new([json!({"read_required": false, "findings": [], "target": "synthetic:thread"})]);
    let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
      panic!("no stored other message means no reader launch")
    })
    .unwrap();
    assert_eq!(result["posted"], true, "{check_endpoint}");
    let calls = calls.into_inner();
    assert_eq!(calls.requests.len(), 2, "{check_endpoint}");
    assert_eq!(calls.requests[1].0, post_endpoint, "{check_endpoint}");
  }
}

#[test]
fn each_platform_records_a_failed_read_as_a_round_and_exits_1() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls = Calls::new([read_required()]);
    let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
      no_verdict("the reader timed out")
    });
    let error = result.unwrap_err();
    assert_eq!(error.code, 1, "{check_endpoint}");
    assert!(
      error.body["error"].as_str().unwrap().contains("the reader timed out"),
      "{check_endpoint}: {error:?}"
    );
    let calls = calls.into_inner();
    assert_eq!(calls.requests.len(), 2, "{check_endpoint}");
    assert_eq!(calls.requests[1].0, COLD_READ_CHECK_PATH, "{check_endpoint}");
    let record = &calls.requests[1].1;
    assert_eq!(record["name"], "thread_reply", "{check_endpoint}");
    assert_eq!(record["backend"], "none", "{check_endpoint}");
    let findings = record["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{check_endpoint}");
    assert!(findings[0].as_str().unwrap().contains("the reader timed out"), "{check_endpoint}");
    assert!(record.get("answer").is_none(), "{check_endpoint}");
    assert!(
      !calls.requests.iter().any(|(endpoint, _)| endpoint == post_endpoint),
      "{check_endpoint}"
    );
  }
}

#[test]
fn each_platform_posts_on_the_third_submission_after_two_failed_reads() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls = Calls::new([
      read_required(),
      read_required(),
      json!({"read_required": false, "findings": ["An earlier cold read of this reply the reader timed out."], "target": "synthetic:thread"}),
    ]);
    for _ in 0..2 {
      let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
        no_verdict("the reader timed out")
      });
      assert_eq!(result.unwrap_err().code, 1, "{check_endpoint}");
    }
    let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
      panic!("the third submission must not start a reader")
    })
    .unwrap();
    assert_eq!(result["posted"], true, "{check_endpoint}");
    let calls = calls.into_inner();
    assert_eq!(
      calls.requests.iter().filter(|(endpoint, _)| endpoint == COLD_READ_CHECK_PATH).count(),
      2,
      "{check_endpoint}"
    );
    assert!(
      calls.requests.iter().any(|(endpoint, _)| endpoint == post_endpoint),
      "{check_endpoint}"
    );
  }
}

#[test]
fn each_platform_replays_a_posted_request_without_starting_a_reader() {
  for (check_endpoint, post_endpoint) in PLATFORMS {
    let calls = Calls::new([json!({"posted": true, "text": "synthetic reply"})]);
    let result = execute(check_endpoint, post_endpoint, "Synthetic reply.", &calls, |_, _| {
      panic!("a replay must not start a reader")
    })
    .unwrap();
    assert_eq!(result["posted"], true, "{check_endpoint}");
    let calls = calls.into_inner();
    assert_eq!(calls.requests.len(), 1, "{check_endpoint}");
    assert_eq!(calls.requests[0].0, check_endpoint, "{post_endpoint}");
  }
}

#[test]
fn reader_none_and_listed_sentences_have_the_required_finding_shape() {
  let none = parse_questions("(1) none\n(2) none", 2).unwrap();
  assert_eq!(none.len(), 2);
  assert!(none.iter().all(Vec::is_empty));
  let parsed = parse_questions(
    "(1) The reply says the result is 8.\n(1) It says the code skips missing rows.\n(2) none",
    2,
  )
  .unwrap();
  assert_eq!(parsed[0], ["The reply says the result is 8", "It says the code skips missing rows"]);
  assert!(parsed[1].is_empty());
}
