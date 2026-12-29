//! A call that creates a pull request starts the session's listening to it, and changes nothing the caller sees.

use super::*;

const URL: &str = "https://github.com/o/r/pull/7";

#[test]
#[ignore = "integration"]
fn each_creating_call_listens_and_keeps_its_output_and_status() {
  let graphql = "query=mutation { createPullRequest(input: {}) { pullRequest { url } } }";
  let rest = format!(r#"{{"html_url":"{URL}","body":"see https://github.com/x/y/pull/1"}}"#);
  let own = "https://github.com/Stub-Owner/stub-repo/pull/3";
  let create = ["pr", "create", "-R", "o/r"];
  let api_create = ["api", "-f", "title=t", "repos/o/r/pulls"];
  // Each call with what gh prints, whether it listens to URL, and whether a line says that the listening failed.
  let cases: [(&[&str], &str, bool, bool); 9] = [
    (&create, URL, true, false),
    (&api_create, &rest, true, false),
    (&["api", "graphql", "-f", graphql], URL, true, false),
    (&create, URL, true, true),
    (&api_create, "7", false, true),
    (&["pr", "create"], own, false, false),
    (&["pr", "view", "-R", "o/r", "7"], URL, false, false),
    (&["api", "repos/o/r/pulls"], URL, false, false),
    (&["api", "-f", "body=b", "repos/o/r/pulls/7/comments"], URL, false, false),
  ];
  for (args, out, listens, fails) in cases {
    // With and without a token command; a failing call that printed the URL still listens.
    for exit in ["0", "1"] {
      let stubs = Stubs::start();
      let listen_exit = if fails { "1" } else { "0" };
      let mut extra = vec![("GH_OUT", out), ("GH_EXIT", exit), ("SCREENSHOTS_EXIT", listen_exit)];
      if exit == "1" {
        extra.push((TOKEN_COMMAND_VAR, ""));
      }
      let output = stubs.run(args, &extra);

      let case = format!("{args:?} {out} {exit}");
      assert_eq!(output.status.code(), Some(exit.parse().unwrap()), "{case}");
      assert_eq!(stdout_of(&output), format!("{out}\n"), "{case}");
      let calls = fs::read_to_string(stubs.root.path().join("charliebot.record"));
      let listened = if listens { format!("github listen {URL}\n") } else { String::new() };
      assert_eq!(calls.unwrap_or_default(), listened, "{case}");
      // A failing call that printed no URL created nothing, so nothing is missing.
      let fails = fails && (listens || exit == "0");
      let stderr = String::from_utf8_lossy(&output.stderr);
      assert_eq!(stderr.lines().count(), usize::from(fails), "{case}: {stderr}");
      assert_eq!(stderr.contains("charliebot github listen"), fails, "{case}: {stderr}");
    }
  }
}
