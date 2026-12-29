//! A review verdict in the wrapper: no call sends one, with or without a token command, and the other review calls keep
//! their route.

use std::io::Write;
use std::process::Stdio;

use super::*;

const REVIEWS: &str = "repos/o/r/pulls/12/reviews";

fn assert_refused(stubs: &Stubs, args: &[&str], output: &std::process::Output) {
  let error = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(1), "{args:?}: {error}");
  assert!(error.contains("charliebot github draft"), "{args:?}: {error}");
  assert_eq!(stubs.record(), "", "{args:?} reached gh");
  assert_eq!(stubs.token_record(), "", "{args:?} asked for a token");
}

#[test]
#[ignore = "integration"]
fn a_verdict_reaches_no_gh_with_or_without_a_token_command() {
  let cases: Vec<Vec<&str>> = vec![
    // The two recorded calls, with neutral repository names.
    vec![
      "api",
      "-X",
      "POST",
      "repos/o/first/pulls/426/reviews",
      "-f",
      "commit_id=99758a2ef7bde030f11743679b8269edcc4a06fc",
      "-f",
      "event=APPROVE",
    ],
    vec![
      "api",
      "-X",
      "POST",
      "repos/o/second/pulls/11132/reviews",
      "-f",
      "event=APPROVE",
      "-f",
      "commit_id=f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c",
    ],
    vec!["pr", "review", "12", "--approve"],
    vec!["pr", "review", "-R", "o/r", "12", "-a", "-b", "fine"],
    vec!["pr", "review", "12", "-ab", "fine"],
    vec!["pr", "review", "12", "-rb", "wrong"],
    vec!["pr", "review", "--request-changes", "--body-file", "f", "12"],
    vec!["api", REVIEWS, "-F", "event=REQUEST_CHANGES", "-f", "body=wrong"],
    vec!["api", REVIEWS, "-fevent=APPROVE"],
    vec!["api", REVIEWS, "--field=event=APPROVE"],
    vec!["api", "repos/{owner}/{repo}/pulls/12/reviews", "--raw-field", "event=APPROVE"],
    vec![
      "api",
      "https://api.github.com/repos/o/r/pulls/12/reviews/7/events",
      "-f",
      "event=APPROVE",
    ],
    vec!["api", "-X", "POST", "repos/o/r/pulls/12/reviews?event=APPROVE"],
  ];
  for args in &cases {
    let stubs = Stubs::start();
    assert_refused(&stubs, args, &stubs.run(args, &[]));
    assert_refused(&stubs, args, &stubs.run_without_token_command(args));
  }
}

#[test]
#[ignore = "integration"]
fn other_review_calls_keep_their_route() {
  let writes: Vec<Vec<&str>> = vec![
    vec!["api", REVIEWS, "-f", "event=COMMENT", "-f", "body=event=APPROVE"],
    vec!["api", REVIEWS, "-f", "body=a pending review"],
    vec!["api", "-X", "PUT", "repos/o/r/pulls/12/reviews/7/dismissals", "-f", "event=DISMISS"],
    vec!["pr", "review", "-R", "o/r", "12", "-c", "-b", "-a"],
  ];
  for args in &writes {
    let stubs = Stubs::start();
    let output = stubs.run(args, &[]);
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    assert!(stubs.record().contains("token:stub-app-token\n"), "{args:?}: {}", stubs.record());
  }

  let stubs = Stubs::start();
  let read = stubs.run(&["api", "-X", "GET", REVIEWS, "-f", "event=APPROVE"], &[]);
  assert!(read.status.success(), "{}", String::from_utf8_lossy(&read.stderr));
  assert!(stubs.record().contains("token:\n"), "{}", stubs.record());
}

/// The event inside a JSON body decides from a file and from standard input, and a comment review's standard input
/// reaches gh whole.
#[test]
#[ignore = "integration"]
fn the_event_of_a_json_body_decides() {
  let verdict = "{\n  \"event\" :\n    \"APPROVE\"}";
  let comment = r#"{"event": "COMMENT", "body": "I would not write \"event\": \"APPROVE\" here"}"#;
  let escaped = r#"{"event":"\u0041PPROVE"}"#;
  for (json, refused) in [(verdict, true), (escaped, true), (comment, false)] {
    let stubs = Stubs::start();
    write_executable(
      &stubs.bin.join("gh"),
      format!("#!/bin/sh\nprintf 'ran\\n' > '{}'\ncat\n", stubs.record.display()),
    );
    let file = stubs.root.path().join("review.json");
    fs::write(&file, json).unwrap();
    let from_file = ["api", REVIEWS, "--input", file.to_str().unwrap()];
    let output = stubs.run_without_token_command(&from_file);
    assert_eq!(output.status.success(), !refused, "{json}");
    assert_eq!(stubs.record().is_empty(), refused, "{json}");

    let _ = fs::remove_file(&stubs.record);
    let mut child = Command::new(script())
      .args(["api", REVIEWS, "--input=/dev/fd/0"])
      .current_dir(stubs.root.path())
      .env("PATH", format!("{}:/usr/bin:/bin", stubs.bin.display()))
      .env_remove(TOKEN_COMMAND_VAR)
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
      .unwrap();
    child.stdin.take().unwrap().write_all(json.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    if refused {
      assert_refused(&stubs, &from_file, &output);
    } else {
      assert_eq!(stdout_of(&output), json);
    }
  }

  let stubs = Stubs::start();
  let unread = ["api", REVIEWS, "--input", "/no/such/review.json"];
  let output = stubs.run(&unread, &[]);
  assert_eq!(output.status.code(), Some(1));
  assert_eq!(stubs.record(), "");
}
