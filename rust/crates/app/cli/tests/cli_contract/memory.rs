//! `charliebot memory query` under a run token, and `charliebot memory proposal commit`'s refusals.
//!
//! A run token fixes the query's audience to the worker and is valid only for a launched, unended run. The token
//! strings are signed fixtures: each names the run and session that the test writes into the sandbox.

use super::support::{Finished, Sandbox, run};

/// A token for `query-run` of `query-session`, audience worker. The run is launched and not ended in the test that uses it.
const ACTIVE_TOKEN: &str = "eyJhZ2VudCI6IndvcmtlciIsInJ1bl9pZCI6InF1ZXJ5LXJ1biIsInNlc3Npb25faWQiOiJxdWVyeS1zZXNzaW9uIn0.Y1OaKnAN_kPUJ2MqGp1mQZCBgSXlCMHBMwxOjiK0oCc";
/// A token for `missing-run` of `missing-session`, which the sandbox does not contain.
const UNKNOWN_RUN_TOKEN: &str = "eyJhZ2VudCI6IndvcmtlciIsInJ1bl9pZCI6Im1pc3NpbmctcnVuIiwic2Vzc2lvbl9pZCI6Im1pc3Npbmctc2Vzc2lvbiJ9.iXd71O4env_nFwi3Z--tA5npA2oFDt9fpbMbWPFLijk";
/// A token for `unlaunched-run` of `query-session`: the run directory exists but the run has not launched.
const UNLAUNCHED_TOKEN: &str = "eyJhZ2VudCI6IndvcmtlciIsInJ1bl9pZCI6InVubGF1bmNoZWQtcnVuIiwic2Vzc2lvbl9pZCI6InF1ZXJ5LXNlc3Npb24ifQ.-U6XklEhs1_pfU9_2DIN6HtS4AxEj_cVxK4vVO2ukME";

const WORKER_ENTRY: &str =
  "---\nscope: user\ntopic: beta\naudience: worker\ntitle: Worker Entry\n---\nworker body\n";

/// The operator key and one worker-audience entry on topic `beta`, which every query reads.
fn write_store(sandbox: &Sandbox) {
  sandbox.write("home/credentials.yaml", "charliebot:\n  access_key: query-op-key\n");
  sandbox.write("home/memory/topics", "beta\n");
  sandbox.write("home/memory/entries/beta/worker.md", WORKER_ENTRY);
}

/// The worker session `query-session` with the run `run_id`, whose run metadata is `run_metadata`.
fn write_worker_session(sandbox: &Sandbox, run_id: &str, run_metadata: &str, chat_events: &str) {
  sandbox.write("home/sessions/query-session/metadata.json", "{\"profile\":\"worker\"}\n");
  sandbox
    .write(&format!("home/sessions/query-session/data/runs/{run_id}/metadata.json"), run_metadata);
  sandbox.write("home/sessions/query-session/data/chat_events.jsonl", chat_events);
}

const LAUNCHED_RUN: &str = "{\"id\":\"query-run\",\"pid\":42,\"pid_start\":\"synthetic-start\"}\n";

/// Run `memory query --topic beta` with `token` as the run credential.
fn query_with_token(sandbox: &Sandbox, token: &str, extra: &[&str]) -> Finished {
  let mut args = vec!["memory", "query", "--topic", "beta"];
  args.extend_from_slice(extra);
  run(sandbox.charliebot(&args).env("CHARLIEBOT_RUN_TOKEN", token))
}

#[test]
#[ignore = "integration"]
fn test_query_active_run_token_rejects_audience_broadening() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);
  write_worker_session(&sandbox, "query-run", LAUNCHED_RUN, "");

  let finished = query_with_token(&sandbox, ACTIVE_TOKEN, &["--audience", "master"]);

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_query_invalid_run_token_refuses() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);

  let finished = query_with_token(&sandbox, "invalid", &[]);

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_query_unknown_run_token_refuses() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);

  let finished = query_with_token(&sandbox, UNKNOWN_RUN_TOKEN, &[]);

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_active_run_token_fixes_the_audience() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);
  sandbox.write(
    "home/memory/entries/alpha/master.md",
    "---\nscope: user\ntopic: alpha\naudience: master\ntitle: Master Entry\n---\nmaster body\n",
  );
  sandbox.write("home/memory/topics", "alpha resident\nbeta\n");
  write_worker_session(&sandbox, "query-run", LAUNCHED_RUN, "");

  let finished = query_with_token(&sandbox, ACTIVE_TOKEN, &[]);

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("worker body"), "{}", finished.stdout);
  assert!(!finished.stdout.contains("master body"), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_ended_run_token_refuses() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);
  write_worker_session(
    &sandbox,
    "query-run",
    LAUNCHED_RUN,
    "{\"type\":\"run_finished\",\"run_id\":\"query-run\"}\n",
  );

  let finished = query_with_token(&sandbox, ACTIVE_TOKEN, &[]);

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_unlaunched_run_token_refuses() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);
  write_worker_session(&sandbox, "unlaunched-run", "{\"id\":\"unlaunched-run\"}\n", "");

  let finished = query_with_token(&sandbox, UNLAUNCHED_TOKEN, &[]);

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(!finished.stderr.is_empty(), "the refusal names its reason on stderr");
}

#[test]
#[ignore = "integration"]
fn test_query_takes_one_entry_as_topic_slug() {
  let sandbox = Sandbox::new();
  write_store(&sandbox);
  sandbox.write(
    "home/memory/entries/beta/other.md",
    "---\nscope: user\ntopic: beta\naudience: master\ntitle: Other Entry\n---\nother body\n",
  );
  write_worker_session(&sandbox, "query-run", LAUNCHED_RUN, "");
  let query = |args: &[&str]| run(&mut sandbox.charliebot(&[&["memory", "query"], args].concat()));

  let one = query(&["--topic", "beta/other"]);
  assert_eq!(one.code, 0, "{}", one.stderr);
  assert!(
    one.stdout.contains("other body") && !one.stdout.contains("worker body"),
    "{}",
    one.stdout
  );

  let mixed =
    query(&["--topic", "beta", "--topic", "beta/other", "--topic", "beta/other", "--index"]);
  assert_eq!(mixed.code, 0, "{}", mixed.stderr);
  assert_eq!(mixed.stdout.lines().count(), 2, "{}", mixed.stdout);

  for unknown in ["beta/absent", "absent", "absent/other"] {
    let refused = query(&["--topic", unknown]);
    assert_eq!(refused.code, 1, "{}", refused.stderr);
    assert!(refused.stdout.is_empty() && refused.stderr.contains(unknown), "{}", refused.stderr);
  }

  // The run token's worker audience does not read the master entry.
  let outside = query_with_token(&sandbox, ACTIVE_TOKEN, &["--topic", "beta/other"]);
  assert_eq!(outside.code, 0, "{}", outside.stderr);
  assert!(
    !outside.stdout.contains("Other Entry") && !outside.stdout.contains("other body"),
    "{}",
    outside.stdout
  );
}

/// The environment of a proposal commit: git reads no system config and the home is the sandbox's own.
fn proposal_commit(sandbox: &Sandbox, path: &str) -> Finished {
  let message = sandbox.root().join("m");
  sandbox.write("m", "a message\n");
  run(
    sandbox
      .charliebot(&[
        "memory",
        "proposal",
        "commit",
        path,
        "--message-file",
        message.to_str().expect("a UTF-8 path"),
      ])
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env("HOME", sandbox.root().join("git-home"))
      .env("PATH", "/usr/bin:/bin"),
  )
}

#[test]
#[ignore = "integration"]
fn test_commit_refuses_an_escaping_path() {
  let sandbox = Sandbox::new();

  let finished = proposal_commit(&sandbox, "../x");

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(finished.stderr.contains("../x"), "{}", finished.stderr);
}

#[test]
#[ignore = "integration"]
fn test_commit_refuses_before_open() {
  let sandbox = Sandbox::new();

  let finished = proposal_commit(&sandbox, "entries/a/b.md");

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(
    !sandbox.home().join("memory-proposal").exists(),
    "a refused commit creates no proposal worktree"
  );
}
