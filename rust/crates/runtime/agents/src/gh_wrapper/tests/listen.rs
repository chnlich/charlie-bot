//! A call that creates a pull request starts the session's listening to it, and changes nothing the caller sees.

use super::*;

const URL: &str = "https://github.com/o/r/pull/7";

fn listen_calls(stubs: &Stubs) -> String {
  fs::read_to_string(stubs.root.path().join("charliebot.record")).unwrap_or_default()
}

#[test]
#[ignore = "integration"]
fn each_creating_call_listens_and_keeps_its_output_and_status() {
  let graphql = "query=mutation { createPullRequest(input: {}) { pullRequest { url } } }";
  let rest = format!(r#"{{"html_url":"{URL}","body":"see https://github.com/x/y/pull/1"}}"#);
  let cases: [(Vec<&str>, &str); 3] = [
    (vec!["pr", "create", "-R", "o/r", "--title", "t"], URL),
    (vec!["api", "-f", "title=t", "repos/o/r/pulls"], &rest),
    (vec!["api", "graphql", "-f", graphql], URL),
  ];
  for (args, out) in cases {
    // With and without a token command; a failing call that printed the URL still listens.
    for (token, exit) in [(true, "0"), (false, "1")] {
      let stubs = Stubs::start();
      let extra = [("GH_OUT", out), ("GH_EXIT", exit)];
      let output =
        if token { stubs.run(&args, &extra) } else { stubs.run_without_token_with(&args, &extra) };

      assert_eq!(output.status.code(), Some(exit.parse().unwrap()), "{args:?}");
      assert_eq!(stdout_of(&output), format!("{out}\n"), "{args:?}");
      assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{args:?}");
      assert_eq!(listen_calls(&stubs), format!("github listen {URL}\n"), "{args:?} {token}");
    }
  }
}

#[test]
#[ignore = "integration"]
fn a_failed_listening_adds_one_line_and_keeps_the_status() {
  let stubs = Stubs::start();
  let output =
    stubs.run(&["pr", "create", "-R", "o/r"], &[("GH_OUT", URL), ("SCREENSHOTS_EXIT", "1")]);

  assert!(output.status.success());
  assert_eq!(stdout_of(&output), format!("{URL}\n"));
  let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
  assert_eq!(stderr.lines().count(), 1, "{stderr}");
  assert!(stderr.contains(&format!("charliebot github listen {URL}")), "{stderr}");

  // A gh api creation that printed no URL says the same.
  let stubs = Stubs::start();
  let output = stubs.run(&["api", "-f", "title=t", "repos/o/r/pulls"], &[("GH_OUT", "7")]);
  assert!(output.status.success());
  assert!(String::from_utf8_lossy(&output.stderr).contains("charliebot github listen"));
}

#[test]
#[ignore = "integration"]
fn the_charliebot_repository_and_other_calls_listen_to_nothing() {
  let cases: [(Vec<&str>, &str); 4] = [
    (vec!["pr", "create"], "https://github.com/Stub-Owner/stub-repo/pull/3"),
    (vec!["pr", "view", "-R", "o/r", "7"], URL),
    (vec!["api", "repos/o/r/pulls"], URL),
    (vec!["api", "-f", "body=b", "repos/o/r/pulls/7/comments"], URL),
  ];
  for (args, out) in cases {
    let stubs = Stubs::start();
    let output = stubs.run(&args, &[("GH_OUT", out)]);

    assert!(output.status.success(), "{args:?}");
    assert_eq!(listen_calls(&stubs), "", "{args:?}");
  }
}
