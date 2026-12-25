//! The `charliebot taste` binary surface: the help lists the six verbs and a row round-trips through the store.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Sandbox {
  _temp: TempDir,
  home: PathBuf,
}

impl Sandbox {
  fn new() -> Self {
    let temp = tempfile::tempdir().expect("the test temp directory is created");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("the CharlieBot home is created");
    Self { _temp: temp, home }
  }

  fn run(&self, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args(args)
      .env("CHARLIEBOT_HOME", &self.home)
      .output()
      .expect("the charliebot binary runs")
  }

  fn row_file(&self, row: &Value) -> PathBuf {
    let path = self.home.join("row.json");
    fs::write(&path, row.to_string()).expect("the row file is written");
    path
  }
}

fn valid_row() -> Value {
  json!({
    "type": "row",
    "decided_at": "2026-10-16T12:00:00+00:00",
    "domain": "work/code-review",
    "kind": "choice",
    "situation": "a plan fork: change the code or write it as a known limitation",
    "options": ["change the code", "write it as a known limitation"],
    "recommended": "change the code",
    "chosen": "write it as a known limitation",
    "reason": "未说明",
    "source": {"session_id": "sess-1", "url": "/?session=sess-1", "event_id": "evt-1"}
  })
}

fn row_with_comment_item(item: u64) -> Value {
  let mut row = valid_row();
  row["situation"] =
    json!("a comment batch item: the comment batch answers several numbered items");
  row["source"]["comment_item"] = json!(item);
  row
}

fn stdout(output: &Output) -> String {
  String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

fn stderr(output: &Output) -> String {
  String::from_utf8(output.stderr.clone()).expect("stderr is UTF-8")
}

#[test]
#[ignore = "integration"]
fn taste_help_lists_the_six_subcommands() {
  let sandbox = Sandbox::new();
  let output = sandbox.run(&["taste", "--help"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let help = stdout(&output);
  for verb in ["add", "mark", "query", "index", "candidates", "repeat-input"] {
    assert!(help.contains(verb), "the help lists {verb}:\n{help}");
  }
}

#[test]
#[ignore = "integration"]
fn a_row_round_trips_through_add_query_index_and_mark() {
  let sandbox = Sandbox::new();
  let path = sandbox.row_file(&valid_row());
  let path = path.to_str().expect("the row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", path]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(stdout(&output).trim(), "T1");

  let output = sandbox.run(&["taste", "query", "--domain", "work/code-review"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let query = stdout(&output);
  assert!(query.contains("T1"), "{query}");
  assert!(query.contains("write it as a known limitation"), "{query}");

  let output = sandbox.run(&["taste", "index"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let index = stdout(&output);
  assert!(index.starts_with("Taste index:"), "{index}");
  assert!(index.ends_with("work/code-review"), "{index}");

  let output =
    sandbox.run(&["taste", "mark", "T1", "--covered-by", "memory:work/code-review/known-limits"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let output = sandbox.run(&["taste", "query", "--domain", "work/code-review"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let query = stdout(&output);
  let lines: Vec<&str> = query.lines().collect();
  assert_eq!(lines.len(), 1, "the covered row prints once and no active row is left:\n{query}");
  assert!(lines[0].starts_with("T1 "), "{query}");
  assert!(lines[0].contains("[covered by memory:work/code-review/known-limits]"), "{query}");

  let output = sandbox.run(&["taste", "add", "--file", path]);
  assert!(!output.status.success(), "a repeated source and chosen is refused");
  assert!(stderr(&output).contains("duplicate of T1"), "{}", stderr(&output));
}

#[test]
#[ignore = "integration"]
fn two_comment_items_of_one_event_land_and_a_rerun_of_one_is_refused() {
  let sandbox = Sandbox::new();
  let first = sandbox.row_file(&row_with_comment_item(3));
  let first = first.to_str().expect("the row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", first]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(stdout(&output).trim(), "T1");

  let second = sandbox.row_file(&row_with_comment_item(5));
  let second = second.to_str().expect("the row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", second]);
  assert!(
    output.status.success(),
    "two decisions from different items of one event both land despite the same chosen: {}",
    stderr(&output)
  );
  assert_eq!(stdout(&output).trim(), "T2");

  sandbox.row_file(&row_with_comment_item(3));
  let output = sandbox.run(&["taste", "add", "--file", first]);
  assert!(!output.status.success(), "a second extraction of one decision is refused");
  assert!(stderr(&output).contains("duplicate of T1"), "{}", stderr(&output));

  let output = sandbox.run(&["taste", "query", "--domain", "work/code-review", "--json"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let rows: Vec<Value> = stdout(&output)
    .lines()
    .map(|line| serde_json::from_str(line).expect("each queried row is JSON"))
    .collect();
  let items: Vec<Option<u64>> =
    rows.iter().map(|row| row["source"]["comment_item"].as_u64()).collect();
  assert_eq!(items, [Some(3), Some(5)], "each row records its comment item: {rows:?}");
}

#[test]
#[ignore = "integration"]
fn a_row_without_a_comment_item_is_refused_when_added_twice() {
  let sandbox = Sandbox::new();
  let path = sandbox.row_file(&valid_row());
  let path = path.to_str().expect("the row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", path]);
  assert!(output.status.success(), "{}", stderr(&output));
  let output = sandbox.run(&["taste", "add", "--file", path]);
  assert!(!output.status.success(), "a row with no item number keeps today's duplicate check");
  assert!(stderr(&output).contains("duplicate of T1"), "{}", stderr(&output));
}

#[test]
#[ignore = "integration"]
fn a_row_with_a_comment_item_lands_beside_an_older_row_of_the_same_event_without_one() {
  let sandbox = Sandbox::new();
  let plain = sandbox.row_file(&valid_row());
  let plain = plain.to_str().expect("the row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", plain]);
  assert!(output.status.success(), "{}", stderr(&output));

  let numbered = sandbox.row_file(&row_with_comment_item(5));
  let numbered = numbered.to_str().expect("the row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", numbered]);
  assert!(
    output.status.success(),
    "an item number never equals an absent one, so the row lands beside the older row: {}",
    stderr(&output)
  );
  assert_eq!(stdout(&output).trim(), "T2");
}

#[test]
#[ignore = "integration"]
fn not_a_question_pick_entry_candidates_and_records_one_choice_row_in_temp_home() {
  let sandbox = Sandbox::new();
  let session_id = "sess-not-a-question";
  let session_dir = charliebot_core::config::sessions_dir_in(&sandbox.home).join(session_id);
  let events_path = charliebot_store::layout::chat_events_path(&session_dir);
  fs::create_dir_all(events_path.parent().expect("events parent")).expect("data dir");
  fs::write(
    session_dir.join(charliebot_core::metadata_slot::METADATA_FILE_NAME),
    r#"{"profile":"manager"}"#,
  )
  .expect("metadata");

  let recommendation = "Deploy config change";
  let pick_answer = format!("This should not be a question → {recommendation}");
  let web_reply = json!({
    "type": "web_reply",
    "id": "w1",
    "content": format!(
      "Q1: {recommendation} or Hold change? Recommended: {recommendation}. Confirm take off to deploy."
    ),
    "timestamp": "2026-11-22T10:00:00+00:00",
  });
  let pick_comment = json!({
    "type": "user",
    "id": "u1",
    "content": format!(
      "[Artifact comments · /sessions/{session_id}/artifacts/plan_v1.html] (1)\n\n▸ Q1: Which rollout action?\n↳ {pick_answer}"
    ),
    "timestamp": "2026-11-22T10:05:00+00:00",
  });
  fs::write(&events_path, format!("{web_reply}\n{pick_comment}\n")).expect("chat events");

  let output = sandbox.run(&[
    "taste",
    "candidates",
    "--since",
    "2026-11-22T00:00:00+00:00",
    "--sources",
    "comments",
  ]);
  assert!(output.status.success(), "{}", stderr(&output));
  let candidates: Vec<Value> = stdout(&output)
    .lines()
    .map(|line| serde_json::from_str(line).expect("candidate JSON"))
    .collect();
  assert_eq!(candidates.len(), 1, "{candidates:?}");
  assert!(candidates[0]["text"].as_str().expect("candidate text").contains(&pick_answer));
  assert!(
    candidates[0]["previous_web_reply"]
      .as_str()
      .expect("previous web reply")
      .contains("Confirm take off to deploy.")
  );

  let row_file = sandbox.row_file(&json!({
    "type": "row",
    "decided_at": "2026-11-22T10:05:00+00:00",
    "domain": "charliebot/approval-flow",
    "kind": "choice",
    "situation": "whether to deploy a reversible config change or hold it",
    "options": [recommendation, "Hold change"],
    "recommended": recommendation,
    "chosen": recommendation,
    "reason": pick_answer,
    "source": {
      "session_id": session_id,
      "url": format!("/?session={session_id}"),
      "event_id": "u1",
      "comment_item": 1,
    },
    "supersedes": null,
  }));
  let row_path = row_file.to_str().expect("row file path is UTF-8");
  let output = sandbox.run(&["taste", "add", "--file", row_path]);
  assert!(output.status.success(), "{}", stderr(&output));
  assert_eq!(stdout(&output).trim(), "T1");

  let output = sandbox.run(&["taste", "query", "--domain", "charliebot/approval-flow", "--json"]);
  assert!(output.status.success(), "{}", stderr(&output));
  let rows: Vec<Value> = stdout(&output)
    .lines()
    .map(|line| serde_json::from_str(line).expect("queried row JSON"))
    .collect();
  assert_eq!(rows.len(), 1, "high-consequence take-off step yields no extra row: {rows:?}");
  assert_eq!(rows[0]["kind"], "choice");
  assert_eq!(rows[0]["options"], json!([recommendation, "Hold change"]));
  assert_eq!(rows[0]["recommended"], recommendation);
  assert_eq!(rows[0]["chosen"], recommendation);
  assert_eq!(rows[0]["reason"], pick_answer);
  assert!(
    rows[0]["reason"].as_str().expect("reason string").starts_with("This should not be a question")
  );
}

/// Runs git in `repo` with a fixed identity and commit moment.
fn git(repo: &std::path::Path, moment: &str, args: &[&str]) {
  let output = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args([
      "-c",
      "user.name=t",
      "-c",
      "user.email=t@example.invalid",
      "-c",
      "core.hooksPath=/dev/null",
    ])
    .args(args)
    .env("GIT_AUTHOR_DATE", moment)
    .env("GIT_COMMITTER_DATE", moment)
    .env_remove("GIT_DIR")
    .env_remove("GIT_WORK_TREE")
    .output()
    .expect("git runs");
  assert!(output.status.success(), "{}", stderr(&output));
}

fn write(path: &std::path::Path, text: &str) {
  fs::create_dir_all(path.parent().expect("a parent")).expect("directories are created");
  fs::write(path, text).expect("the file is written");
}

#[test]
#[ignore = "integration"]
fn repeat_input_holds_the_records_of_the_window_start_and_the_messages_inside_the_window() {
  let sandbox = Sandbox::new();
  let repo = sandbox.home.join("repo");
  let rule = |name: &str| format!("- {name}: a rule sentence that is long enough to be listed.\n");
  write(&repo.join("prompts/master.md"), &rule("old master"));
  write(&repo.join("prompts/cron/job/prompt.md"), &rule("cron prompt"));
  write(&repo.join("skills/slack/SKILL.md"), &rule("slack skill"));
  write(&repo.join("skills/gmail/SKILL.md"), &rule("gmail skill"));
  git(&repo, "2026-10-01T00:00:00Z", &["init", "-q"]);
  git(&repo, "2026-10-01T00:00:00Z", &["add", "."]);
  git(&repo, "2026-10-01T00:00:00Z", &["commit", "-qm", "old"]);
  write(&repo.join("prompts/master.md"), &rule("new master"));
  git(&repo, "2026-11-22T12:00:00Z", &["commit", "-qam", "new"]);
  write(&sandbox.home.join("memory/entries/work/a.md"), &rule("memory entry"));

  let row = |id: &str, decided_at: &str, event: &str| {
    let mut row = valid_row();
    row["id"] = json!(id);
    row["decided_at"] = json!(decided_at);
    row["chosen"] = json!(format!("choice {id}"));
    row["source"]["event_id"] = json!(event);
    format!("{row}\n")
  };
  write(
    &sandbox.home.join("taste/rows.jsonl"),
    &[
      row("T1", "2026-08-01T00:00:00+00:00", "old"),
      row("T2", "2026-11-01T00:00:00+00:00", "e2"),
      row("T3", "2026-11-01T00:00:00+00:00", "inside-window"),
      row("T4", "2026-11-22T00:00:00+00:00", "e4"),
    ]
    .concat(),
  );

  let session = charliebot_core::config::sessions_dir_in(&sandbox.home).join("session-abcdef");
  write(
    &session.join(charliebot_core::metadata_slot::METADATA_FILE_NAME),
    r#"{"profile":"manager"}"#,
  );
  let event = |kind: &str, id: &str, content: &str, timestamp: &str| {
    format!("{}\n", json!({"type": kind, "id": id, "content": content, "timestamp": timestamp}))
  };
  write(
    &charliebot_store::layout::chat_events_path(&session),
    &[
      event("user", "before", "said before the window", "2026-11-21T00:00:00Z"),
      event(
        "web_reply",
        "w1",
        "See https://example.invalid/p for the page.",
        "2026-11-22T01:00:00Z",
      ),
      event(
        "user",
        "inside-window",
        "[Artifact comments · /p.html] (1)\n\n▸ Which one?\n↳ the first one",
        "2026-11-22T02:00:00Z",
      ),
      format!(
        "{}\n",
        json!({"type": "user", "id": "probe", "content": "a probe of the server switch",
          "timestamp": "2026-11-22T03:00:00Z", "request_id": "switch-server-probe:session-abcdef"})
      ),
      event("user", "after", "said at the window end", "2026-11-23T00:00:00Z"),
    ]
    .concat(),
  );

  let output = sandbox.run(&[
    "taste",
    "repeat-input",
    "--since",
    "2026-11-22T00:00:00Z",
    "--until",
    "2026-11-23T00:00:00Z",
    "--repo",
    repo.to_str().expect("the repo path is UTF-8"),
  ]);
  assert!(output.status.success(), "{}", stderr(&output));
  let text = stdout(&output);
  for present in [
    "## prompts/master.md",
    "old master",
    "slack skill",
    "## memory/entries/work/a.md",
    "- T2: choice T2 | reason: ",
    "### inside-w · session session- · 11-22T02:00",
    "the agent had just written: …See [link] for the page.",
    "user: [on: Which one?] the first one",
  ] {
    assert!(text.contains(present), "{present:?} is listed:\n{text}");
  }
  for absent in [
    "new master",
    "cron prompt",
    "gmail skill",
    "choice T1",
    "choice T3",
    "choice T4",
    "said before the window",
    "said at the window end",
    "a probe of the server switch",
  ] {
    assert!(!text.contains(absent), "{absent:?} is left out:\n{text}");
  }
}
