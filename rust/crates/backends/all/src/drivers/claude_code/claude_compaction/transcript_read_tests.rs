//! Tests of the transcript reads around a compaction run.

use std::fs;

use super::tests::{config, emit_sink};
use super::*;

// The one blocking thread is occupied, so a transcript read sent to the pool waits while this thread goes on to
// delete the file. A run that read it on the async thread would have found it.
#[test]
fn a_held_transcript_read_leaves_the_async_thread_free() {
  let root = tempfile::tempdir().unwrap();
  let cfg = config(&root.path().join("home"));
  let account = root.path().join("account");
  let transcript = account.join("projects/work/session-id.jsonl");
  fs::create_dir_all(transcript.parent().unwrap()).unwrap();
  fs::write(&transcript, "{\"type\":\"user\",\"message\":{}}\n").unwrap();
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .max_blocking_threads(1)
    .build()
    .unwrap();
  runtime.block_on(async {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || held.recv());
    let (emit, _events) = emit_sink();
    let run = run_compaction(CompactionRun {
      argv: vec![root.path().join("absent").to_string_lossy().into_owned()],
      env: Env::new(),
      cwd: root.path(),
      config_dir: &account,
      session_id: "session-id",
      family: "fable",
      model: "claude-fable-5-1",
      trigger: "manual",
      failure_trigger: None,
      pre_tokens: None,
      emit: &emit,
      cfg: &cfg,
      session_cgroup_id: None,
      account_label: "acct-a",
      timeout_duration: StdDuration::from_secs(30),
    });
    tokio::pin!(run);
    tokio::select! {
      biased;
      _ = &mut run => panic!("the run finished while the blocking pool was occupied"),
      () = tokio::task::yield_now() => {}
    }
    fs::remove_file(&transcript).unwrap();

    release.send(()).unwrap();
    let error = run.await.unwrap().error.unwrap();
    assert!(error.starts_with("no transcript for session-id"), "{error}");
    holder.await.unwrap().unwrap();
  });
}

#[test]
fn one_pass_reads_the_boundaries_the_cost_state_and_the_newest_metadata() {
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join("session.jsonl");
  let cost = |tokens: u64| {
    format!(r#"{{"type":"cost-state","modelUsage":{{"m":{{"inputTokens":{tokens}}}}}}}"#)
  };
  let boundary = |tokens: u64| {
    format!(
      r#"{{"type":"system","subtype":"compact_boundary","compactMetadata":{{"postTokens":{tokens}}}}}"#
    )
  };
  fs::write(&path, format!("{}\n", cost(1))).unwrap();
  let reading = read_compaction_state(&path).unwrap();
  assert_eq!((reading.boundaries, reading.boundary_metadata), (0, None));
  assert_eq!(Value::Object(reading.model_usage), json!({"m": {"inputTokens": 1}}));

  let half_written = &boundary(9)[..40];
  fs::write(
    &path,
    [boundary(5), cost(1), boundary(7), cost(2), half_written.to_string()].join("\n"),
  )
  .unwrap();
  let reading = read_compaction_state(&path).unwrap();
  assert_eq!(reading.boundaries, 2);
  assert_eq!(reading.boundary_metadata, Some(json!({"post_tokens": 7})));
  assert_eq!(Value::Object(reading.model_usage), json!({"m": {"inputTokens": 2}}));
}
