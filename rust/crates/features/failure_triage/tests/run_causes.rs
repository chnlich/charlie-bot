//! The reasons of the five failed runs that failure-triage group G06 cites, and of the progress shapes behind them.
//!
//! Each fixture under `fixtures/run_causes/` is the error material of one run from the host's run store: its `error`
//! events, the error text and terminal reason of its newest `result` event, and its `agent.stderr.log`. Home paths,
//! project names and ids are replaced with synthetic values; the error text keeps its shape. Each reason is the last
//! real error line of its run, never a progress line, and an ssh transport drop names itself.

use charliebot_failure_triage::{ExtractedCause, NoCauseShape, extract_run_cause, run_signature};
use serde_json::Value;

const SSH_BROKEN_PIPE: &str = "client_loop: send disconnect: Broken pipe";

/// One run's error material, as the scan reads it from the run's record, its event log and its stderr log.
struct RunMaterial {
  backend: String,
  exit_code: i32,
  errors: Vec<String>,
  result_error: Option<String>,
  terminal_reason: Option<String>,
  stderr: String,
}

impl RunMaterial {
  fn from_fixture(text: &str) -> RunMaterial {
    let value: Value = serde_json::from_str(text).expect("the fixture is JSON");
    let text_of = |key: &str| value[key].as_str().map(str::to_string);
    RunMaterial {
      backend: text_of("backend").expect("the fixture names a backend"),
      exit_code: value["exit_code"].as_i64().expect("the fixture names an exit code") as i32,
      errors: value["errors"]
        .as_array()
        .expect("the fixture lists its errors")
        .iter()
        .map(|error| error.as_str().expect("an error is text").to_string())
        .collect(),
      result_error: text_of("result_error"),
      terminal_reason: text_of("terminal_reason"),
      stderr: text_of("stderr").expect("the fixture holds its stderr"),
    }
  }

  fn cause(&self) -> ExtractedCause {
    let errors: Vec<&str> = self.errors.iter().map(String::as_str).collect();
    extract_run_cause(
      &errors,
      self.result_error.as_deref(),
      &self.stderr,
      self.terminal_reason.as_deref(),
      None,
    )
  }

  fn signature(&self) -> String {
    run_signature("work", Some(self.exit_code), &self.backend, &self.cause())
  }
}

fn fixture(name: &str) -> RunMaterial {
  let text = match name {
    "c2f86284" => include_str!("fixtures/run_causes/c2f86284.json"),
    "224ddd6d" => include_str!("fixtures/run_causes/224ddd6d.json"),
    "a7f6b881" => include_str!("fixtures/run_causes/a7f6b881.json"),
    "2e250fa1" => include_str!("fixtures/run_causes/2e250fa1.json"),
    "e6231b8a" => include_str!("fixtures/run_causes/e6231b8a.json"),
    other => panic!("no fixture for run {other}"),
  };
  RunMaterial::from_fixture(text)
}

fn reason(cause: ExtractedCause) -> String {
  match cause {
    ExtractedCause::Cause { line, .. } => line,
    other => panic!("expected a cause, found {other:?}"),
  }
}

#[test]
fn the_ssh_drop_is_the_reason_of_the_two_compile_block_runs() {
  assert_eq!(fixture("c2f86284").signature(), format!("run:work:-1:{SSH_BROKEN_PIPE}"));
  assert_eq!(fixture("224ddd6d").signature(), format!("run:work:255:{SSH_BROKEN_PIPE}"));
}

#[test]
fn the_result_error_of_a_rejected_request_is_the_reason() {
  assert_eq!(
    fixture("a7f6b881").signature(),
    "run:work:-1:API Error: Request rejected (<n>) · No deployments available for selected model, Try again in <n> \
     seconds. Passed model=deepseek-flash. pre-call-checks=True, cooldown_list=[]"
  );
}

#[test]
fn the_error_event_of_a_missing_transcript_is_the_reason() {
  assert_eq!(
    fixture("2e250fa1").signature(),
    "run:work:-1:the held conversation <uuid> has no transcript on any pool login (main, invite-<n>, ext-<n>, ext-<n>, \
     ext-<n>, ext-<n>, dataset)"
  );
}

#[test]
fn the_first_line_naming_the_failed_authentication_is_the_reason() {
  let run = fixture("e6231b8a");
  assert_eq!(
    reason(run.cause()),
    "Failed to authenticate. API Error: 403 litellm.BadRequestError: Vertex_aiException BadRequestError - {"
  );
}

#[test]
fn the_compile_progress_naming_the_failure_crate_is_no_reason() {
  // The c2f86284 error text without its ssh lines: Compiling lines, one naming the failure crate, then a Finished line.
  let run = fixture("c2f86284");
  let progress: String = run.errors[0]
    .lines()
    .filter(|line| !line.contains("client_loop"))
    .collect::<Vec<_>>()
    .join("\n");
  let cause = extract_run_cause(&[progress.as_str()], None, "", None, None);
  assert!(
    matches!(cause, ExtractedCause::NoCause { shape: NoCauseShape::NoErrorLine, .. }),
    "{cause:?}"
  );
}

#[test]
fn the_git_fetch_line_is_no_reason_of_a_stderr_only_run() {
  // The 2e250fa1 stderr alone: a fetch line leads the Compiling lines and a Finished line ends them.
  let run = fixture("2e250fa1");
  let cause = extract_run_cause(&[], None, &run.stderr, None, None);
  assert!(
    matches!(cause, ExtractedCause::NoCause { shape: NoCauseShape::NoErrorLine, .. }),
    "{cause:?}"
  );
  assert_eq!(
    run_signature("work", Some(-1), "claude-haiku", &cause),
    "run:work:-1:no-cause:claude-haiku"
  );
}

#[test]
fn each_ssh_transport_message_names_its_interruption() {
  for line in [
    SSH_BROKEN_PIPE,
    "packet_write_wait: Connection to 192.0.2.10 port 22: Broken pipe",
    "Read from remote host 192.0.2.10: Connection reset by peer",
    "Connection reset by 192.0.2.10 port 22",
    "Connection to 192.0.2.10 closed by remote host.",
  ] {
    let text = format!("   Compiling charliebot-cli v0.1.0 (/home/synthetic/cli)\n{line}");
    assert_eq!(reason(extract_run_cause(&[text.as_str()], None, "", None, None)), line);
  }
}

#[test]
fn a_termination_signal_names_the_signal_not_the_build_before_it() {
  let stderr = concat!(
    "   Compiling charliebot-cli v0.1.0 (/home/synthetic/cli)\n",
    "    Finished `release` profile [optimized] target(s) in 1m 37s\n",
    "Terminated\n",
    "Running as unit: improve-decoupling.scope; invocation ID: 0\n",
    "improve boundary: write-only Landlock ABI 8, 20 writable paths, decoupling",
  );
  let cause = extract_run_cause(&[], None, stderr, None, None);
  assert_eq!(
    run_signature("work", Some(143), "claude-code-improve-host3", &cause),
    "run:work:143:Terminated"
  );
}

#[test]
fn the_last_error_line_is_the_reason_even_when_it_directly_follows_another() {
  let text = "the run failed\nexception raised here";
  assert_eq!(reason(extract_run_cause(&[text], None, "", None, None)), "exception raised here");
}

#[test]
fn a_progress_line_and_a_status_digit_inside_a_task_id_name_no_cause() {
  // The skipped-draft line of run 9f8f55d0 alone: its task id holds 1794922401, a 401 inside an identifier.
  let progress = "inflight-files: skipped draft pull request #4799 on branch \
    charliebot/task-1794922401-7fcdd60a (last updated 2026-11-17T13:34:20Z): its files make no claim";
  let cause = extract_run_cause(&[], None, progress, None, None);
  assert!(
    matches!(cause, ExtractedCause::NoCause { shape: NoCauseShape::NoErrorLine, .. }),
    "{cause:?}"
  );
  // The run's own line that carries the same id names no status code either.
  let own = "warning: charliebot/task-1794922401-7fcdd60a was not pruned";
  let cause = extract_run_cause(&[], None, own, None, None);
  assert!(
    matches!(cause, ExtractedCause::NoCause { shape: NoCauseShape::NoErrorLine, .. }),
    "{cause:?}"
  );
  // A status code that stands as a token still names its line.
  assert_eq!(
    reason(extract_run_cause(&[], None, "request failed with status 401", None, None)),
    "request failed with status 401"
  );
}

#[test]
fn a_status_code_token_names_the_block_from_its_own_line() {
  let text = "the stream ended early\n503 upstream unavailable";
  assert_eq!(reason(extract_run_cause(&[text], None, "", None, None)), "503 upstream unavailable");
}

#[test]
fn the_round_end_exit_names_the_run_after_its_progress_lines() {
  let stderr = concat!(
    "origin/main fetched 2026-12-18T06:18:58Z into refs/improve/inflight/improve_code_style_ at 61e0eb4f\n",
    "inflight-files: skipped draft pull request #4799 on branch charliebot/task-1794922401-7fcdd60a ",
    "(last updated 2026-11-17T13:34:20Z): its files make no claim\n",
    "improve runner: the previous round still runs, so the direction clone keeps its checkout: /home/synthetic/x\n",
    "improve launch: exited 5 during the round end\n",
  );
  assert_eq!(
    reason(extract_run_cause(&[], None, stderr, None, None)),
    "improve launch: exited 5 during the round end"
  );
}
