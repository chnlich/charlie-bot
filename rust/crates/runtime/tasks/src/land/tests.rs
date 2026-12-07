use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};

use super::ci_gate::{
  CheckRead, PullRequestWorkflow, ci_passed_at, judge_ci, pull_request_trigger, pull_request_workflows, read_check_runs,
};
use super::shared::{parse_commit_messages, pr_text_genre_path};
use super::*;
use crate::github_api::GhOutput;
use serde_json::json;

fn workflow(path: &str, body: &str) -> (String, String) {
  (path.to_string(), body.to_string())
}

/// The `ci.yml` of the gate tests: an unfiltered `pull_request` workflow whose jobs register as `rust-test` and `Lint`.
const CI_WORKFLOW: &str = "name: CI\non:\n  pull_request:\n  push:\n    branches:\n      - main\njobs:\n  rust-test: {}\n  lint:\n    name: Lint\n";

fn ci_only() -> Vec<PullRequestWorkflow> {
  pull_request_workflows(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW)]).expect("the workflow parses")
}

/// One check run of a job; a check with no conclusion is still running.
fn check(name: &str, conclusion: Option<&str>) -> Value {
  match conclusion {
    Some(conclusion) => json!({
      "name": name, "status": "completed", "conclusion": conclusion, "completed_at": "2026-11-10T03:00:00Z",
    }),
    None => json!({ "name": name, "status": "in_progress" }),
  }
}

#[test]
fn a_removed_line_is_left_out_of_the_added_text() {
  let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old fictionalmarker\n+new text\n";
  assert_eq!(added_text(patch), "diff --git a/x b/x\n+++ b/x\nnew text\n");
}

#[test]
fn one_commit_supplies_its_subject_and_trimmed_body() {
  let commits = parse_commit_messages("Add the route\n\nExplain the contract.\n\0");
  let text = resolve_pr_text(&commits, &LandOptions::default()).expect("one commit resolves");
  assert_eq!(text.title, "Add the route");
  assert_eq!(text.body, "Explain the contract.");
}

#[test]
fn several_commits_need_both_an_explicit_title_and_body() {
  let commits =
    parse_commit_messages("Add the route\n\nExplain the contract.\n\0Handle errors\n\nName the failure.\n\0");
  let refusal = resolve_pr_text(&commits, &LandOptions::default()).expect_err("two commits need explicit text");
  let refusal = format!("{refusal:#}");
  assert!(refusal.contains("2 commits"), "{refusal}");
  assert!(refusal.contains("--title"), "{refusal}");
  assert!(refusal.contains(&pr_text_genre_path()), "{refusal}");
  let title_only = LandOptions { title: Some("Routing".to_string()), ..LandOptions::default() };
  assert!(resolve_pr_text(&commits, &title_only).is_err());
  let body_only = LandOptions { body: Some("Why.".to_string()), ..LandOptions::default() };
  assert!(resolve_pr_text(&commits, &body_only).is_err());
  let explicit =
    LandOptions { title: Some("Routing".to_string()), body: Some("Why.".to_string()), ..LandOptions::default() };
  assert_eq!(
    resolve_pr_text(&commits, &explicit).expect("explicit text resolves"),
    ResolvedPrText { title: "Routing".to_string(), body: "Why.".to_string() }
  );
}

#[test]
fn explicit_pr_text_replaces_commit_derived_values() {
  let options = LandOptions {
    title: Some("Resolved title".to_string()),
    body: Some("Resolved body".to_string()),
    evidence_dir: None,
    caller_run_token: None,
  };
  let text = resolve_pr_text(&[], &options).expect("explicit values need no commit range");
  assert_eq!(text, ResolvedPrText { title: "Resolved title".to_string(), body: "Resolved body".to_string() });
}

#[test]
fn an_empty_explicit_title_fails_validation() {
  let options = LandOptions { title: Some(" \t\n".to_string()), ..LandOptions::default() };
  assert!(options.validate().is_err());
  assert!(resolve_pr_text(&[], &options).is_err());
}

#[test]
fn an_evidence_directory_that_is_not_a_directory_fails_validation() {
  let dir = tempfile::tempdir().expect("temporary directory is available");
  let missing = LandOptions { evidence_dir: Some(dir.path().join("absent")), ..LandOptions::default() };
  assert!(missing.validate().is_err());
  let present = LandOptions { evidence_dir: Some(dir.path().to_path_buf()), ..LandOptions::default() };
  present.validate().expect("an existing directory passes");
}

#[test]
fn a_missing_commit_title_fails_when_the_range_is_empty() {
  assert!(resolve_pr_text(&[], &LandOptions::default()).is_err());
}

#[test]
fn a_green_head_passes_on_its_check_runs_alone() {
  // No runs list is read: the check runs of the sha carry the whole verdict.
  let check_runs = json!([check("rust-test", Some("success")), check("Lint", Some("skipped"))]);
  assert_eq!(judge_ci(&ci_only(), &check_runs, 300), CiVerdict::Pass);
}

#[test]
fn a_failed_required_check_names_itself_and_its_url() {
  let check_runs = json!([
    check("rust-test", Some("success")),
    { "name": "Lint", "status": "completed", "conclusion": "failure", "html_url": "https://runs/1" },
  ]);
  assert_eq!(
    judge_ci(&ci_only(), &check_runs, 300),
    CiVerdict::Failed {
      failing: vec![CheckRow {
        name: "Lint".to_string(),
        conclusion: Some("failure".to_string()),
        url: Some("https://runs/1".to_string()),
        completed_at: None,
      }]
    }
  );
}

#[test]
fn a_failing_check_outside_the_pull_request_workflows_does_not_decide() {
  let check_runs =
    json!([check("rust-test", Some("success")), check("Lint", Some("success")), check("codecov", Some("failure"))]);
  assert_eq!(judge_ci(&ci_only(), &check_runs, 300), CiVerdict::Pass);
}

#[test]
fn a_failing_job_of_a_filtered_pull_request_workflow_still_decides() {
  let docs =
    workflow(".github/workflows/docs.yml", "on:\n  pull_request:\n    paths:\n      - 'docs/**'\njobs:\n  docs: {}\n");
  let workflows = pull_request_workflows(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW), docs]).unwrap();
  // A filtered workflow that did not register is not expected: the green jobs pass.
  let green = json!([check("rust-test", Some("success")), check("Lint", Some("success"))]);
  assert_eq!(judge_ci(&workflows, &green, 300), CiVerdict::Pass);
  // Once it registers, its failure decides as it does for an unfiltered workflow.
  let failed =
    json!([check("rust-test", Some("success")), check("Lint", Some("success")), check("docs", Some("failure")),]);
  assert!(matches!(judge_ci(&workflows, &failed, 300), CiVerdict::Failed { .. }));
}

#[test]
fn no_check_run_waits_until_the_not_started_clock_expires() {
  assert_eq!(judge_ci(&ci_only(), &json!([]), 60), CiVerdict::Waiting);
  assert_eq!(
    judge_ci(&ci_only(), &json!([]), NOT_STARTED_SECS + 1),
    CiVerdict::NotStarted { workflow: ".github/workflows/ci.yml".to_string() }
  );
}

#[test]
fn one_expected_workflow_not_yet_registered_is_not_started_past_ten_minutes() {
  let integration =
    workflow(".github/workflows/integration.yml", "on:\n  pull_request:\njobs:\n  rust-integration: {}\n");
  let workflows = pull_request_workflows(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW), integration]).unwrap();
  let check_runs = json!([check("rust-test", Some("success")), check("Lint", Some("success"))]);
  assert_eq!(judge_ci(&workflows, &check_runs, 60), CiVerdict::Waiting);
  assert_eq!(
    judge_ci(&workflows, &check_runs, NOT_STARTED_SECS + 1),
    CiVerdict::NotStarted { workflow: ".github/workflows/integration.yml".to_string() }
  );
}

#[test]
fn a_running_check_waits_and_times_out_after_ninety_minutes() {
  let check_runs = json!([check("rust-test", None), check("Lint", Some("success"))]);
  assert_eq!(judge_ci(&ci_only(), &check_runs, 60), CiVerdict::Waiting);
  assert_eq!(judge_ci(&ci_only(), &check_runs, TIMEOUT_SECS + 1), CiVerdict::Timeout);
}

#[test]
fn a_registered_workflow_with_a_job_that_has_not_registered_is_not_green() {
  let check_runs = json!([check("rust-test", Some("success"))]);
  assert_eq!(judge_ci(&ci_only(), &check_runs, 60), CiVerdict::Waiting);
  assert_eq!(judge_ci(&ci_only(), &check_runs, TIMEOUT_SECS + 1), CiVerdict::Timeout);
}

/// Reads a sha's check runs through a scripted `gh` that answers one page per call. Returns the read and the endpoint
/// of each call.
async fn read_pages(pages: Vec<Vec<Value>>) -> (CheckRead, Vec<String>) {
  let replies = RefCell::new(VecDeque::from(pages));
  let endpoints = RefCell::new(Vec::new());
  let run = |args: Vec<String>| {
    endpoints.borrow_mut().push(args.last().cloned().unwrap_or_default());
    let page = replies.borrow_mut().pop_front().expect("the script has a page for each call");
    let total = page.len();
    let body = json!({ "total_count": total, "check_runs": page }).to_string();
    let stdout = format!("HTTP/2.0 200 OK\r\n\r\n{body}").into_bytes();
    std::future::ready(Ok::<GhOutput, anyhow::Error>(GhOutput { success: true, stdout, stderr: String::new() }))
  };
  let read = read_check_runs(&run, "acme/widgets", "abc123").await.expect("the pages read");
  (read, endpoints.into_inner())
}

#[tokio::test]
async fn required_checks_on_a_second_page_count() {
  let full_page: Vec<Value> = (0..100).map(|index| check(&format!("other-{index}"), Some("success"))).collect();
  let second_page = vec![check("rust-test", Some("success")), check("Lint", Some("failure"))];
  let (read, endpoints) = read_pages(vec![full_page, second_page]).await;
  assert_eq!(
    endpoints,
    [
      "repos/acme/widgets/commits/abc123/check-runs?per_page=100&page=1",
      "repos/acme/widgets/commits/abc123/check-runs?per_page=100&page=2",
    ]
  );
  let CheckRead::Runs(runs) = read else { panic!("no rate limit was answered") };
  let CiVerdict::Failed { failing } = judge_ci(&ci_only(), &runs, 300) else {
    panic!("the Lint failure on the second page decides")
  };
  assert_eq!(failing.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(), ["Lint"]);
}

#[test]
fn only_pull_request_workflows_are_read_and_their_filter_is_kept() {
  let workflows = [
    workflow(".github/workflows/ci.yml", CI_WORKFLOW),
    workflow(
      ".github/workflows/docs.yml",
      "name: Docs\non:\n  pull_request:\n    paths:\n      - 'docs/**'\njobs:\n  docs: {}\n",
    ),
    workflow(
      ".github/workflows/nightly.yml",
      "name: Nightly\non:\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  nightly: {}\n",
    ),
    workflow(".github/workflows/triage.yml", "name: Triage\non: [push, workflow_dispatch]\njobs: {}\n"),
    workflow(".github/workflows/legacy.yml", "name: Legacy\ntriggers: [push]\njobs: {}\n"),
  ];
  let found = pull_request_workflows(&workflows).unwrap();
  let shape: Vec<(&str, bool)> = found.iter().map(|workflow| (workflow.path.as_str(), workflow.filtered)).collect();
  assert_eq!(shape, [(".github/workflows/ci.yml", false), (".github/workflows/docs.yml", true)]);
  // A job registers under its `name` when it sets one, and under its key otherwise.
  assert_eq!(found[0].jobs, ["rust-test", "Lint"]);
}

#[test]
fn a_workflow_that_does_not_parse_fails_the_gate_instead_of_dropping_out() {
  let broken = [workflow(".github/workflows/ci.yml", "on: [pull_request\n")];
  assert!(pull_request_workflows(&broken).is_err());
}

#[test]
fn an_unfiltered_null_or_listed_pull_request_trigger_is_not_filtered() {
  assert_eq!(
    pull_request_trigger(&serde_yaml::from_str::<serde_yaml::Value>("on: pull_request").unwrap()),
    Some(false)
  );
  assert_eq!(
    pull_request_trigger(&serde_yaml::from_str::<serde_yaml::Value>("on:\n  pull_request:\njobs: {}").unwrap()),
    Some(false)
  );
  assert_eq!(
    pull_request_trigger(&serde_yaml::from_str::<serde_yaml::Value>("on: [push, pull_request]").unwrap()),
    Some(false)
  );
  assert_eq!(
    pull_request_trigger(
      &serde_yaml::from_str::<serde_yaml::Value>("on:\n  pull_request:\n    branches-ignore:\n      - wip-*").unwrap()
    ),
    Some(true)
  );
  assert_eq!(pull_request_trigger(&serde_yaml::from_str::<serde_yaml::Value>("on: push").unwrap()), None);
}

fn record(state: &str, sha: &str, head_pushed_at: &str, rebase_retries: i64) -> LandingRecord {
  LandingRecord {
    state: state.to_string(),
    repo: "owner/repo".to_string(),
    base: "main".to_string(),
    sha: sha.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: Some(head_pushed_at.to_string()),
    ci_passed_at: None,
    pushed_at: None,
    rebase_retries,
    queue_ref: None,
  }
}

#[test]
fn a_rebase_that_rewrote_the_head_restarts_both_clocks_and_counts_a_retry() {
  let prev = record(STATE_WAITING, "a".repeat(40).as_str(), "2026-11-10T01:00:00Z", 2);
  // The same head sha keeps the previous round's push time and retry count.
  let sha = "a".repeat(40);
  assert_eq!(carried_pushed_at(Some(&prev), &sha, "2026-11-10T02:00:00Z"), Some("2026-11-10T01:00:00Z".to_string()));
  // A rebase's rewrite starts both clocks again and counts one retry; the caller asks only
  // about a rebase that rewrote the head, so a round without one never reaches the question.
  let new_sha = "b".repeat(40);
  assert_eq!(
    carried_pushed_at(Some(&prev), &new_sha, "2026-11-10T02:00:00Z"),
    Some("2026-11-10T02:00:00Z".to_string())
  );
  assert!(rewrite_counts_as_retry(Some(&prev), true));
  // The first rebase of a task without a previous round is the initial base, not a retry.
  assert!(!rewrite_counts_as_retry(None, true));
  // A terminal record is dropped before this point, but a fresh round over one keeps its retries.
  let landed = record(STATE_LANDED, new_sha.as_str(), "2026-11-10T01:30:00Z", 3);
  assert_eq!(
    carried_pushed_at(Some(&landed), new_sha.as_str(), "2026-11-10T04:00:00Z"),
    Some("2026-11-10T01:30:00Z".to_string())
  );
}

#[test]
fn push_rejections_split_a_verified_move_from_the_terminal_classes() {
  // Repository rules keep their pr-merge-required answer.
  assert_eq!(
    push_rejection_kind("remote: error: GH013: Repository rule violations found for refs/heads/main"),
    PushRejection::RepositoryRules
  );
  assert_eq!(
    push_rejection_kind("! [remote rejected] main -> main (repository rules prohibit push)"),
    PushRejection::RepositoryRules
  );
  // Only git's own report of a stale remote tip classifies as a possible base move.
  assert_eq!(
    push_rejection_kind(
      "To github.com:owner/repo.git\n ! [rejected] abc123 -> main (non-fast-forward)\nerror: failed to push some refs"
    ),
    PushRejection::NonFastForward
  );
  assert_eq!(
    push_rejection_kind(
      "To github.com:owner/repo.git\n ! [rejected] abc123 -> main (fetch first)\nerror: failed to push some refs"
    ),
    PushRejection::NonFastForward
  );
  // A lease check that found the ref already moved names the same possible base move.
  assert_eq!(
    push_rejection_kind(
      "remote: error: cannot lock ref 'refs/heads/main': is at 1111111 but expected 2222222\n\
         To https://github.com/owner/repo.git\n ! [remote rejected] abc123 -> main (cannot lock ref)\n\
         error: failed to push some refs"
    ),
    PushRejection::NonFastForward
  );
  // A hook refusal, an SSH reset, a timeout and an auth error each carry their own class.
  let hook = "pre-push: push to dev is restricted; use merge_to_dev.sh <branch>\n\
                error: failed to push some refs to 'gitee.com:owner/repo.git'";
  assert_eq!(push_rejection_kind(hook), PushRejection::Refused);
  assert_eq!(
    push_rejection_kind(
      "remote: push to main is restricted; use merge_to_dev.sh <branch>\nTo ../origin.git\n\
         ! [remote rejected] abc123 -> main (pre-receive hook declined)\n\
         error: failed to push some refs to '../origin.git'"
    ),
    PushRejection::Refused
  );
  // A ref-lock failure without the lease wording is a local or hook lock conflict, not a move.
  assert_eq!(
    push_rejection_kind(
      "remote: error: cannot lock ref 'refs/heads/main': Unable to create 'refs/heads/main.lock': File exists"
    ),
    PushRejection::Refused
  );
  assert_eq!(
    push_rejection_kind(
      "kex_exchange_identification: read: Connection reset by peer\nfatal: Could not read from remote repository."
    ),
    PushRejection::Transport
  );
  assert_eq!(push_rejection_kind("git push timed out after 120.0s"), PushRejection::Timeout);
  assert_eq!(
    push_rejection_kind("ssh: connect to host gitee.com port 22: Connection timed out"),
    PushRejection::Timeout
  );
  assert_eq!(
    push_rejection_kind("git@gitee.com: Permission denied (publickey).\nfatal: Could not read from remote repository."),
    PushRejection::Auth
  );
}

#[test]
fn landing_states_carry_distinct_exit_codes_with_the_landings_at_zero() {
  let states = [
    (STATE_LANDED, 0),
    (STATE_LANDED_NO_CI, 0),
    (STATE_APPROVED_NOT_LANDED, 0),
    (STATE_WAITING, 8),
    (STATE_REBASE_CONFLICT, 3),
    (STATE_CI_FAILED, 4),
    (STATE_CI_NOT_STARTED, 5),
    (STATE_CI_TIMEOUT, 6),
    (STATE_PR_MERGE_REQUIRED, 7),
  ];
  let mut codes = Vec::new();
  for (state, expected) in states {
    let code = LandState::try_from(state).expect("state parses").exit_code();
    assert_eq!(code, expected, "state {state}");
    codes.push(code);
  }
  let nonzero: HashSet<i32> = codes.into_iter().filter(|code| *code != 0).collect();
  assert_eq!(nonzero.len(), 6);
}

#[test]
fn the_landing_record_round_trips_through_landing_json() {
  let session = tempfile::tempdir().expect("temporary directory is available");
  let record = LandingRecord {
    state: STATE_LANDED.to_string(),
    repo: "owner/repo".to_string(),
    base: "main".to_string(),
    sha: "a".repeat(40),
    pr_url: Some("https://github.com/owner/repo/pull/7".to_string()),
    checks: vec![CheckRow {
      name: "rust-test".to_string(),
      conclusion: Some("success".to_string()),
      url: Some("https://runs/1".to_string()),
      completed_at: Some("2026-11-10T03:00:00Z".to_string()),
    }],
    head_pushed_at: Some("2026-11-10T02:00:00Z".to_string()),
    ci_passed_at: Some("2026-11-10T03:01:00Z".to_string()),
    pushed_at: Some("2026-11-10T03:02:00Z".to_string()),
    rebase_retries: 1,
    queue_ref: None,
  };
  write_landing_record(session.path(), &record).expect("the record is written");
  assert_eq!(read_landing_record(session.path()).expect("the record is read"), Some(record));
}

#[test]
fn a_malformed_landing_record_is_an_error_and_a_missing_one_is_none() {
  let session = tempfile::tempdir().expect("temporary directory is available");
  assert_eq!(read_landing_record(session.path()).expect("no record reads as none"), None);
  std::fs::write(session.path().join(LANDING_FILE_NAME), "{not json").expect("the malformed record is written");
  assert!(read_landing_record(session.path()).is_err());
}

#[test]
fn the_ci_passed_at_is_the_last_completed_check() {
  let check_runs = json!([
    { "name": "a", "status": "completed", "conclusion": "success", "completed_at": "2026-11-10T03:00:00Z" },
    { "name": "b", "status": "completed", "conclusion": "success", "completed_at": "2026-11-10T03:04:00Z" },
  ]);
  assert_eq!(ci_passed_at(&check_runs), Some("2026-11-10T03:04:00Z".to_string()));
}

#[test]
fn the_remote_url_names_the_owner_repo_path() {
  assert_eq!(git::repo_from_remote_url("https://github.com/owner/repo.git"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("git@github.com:owner/repo.git"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("ssh://git@github.com/owner/repo"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("ssh://git@github.com:22/owner/repo.git"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("https://github.com/owner/repo/"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("not-a-remote"), None);
}

/// The check reads each changed file that still exists, and a changed Rust file's whole crate, so a `cfg(test)`
/// module declared in an unchanged parent is test code. A file the diff removed is left out.
#[test]
fn the_literal_check_reads_the_changed_files_and_the_crates_of_changed_rust_files() {
  use std::fs;
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path();
  let crate_dir = worktree.join("rust/crates/x/y");
  fs::create_dir_all(crate_dir.join("src")).unwrap();
  fs::write(crate_dir.join("Cargo.toml"), "[package]\n").unwrap();
  fs::write(crate_dir.join("src/lib.rs"), "").unwrap();
  fs::write(crate_dir.join("src/extra.rs"), "").unwrap();
  fs::create_dir_all(worktree.join("scripts")).unwrap();
  fs::write(worktree.join("scripts/run.sh"), "").unwrap();
  fs::write(worktree.join("scripts/notes.txt"), "").unwrap();
  let changed =
    ["rust/crates/x/y/src/extra.rs".to_string(), "scripts/run.sh".to_string(), "scripts/removed.sh".to_string()];
  assert_eq!(literal_check_paths(worktree, &changed).unwrap(), vec![crate_dir, worktree.join("scripts/run.sh")]);
  // A path under a regular file fails to stat with something other than "not found": that is an error, not a skip.
  assert!(literal_check_paths(worktree, &["scripts/notes.txt/run.sh".to_string()]).is_err());
}

/// A changed file that holds a backend literal refuses the landing and names its file and line; once the literal is
/// gone the same file passes.
#[test]
fn a_backend_literal_in_a_changed_file_refuses_the_landing_and_a_clean_file_passes() {
  use std::fs;
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path();
  fs::create_dir_all(worktree.join("scripts")).unwrap();
  fs::write(worktree.join("scripts/run.sh"), "echo ok\nmodel=claude-opus-5-5\n").unwrap();
  let paths = [worktree.join("scripts/run.sh")];
  let added = AddedLines::from([(PathBuf::from("scripts/run.sh"), BTreeSet::from([2]))]);
  let text = format!(
    "{:#}",
    refuse_backend_literals(&Registry::new(), &worktree.join("home"), worktree, &paths, &added).unwrap_err()
  );
  assert!(text.contains("scripts/run.sh:2") && text.contains("claude-opus-5-5"), "{text}");

  fs::write(worktree.join("scripts/run.sh"), "echo ok\n").unwrap();
  refuse_backend_literals(&Registry::new(), &worktree.join("home"), worktree, &paths, &added)
    .expect("a clean file passes");
}
