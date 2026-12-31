use super::*;
use crate::record_cause::{record_error_cause, record_named_cause};

#[test]
fn unicode_case_folding_keeps_redaction_and_cause_matching() {
  assert_eq!(redact("api_Key=abcdefgh toKen=abcdefgh"), "api_Key=<redacted> toKen=<redacted>");
  assert_eq!(normalize("ſession_id=private"), "session_id=<session>");
  assert_eq!(match_cause("trace\nKILLED by signal", &[]), Some("KILLED by signal".to_string()));
  assert_eq!(clean("docſ/providers"), "");
}

fn cause(line: &str) -> ExtractedCause {
  ExtractedCause::Cause { line: line.to_string(), anchor: line.to_string() }
}

/// A backend notice in the shape the agent stderr log carries.
const SYNTHETIC_NOTICE: &str =
  r#"[claude-code:unrecognized_model] {"model":"synthetic-model","query_source":"sdk"}"#;

#[test]
fn a_cause_line_beside_a_backend_notice_still_names_the_cause() {
  let text = format!("{SYNTHETIC_NOTICE}\nAssertionError: expected two");
  let extracted = extract_run_cause(&[], None, &text, None, None);
  assert_eq!(extracted, cause("AssertionError: expected two"));
}

#[test]
fn the_two_improve_ux_exit_five_texts_share_one_signature_and_keep_a_cause() {
  let text = "improve runner: the previous round still runs: unit improve-ux.scope exists";
  let first = extract_run_cause(&[text], None, "", None, None);
  let second = extract_run_cause(&[text], None, "", None, None);
  assert_eq!(first, second);
  assert_eq!(
    run_signature("work", Some(5), "synthetic-backend", &first),
    "run:work:5:the previous round still runs: unit improve-ux.scope exists"
  );
  assert!(matches!(first, ExtractedCause::Cause { .. }));
}

#[test]
fn a_log_dump_with_no_error_line_yields_to_the_older_error_line() {
  let info = "timestamp=2026-10-18T09:05:08.980Z level=INFO run=568bf1ce message=stream providerID=opencode \
              modelID=deepseek-v4.1-flash-free session.id=ses_eb1cc31f3ffez6qkkXU1c8k14m small=false";
  let failure = "OpenCode backend failed: OpenCode SSE stream carried no session progress";
  let cause = extract_run_cause(&[failure, info], None, "", None, None);
  assert_eq!(
    cause,
    ExtractedCause::Cause { line: failure.to_string(), anchor: failure.to_string() }
  );
  assert_eq!(
    run_signature("review", Some(-15), "synthetic-backend", &cause),
    format!("run:review:-15:{failure}")
  );
}

#[test]
fn a_missing_yaml_frontmatter_skill_load_error_keeps_its_own_signature() {
  let cause = extract_run_cause(
    &[],
    None,
    "Reading additional input from stdin...\n\
     2026-10-19T06:09:24.154864Z ERROR codex_core::session::session: failed to load skill \
     /home/synthetic/.charliebot/skills/zhihu-colony-article/SKILL.md: missing YAML frontmatter delimited by ---",
    None,
    None,
  );
  assert_eq!(
    run_signature("work", Some(1), "synthetic-backend", &cause),
    "run:work:1:failed to load skill <path>: missing YAML frontmatter"
  );
}

#[test]
fn the_no_cause_shapes_are_closed_and_distinct() {
  let empty = extract_run_cause(&["\u{1b}[0m   "], None, "", None, None);
  assert_eq!(
    empty,
    ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() }
  );
  let whitespace = extract_run_cause(&["   \n\t"], None, "", None, None);
  assert_eq!(
    whitespace,
    ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() }
  );
  let whitespace_stderr = extract_run_cause(&[], None, "  \n ", None, None);
  assert_eq!(
    whitespace_stderr,
    ExtractedCause::NoCause { shape: NoCauseShape::EmptyText, anchor: String::new() }
  );

  let banner = extract_run_cause(
    &["Provider List: https://docs.litellm.ai/docs/providers"],
    None,
    "",
    None,
    None,
  );
  assert_eq!(
    banner,
    ExtractedCause::NoCause {
      shape: NoCauseShape::BannerOnly,
      anchor: "Provider List: https://docs.litellm.ai/docs/providers".to_string(),
    }
  );

  let terminal = extract_run_cause(&[], None, "", Some("api_error"), None);
  assert_eq!(
    terminal,
    ExtractedCause::NoCause {
      shape: NoCauseShape::TerminalReason,
      anchor: "terminal_reason=api_error".to_string()
    }
  );

  let exit = extract_run_cause(&[], None, "", None, None);
  assert_eq!(
    exit,
    ExtractedCause::NoCause { shape: NoCauseShape::ExitCodeOnly, anchor: String::new() }
  );

  let notice = extract_run_cause(&[SYNTHETIC_NOTICE], None, "", None, None);
  assert_eq!(
    notice,
    ExtractedCause::NoCause {
      shape: NoCauseShape::BackendNotice,
      anchor: SYNTHETIC_NOTICE.to_string()
    }
  );

  let progress = extract_run_cause(
    &[],
    None,
    "   Compiling charliebot-cli v0.1.0 (/home/synthetic/cli)\n    Finished `release` profile [optimized] target(s) in 1m",
    None,
    None,
  );

  for (cause, shape) in [
    (empty, NoCauseShape::EmptyText),
    (banner, NoCauseShape::BannerOnly),
    (terminal, NoCauseShape::TerminalReason),
    (exit, NoCauseShape::ExitCodeOnly),
    (notice, NoCauseShape::BackendNotice),
    (progress, NoCauseShape::NoErrorLine),
  ] {
    assert!(matches!(cause, ExtractedCause::NoCause { shape: found, .. } if found == shape));
    assert_eq!(
      run_signature("work", Some(1), "synthetic-backend", &cause),
      "run:work:1:no-cause:synthetic-backend"
    );
  }
}

#[test]
fn a_record_error_that_is_only_a_banner_a_notice_or_blank_names_no_cause() {
  assert_eq!(record_error_cause("Provider List: https://docs.litellm.ai/docs/providers", ""), None);
  assert_eq!(record_error_cause(SYNTHETIC_NOTICE, ""), None);
  assert_eq!(record_error_cause(" \n ", ""), None);
  let cause = record_error_cause(
    "pool 'claude-haiku' has no selectable member:\n- claude-haiku: quota exhausted",
    "",
  );
  assert!(matches!(cause, Some(ExtractedCause::Cause { .. })), "{cause:?}");
}

#[test]
fn a_record_error_that_is_only_the_cut_end_of_progress_lines_names_no_cause() {
  // The record keeps the last 500 characters of the run's stderr. When the stderr holds progress lines alone and the
  // cut falls inside one, the record's first line keeps only the end of that line, without its prefix.
  let stderr = concat!(
    "improve launch: review backend claude-code-gemini-flash (cc-anthropic-compatible)\n",
    "origin/main fetched 2026-12-18T06:18:58Z into refs/improve/inflight/improve_code_style_ at 61e0eb4f\n",
    "inflight-files: skipped draft pull request #4799 on branch charliebot/task-1794922401-7fcdd60a ",
    "(last updated 2026-11-17T13:34:20Z): its files make no claim\n",
    "inflight-files: dropped the claim of branch charliebot/task-1797956641-5fafaa17 ",
    "(merged pull request #1234 at 2026-12-22T01:02:03Z): no commit of the branch is later than the merge\n",
    "improve runner: the launch directory /home/synthetic/improve/launch/round-1 is kept: ",
    "the round facts are not all in the evidence directory\n",
    "inflight-files: dropped the claim of worktree /home/synthetic/.charliebot/worktrees/charliebot-task-",
    "1797956641-5fafaa17 (branch charliebot/task-1797956641-5fafaa17; the worktree stays on disk): ",
    "no task record names it\n",
  );
  assert!(stderr.len() > 500, "{}", stderr.len());
  let error = &stderr[stderr.len() - 500..];
  assert!(!error.starts_with("inflight-files:"), "{error}");
  assert_eq!(record_error_cause(error, stderr), None);
  assert_eq!(record_named_cause(error, stderr), None);

  // A single progress line longer than the cut leaves a one-line record error with the same end.
  let line = format!("inflight-files: dropped the claim of {}", "x".repeat(520));
  let error = &line[line.len() - 500..];
  assert_eq!(record_named_cause(error, &line), None);
  assert_eq!(record_error_cause(error, &line), None);
}

#[test]
fn the_colored_three_line_litellm_banner_is_no_cause() {
  let banner = "\u{1b}[1;31mProvider List: https://docs.litellm.ai/docs/providers\u{1b}[0m\n\
                \u{1b}[1;31mGive Feedback / Get Help: https://github.com/BerriAI/litellm/issues/new\u{1b}[0m\n\
                \u{1b}[1;31mLiteLLM.Info: If you need to debug this error, use `litellm._turn_on_debug()'.\u{1b}[0m";
  let cause = extract_run_cause(&[banner], None, "", None, None);
  assert_eq!(
    cause,
    ExtractedCause::NoCause { shape: NoCauseShape::BannerOnly, anchor: anchor(banner.trim()) }
  );
}

#[test]
fn a_cut_short_banner_line_is_no_cause() {
  let text = "lm.ai/docs/providers\n\u{1b}[1;31mProvider List: https://docs.litellm.ai/docs/providers\u{1b}[0m";
  let cause = extract_run_cause(&[text], None, "", None, None);
  assert!(
    matches!(cause, ExtractedCause::NoCause { shape: NoCauseShape::BannerOnly, .. }),
    "{cause:?}"
  );
}

#[test]
fn a_single_error_word_takes_its_whole_line() {
  let cause = extract_run_cause(
    &["starting\nError: No deferred tool marker found in the transcript\nrest"],
    None,
    "",
    None,
    None,
  );
  let ExtractedCause::Cause { line, .. } = cause else { panic!("{cause:?}") };
  assert_eq!(line, "Error: No deferred tool marker found in the transcript");
}

#[test]
fn a_word_at_the_end_of_a_single_line_text_takes_that_line() {
  let extracted = extract_run_cause(&["the run failed"], None, "", None, None);
  let ExtractedCause::Cause { line, .. } = extracted else { panic!("{extracted:?}") };
  assert_eq!(line, "the run failed");
}

#[test]
fn a_word_that_merely_contains_oom_is_not_an_oom_kill() {
  let extracted = extract_run_cause(&["the room is out of scope"], None, "", None, None);
  assert_eq!(extracted, cause("the room is out of scope"));
}

#[test]
fn other_text_is_a_cause_and_a_terminal_reason_with_a_status_is_not_no_cause() {
  let other = extract_run_cause(&["something unexpected happened"], None, "", None, None);
  assert_eq!(other, cause("something unexpected happened"));
  let status = extract_run_cause(&[], None, "", Some("api_error status=503"), None);
  assert!(matches!(status, ExtractedCause::Cause { .. }));
}

#[test]
fn a_request_id_that_holds_a_status_digit_run_names_no_cause() {
  let text = "upstream call failed for request 0a401b2c-3d4e-4f50-8a61-7b8c9d0e1f2a";
  let cause = extract_run_cause(&[text], None, "", None, None);
  assert_eq!(
    run_signature("work", Some(1), "synthetic-backend", &cause),
    "run:work:1:upstream call failed for request <uuid>"
  );
}

/// A synthetic result error in the shape a LiteLLM-routed backend reports. The request id is its only per-request
/// value.
fn payment_error(request_id: &str) -> String {
  format!(
    "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance (request_id: {request_id})\n\n\
     LiteLLM: model group 'deepseek-flash' failed with the error above. No fallback was attempted."
  )
}

#[test]
fn result_errors_that_differ_only_in_request_id_share_one_signature() {
  // The first id's hex digits hold `401`, which must not read as an auth failure.
  let first = payment_error("0a401b2c-3d4e-4f50-8a61-7b8c9d0e1f2a");
  let second = payment_error("9c7d6e5f-4a3b-4c2d-8e1f-0a9b8c7d6e5f");
  let first = run_signature(
    "work",
    Some(1),
    "synthetic-backend",
    &extract_run_cause(&[], Some(&first), "", None, None),
  );
  let second = run_signature(
    "work",
    Some(1),
    "synthetic-backend",
    &extract_run_cause(&[], Some(&second), "", None, None),
  );
  assert_eq!(first, second);
  assert_eq!(
    first,
    "run:work:1:API Error: <n> litellm.BadRequestError: OpenAIException - Insufficient Balance \
     (request_id: <uuid>) LiteLLM: model group 'deepseek-flash' failed with the error above. \
     No fallback was attempted."
  );
}

/// A result error whose class word is the auth pattern's `401`. The message after the status names the failure.
const TAGS_CONFIGURATION_RESULT: &str = "Failed to authenticate. API Error: 401 Not allowed to access model due to \
  tags configuration. Passed model=deepseek-flash and tags=['deepseek']";

#[test]
fn an_auth_class_word_keys_the_line_that_names_the_failure() {
  let extracted = extract_run_cause(&[], Some(TAGS_CONFIGURATION_RESULT), "", None, None);
  assert_eq!(
    run_signature("manager_turn", Some(1), "synthetic-backend", &extracted),
    "run:manager_turn:1:Failed to authenticate. API Error: <n> Not allowed to access model due to tags \
     configuration. Passed model=deepseek-flash and tags=['deepseek']"
  );
}

#[test]
fn a_vertex_policy_refusal_keys_on_its_sentence_not_on_the_login_line() {
  // A manager turn's result text, as the Vertex route's policy refusal carried it (2026-11-12).
  let refusal = r#"Failed to authenticate. API Error: 403 litellm.BadRequestError: Vertex_ai_betaException BadRequestError - b'{\n  "error": {\n    "code": 403,\n    "message": "Request rejected in accordance with our terms of use and policies.",\n    "status": "PERMISSION_DENIED"\n  }\n}\n'"#;
  let extracted = extract_run_cause(&[], Some(refusal), "", None, None);
  assert_eq!(
    run_signature("manager_turn", Some(1), "synthetic-backend", &extracted),
    "run:manager_turn:1:Request rejected in accordance with our terms of use and policies."
  );
}

/// The signature of one result error, for a run of the synthetic backend.
fn result_signature(result: &str) -> String {
  run_signature(
    "work",
    Some(1),
    "synthetic-backend",
    &extract_run_cause(&[], Some(result), "", None, None),
  )
}

#[test]
fn auth_failures_with_other_messages_get_other_signatures() {
  let expired = result_signature("Failed to authenticate. API Error: 401 OAuth token has expired");
  assert_eq!(expired, "run:work:1:Failed to authenticate. API Error: <n> OAuth token has expired");
  assert_ne!(expired, result_signature(TAGS_CONFIGURATION_RESULT));
}

#[test]
fn auth_failures_that_differ_only_in_request_id_share_one_signature() {
  let first = result_signature(
    "Failed to authenticate. API Error: 401 Not allowed (request_id: 0a401b2c-3d4e-4f50-8a61-7b8c9d0e1f2a)",
  );
  let second = result_signature(
    "Failed to authenticate. API Error: 401 Not allowed (request_id: 9c7d6e5f-4a3b-4c2d-8e1f-0a9b8c7d6e5f)",
  );
  assert_eq!(first, second);
}

#[test]
fn timeouts_with_other_messages_get_other_signatures() {
  let gateway = extract_run_cause(
    &["Request timed out after 30 s waiting for the gateway"],
    None,
    "",
    None,
    None,
  );
  let stream = extract_run_cause(
    &["Connection timed out while reading the model stream"],
    None,
    "",
    None,
    None,
  );
  assert_ne!(
    run_signature("work", Some(1), "synthetic-backend", &gateway),
    run_signature("work", Some(1), "synthetic-backend", &stream)
  );
}

#[test]
fn normalization_removes_ids_numbers_timestamps_and_paths() {
  let text = "run 023536a4-48d6-5183-b9f9-8b588ffa0e43 failed at 2026-11-01T20:19:51.151464Z after 12 s in \
              /home/synthetic/.charliebot/sessions/023536a4-48d6-5183-b9f9-8b588ffa0e43/data";
  assert_eq!(normalize(text), "run <uuid> failed at <ts> after <n>s in <path>");
  assert_eq!(normalize("sessions/023536a4-48d6-5183-b9f9-8b588ffa0e43/data"), "<session>/data");
}

#[test]
fn secrets_do_not_reach_a_signature_or_an_anchor() {
  let text = "api_key=abcdefgh12345678 Authorization: Bearer abcdefgh12345 sk-abcdefgh12345";
  let redacted = redact(text);
  assert!(!redacted.contains("abcdefgh"));
  assert!(redacted.contains("<redacted>"));
}
