//! A last-round repair that a review commits without a rebase, landed by a continuation review of the same round. The
//! round's start is the first attempt's, so the repair, dated after it, is the review's own move, and the head takes
//! the chain's final review. The continuation's own start, after the repair, would class the repair as another run's.

use super::*;

const SESSION_CONTINUATION_REPAIR: &str = "00000000-0000-4000-8000-000000000079";

/// Writes the record of a repo review run `id` that read `sha` and started at `started` (an RFC 3339 instant) under the
/// session's run records, and returns it as the landing call reads it. Every run reviews `synthetic-work-run`.
fn write_review_run(session_dir: &Path, repo: &Path, id: &str, sha: &str, started: &str) -> run_records::RunRecord {
  let value = serde_json::json!({
    "id": id,
    "session_id": SESSION_CONTINUATION_REPAIR,
    "kind": "review",
    "review_of_run_id": "synthetic-work-run",
    "repo_path": repo.display().to_string(),
    "work_commits": 1,
    "review_start_sha": sha,
    "started_at": started,
  });
  let run_dir = layout::runs_dir(session_dir).join(id);
  fs::create_dir_all(&run_dir).expect("the run directory is created");
  fs::write(run_dir.join(run_records::RUN_METADATA_NAME), value.to_string()).expect("the run record is written");
  serde_json::from_value(value).expect("the review run record parses")
}

/// The Unix seconds of an RFC 3339 instant, which a commit made at that instant carries as its dates.
fn instant_secs(instant: &str) -> i64 {
  UtcDateTime::parse(instant).expect("the instant parses").into_inner().unix_timestamp()
}

/// The round's first attempt starts at 07:15:30 and commits its repair at 07:20:00. A continuation of the round starts
/// at 07:33:34, after the repair, and lands the head. The round's start is the first attempt's, so the repair is the
/// review's own move: the head takes the chain's final review, and nothing is pushed.
#[tokio::test]
#[ignore = "integration"]
async fn a_last_round_repair_without_a_rebase_takes_the_final_review_of_its_continuation() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = synthetic_queue_repo(root.path(), "main");
  let origin_url = format!("file://{}", root.path().join("origin.git").display());
  git_ok(&repo, &["remote", "set-url", "origin", &origin_url]);
  let work = task_clone(root.path(), "task");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  write_task_session(&home, SESSION_CONTINUATION_REPAIR, &repo, &work, "task");
  let ctx =
    TaskLanding::load(&home, SESSION_CONTINUATION_REPAIR, &test_config(&home)).await.expect("the task session loads");
  let reviewed = head(&work);
  let last_round = LandingRecord {
    state: STATE_REVIEW_NEEDED.to_string(),
    fix_rounds: MAX_FIX_ROUNDS,
    ..queue_record(704, &reviewed)
  };
  write_landing_record(&ctx.session_dir, &last_round).expect("the chain's last record is written");
  write_review_run(&ctx.session_dir, &repo, "round-first", &reviewed, "2026-12-18T07:15:30.948Z");
  commit_authored_at(&work, "repair.txt", "repair\n", instant_secs("2026-12-18T07:20:00.000Z"));
  let continuation = write_review_run(&ctx.session_dir, &repo, "continuation", &reviewed, "2026-12-18T07:33:34.648Z");
  let options = LandOptions {
    review: crate::landing_caller::ReviewGuard::of_run(&home, Some(&continuation))
      .expect("the continuation reads its round"),
    ..LandOptions::default()
  };
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let tip = main_tip(&work).await;

  let review = land_in(&ctx, &RuntimeHooks::new(), &home, &options, &remote)
    .await
    .expect("the continuation takes the chain's final review");
  assert_eq!(review.state, STATE_FINAL_REVIEW_NEEDED, "{review:?}");
  assert_eq!(review.sha, head(&work), "the final review reads the repaired head");
  assert_eq!(review.fix_rounds, MAX_FIX_ROUNDS, "{review:?}");
  assert!(review.final_step_taken, "{review:?}");
  assert_eq!(main_tip(&work).await, tip, "nothing is pushed");
}
