//! The pre-push hook's screenshot stage: a push to main that alters a web page or a protected file reaches main only
//! with the landing record that `charliebot land` names in CHARLIEBOT_SCREENSHOTS_LANDING, and the record's screenshots
//! pass. A push of another branch, and a push that alters no page, pass without a record.

use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use charliebot_tasks::web_screenshots::window_sizes;

use super::*;

/// The stub `charliebot`: the classifier reads SHOT_CLASS (`web`, `protected`, or `none`), and the landing check exits
/// with SHOT_LANDING_EXIT. Each call is logged to SHOT_LOG.
const SHOT_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$SHOT_LOG"
case "$*" in
  *--landing*) exit "${SHOT_LANDING_EXIT:-0}" ;;
esac
case "${SHOT_CLASS:-none}" in
  web) printf 'web page change: 1 path(s)\n'; exit 1 ;;
  protected) printf 'protected path: 1 path(s)\ndev/improve/web-evidence.sh\n'; exit 3 ;;
  *) exit 0 ;;
esac
"#;

/// The environment of one case: the stub `charliebot` first on PATH, and its classification and landing exit.
fn shot_env(sandbox: &Sandbox, class: &str, landing_exit: u8) -> (Env, PathBuf) {
  let home = pattern_home(sandbox);
  let gh_log = sandbox.root().join("gh-calls.log");
  let mut env = post_env(sandbox, &home, &gh_log);
  let tools = sandbox.dir("shot-tools");
  harness::write_executable(&tools.join("charliebot"), SHOT_STUB);
  let shot_log = sandbox.root().join("shot-calls.log");
  let inherited = env.get("PATH").cloned().expect("PATH is set");
  env.insert("PATH".to_string(), format!("{}:{inherited}", tools.display()));
  env.insert("SHOT_LOG".to_string(), shot_log.display().to_string());
  env.insert("SHOT_CLASS".to_string(), class.to_string());
  env.insert("SHOT_LANDING_EXIT".to_string(), landing_exit.to_string());
  (env, shot_log)
}

/// One push of the clone's HEAD to `remote_ref`, with the landing record in CHARLIEBOT_SCREENSHOTS_LANDING when given.
fn push_head(env: &Env, clone: &Path, remote_ref: &str, landing: Option<&str>) -> Run {
  let mut command = harness::command("git", env);
  command.args(["push", "-q", "origin", &format!("HEAD:{remote_ref}")]);
  if let Some(record) = landing {
    command.env("CHARLIEBOT_SCREENSHOTS_LANDING", record);
  }
  run_in(&mut command, clone)
}

#[test]
#[ignore = "integration"]
fn a_push_to_main_that_alters_a_page_needs_the_landing_record() {
  // (classification, landing record, the landing check's exit, whether the push reaches main)
  let cases: [(&str, Option<&str>, u8, bool); 5] = [
    ("web", None, 0, false),
    ("web", Some("/landing.json"), 0, true),
    ("web", Some("/landing.json"), 1, false),
    ("protected", None, 0, false),
    ("none", None, 0, true),
  ];
  for (class, landing, landing_exit, pushed) in cases {
    let sandbox = Sandbox::new();
    let (env, shot_log) = shot_env(&sandbox, class, landing_exit);
    let clone = hook_clone(push_repo(&sandbox, &env), &env);
    let head = git(&env, &clone, &["rev-parse", "HEAD"]);

    let run = push_head(&env, &clone, "refs/heads/main", landing);
    let case = format!("class {class}, landing {landing:?}, exit {landing_exit}");
    assert_eq!(run.code == 0, pushed, "{case}: {}", run.describe());
    assert_eq!(
      ls_remote(&env, &clone).contains(&format!("{head}\trefs/heads/main")),
      pushed,
      "{case}"
    );
    if !pushed && class != "none" && landing.is_none() {
      assert!(
        run.stderr.contains("charliebot land"),
        "{case}: the refusal names the route: {}",
        run.describe()
      );
    }
    let calls = std::fs::read_to_string(&shot_log).unwrap_or_default();
    if let Some(record) = landing {
      assert!(
        calls.contains(&format!("--landing {record}")),
        "{case}: the record is not checked: {calls}"
      );
    }
  }
}

#[test]
#[ignore = "integration"]
fn a_push_to_another_branch_is_not_screenshot_checked() {
  let sandbox = Sandbox::new();
  let (env, shot_log) = shot_env(&sandbox, "web", 1);
  let clone = hook_clone(push_repo(&sandbox, &env), &env);

  let run = push_head(&env, &clone, "refs/heads/improve/perf/topic-slug", None);
  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = std::fs::read_to_string(&shot_log).unwrap_or_default();
  assert!(calls.is_empty(), "a task branch push ran the screenshot check: {calls}");
}

/// The screenshot inputs of one web page change: an evidence directory with the demo and one screenshot of each window
/// size, and a PR body that names the demo, a View line, those screenshots and each of `extra`. Returns the body's path
/// and the evidence directory.
fn landing_inputs(sandbox: &Sandbox, extra: &[&str]) -> (PathBuf, PathBuf) {
  let evidence = sandbox.dir("evidence");
  write_png(&evidence.join("demo.png"), 10, 10);
  let mut names = Vec::new();
  for (index, size) in window_sizes().iter().enumerate() {
    let name = format!("shot-{index}-0.png");
    write_png(&evidence.join(&name), size.width, size.height);
    names.push(name);
  }
  names.extend(extra.iter().map(|name| name.to_string()));
  let listed: String = names.iter().map(|name| format!("- {name}\n")).collect();
  (body_file(sandbox, "pr-body.md", &format!("Demo: demo.png\nView: /status\n{listed}")), evidence)
}

/// A landing record for a push to main, whose `screenshot_check` is the JSON object `check`.
fn landing_record(sandbox: &Sandbox, check: &str) -> String {
  let record = sandbox.root().join("landing.json");
  let text = format!(
    r#"{{"state":"landed","repo":"charlie-bot","base":"origin/main","sha":"synthetic","checks":[],"rebase_retries":0,"screenshot_check":{check}}}"#
  );
  std::fs::write(&record, text).unwrap();
  record.display().to_string()
}

/// The real `charliebot` judges the record the hook names: a record whose evidence directory lacks a screenshot that its
/// body names refuses the push to main, and the refusal names that screenshot.
#[test]
#[ignore = "integration"]
fn a_record_that_misses_a_named_screenshot_refuses_the_push_to_main() {
  let sandbox = Sandbox::new();
  let home = pattern_home(&sandbox);
  let gh_log = sandbox.root().join("gh-calls.log");
  let env = post_env(&sandbox, &home, &gh_log);
  let clone = hook_clone(push_repo_changing(&sandbox, &env, "web/static/app.js", "change\n"), &env);
  let head = git(&env, &clone, &["rev-parse", "HEAD"]);
  let (body, evidence) = landing_inputs(&sandbox, &["shot-0-1.png"]);
  let check = format!(
    r#"{{"body":"{}","evidence_dir":"{}","review_record":"{}","logging_only_confirmed":false}}"#,
    body.display(),
    evidence.display(),
    sandbox.root().join("agent.raw.ndjson").display()
  );
  let record = landing_record(&sandbox, &check);

  let run = push_head(&env, &clone, "refs/heads/main", Some(&record));
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains("shot-0-1.png"),
    "the refusal names the missing screenshot: {}",
    run.describe()
  );
  assert!(
    !ls_remote(&env, &clone).contains(&format!("{head}\trefs/heads/main")),
    "the push reached main"
  );
}

/// A record that confirms a logging-only change passes the real landing reading, and the same confirmation does not
/// pass a change that adds display code.
#[test]
#[ignore = "integration"]
fn a_confirmed_logging_only_push_to_main_passes_and_display_code_under_the_confirmation_does_not() {
  // (the line the topic commit adds to the page, whether the push reaches main)
  let cases: [(&str, bool); 2] = [("console.log(\"ready\");\n", true), ("<p>ready</p>\n", false)];
  for (line, pushed) in cases {
    let sandbox = Sandbox::new();
    let home = pattern_home(&sandbox);
    let gh_log = sandbox.root().join("gh-calls.log");
    let env = post_env(&sandbox, &home, &gh_log);
    let clone = hook_clone(push_repo_changing(&sandbox, &env, "web/static/app.js", line), &env);
    let head = git(&env, &clone, &["rev-parse", "HEAD"]);
    let record = landing_record(
      &sandbox,
      r#"{"body":null,"evidence_dir":null,"review_record":null,"logging_only_confirmed":true}"#,
    );

    let run = push_head(&env, &clone, "refs/heads/main", Some(&record));
    let case = format!("the line {line:?}");
    assert_eq!(run.code == 0, pushed, "{case}: {}", run.describe());
    assert_eq!(
      ls_remote(&env, &clone).contains(&format!("{head}\trefs/heads/main")),
      pushed,
      "{case}"
    );
  }
}
