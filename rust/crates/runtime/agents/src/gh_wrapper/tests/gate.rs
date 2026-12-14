//! The merge gate of the gh wrapper, judged on real git fixtures: the classifier verdict, the status read, and the
//! CharlieBot identity check against the pull request's own repository.

use super::*;

/// A squash merge of PR 12 in `stub-owner/stub-repo`, with the stub classifier exiting `exit` on `changed` and the
/// head's `charliebot/screenshots` status reading `state`.
fn gated_merge(stubs: &Stubs, state: &str, exit: &str, changed: &str) -> std::process::Output {
  fs::write(stubs.root.path().join("changed.txt"), changed).unwrap();
  let output = classifier_output(exit, changed);
  stubs.run(
    &["pr", "merge", "-R", "stub-owner/stub-repo", "12", "--squash"],
    &[
      ("TOKEN_EXIT", "0"),
      ("SCREENSHOTS_EXIT", exit),
      ("SCREENSHOTS_OUT", output),
      ("STATUS_STATE", state),
    ],
  )
}

/// The classifier's stdout as the CLI prints it: exit 1 on a non-empty list names the web page change.
fn classifier_output(exit: &str, changed: &str) -> &'static str {
  if exit == "1" && !changed.is_empty() { "web page change: 1 path(s)" } else { "" }
}

fn charliebot_record(stubs: &Stubs) -> String {
  fs::read_to_string(stubs.root.path().join("charliebot.record")).unwrap_or_default()
}

/// A refusal exits 1 with `reason` and both routes named, and nothing reaches GitHub or the token command.
fn assert_refused(output: &std::process::Output, stubs: &Stubs, reason: &str) {
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(1), "{stderr}");
  assert!(stderr.contains("refusing"), "{stderr}");
  assert!(stderr.contains(reason), "{stderr}");
  assert!(stderr.contains("charliebot land"), "{stderr}");
  assert!(stderr.contains("github-post.sh pr-merge"), "{stderr}");
  assert!(stubs.record().is_empty(), "the call reached gh: {}", stubs.record());
  assert!(stubs.token_record().is_empty(), "the token command ran");
}

/// The screenshots gate of `gh pr merge` (the wrapper's classification and status read).
#[test]
#[ignore = "integration"]
fn a_merge_of_a_non_web_change_passes_the_screenshots_gate() {
  let stubs = Stubs::start();
  let output = gated_merge(&stubs, "", "0", "README.md\n");

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.record().contains("argv:merge\n"), "{}", stubs.record());
  assert!(
    charliebot_record(&stubs).contains("screenshots check --base base-sha --head head-sha\n"),
    "{}",
    charliebot_record(&stubs)
  );
}

#[test]
#[ignore = "integration"]
fn a_merge_of_a_web_change_needs_a_success_status_on_its_head() {
  for state in ["", "pending", "failure"] {
    let stubs = Stubs::start();
    let output = gated_merge(&stubs, state, "1", "web/index.html\n");
    assert_refused(&output, &stubs, "no success status charliebot/screenshots on head head-sha");
  }

  let stubs = Stubs::start();
  let output = gated_merge(&stubs, "success", "1", "web/index.html\n");
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.record().contains("argv:merge\n"), "{}", stubs.record());
}

/// A protected path is refused with or without a success status, and the status read does not rescue it.
#[test]
#[ignore = "integration"]
fn a_merge_of_a_protected_change_is_refused_even_with_a_status() {
  for state in ["", "success"] {
    let stubs = Stubs::start();
    let output = gated_merge(&stubs, state, "3", "dev/improve/web-evidence.sh\n");
    assert_refused(&output, &stubs, "the PR changes a protected file");
  }
}

#[test]
#[ignore = "integration"]
fn a_classifier_that_does_not_run_refuses_the_merge() {
  let stubs = Stubs::start();
  let output = gated_merge(&stubs, "success", "2", "README.md\n");
  assert_refused(&output, &stubs, "did not run (exit 2)");

  // An empty change list exits 1 without the web page line, which is no web page change: it is refused, status or not.
  let stubs = Stubs::start();
  let output = gated_merge(&stubs, "success", "1", "");
  assert_refused(&output, &stubs, "did not run (exit 1)");
}

#[test]
#[ignore = "integration"]
fn a_merge_whose_changed_paths_cannot_be_listed_is_refused() {
  let stubs = Stubs::start();
  fs::remove_file(stubs.root.path().join("changed.txt")).unwrap();
  let output = stubs.run(
    &["pr", "merge", "-R", "stub-owner/stub-repo", "12", "--squash"],
    &[("TOKEN_EXIT", "0"), ("SCREENSHOTS_EXIT", "0")],
  );
  assert_refused(&output, &stubs, "its changed paths cannot be listed");
}

/// The status is read from the repository of the pull request the call names, not from the current directory's. The
/// stub answers the status only for `stub-owner/stub-repo`; a read of the current directory's repository would fall
/// through to the record and fail the merge.
#[test]
#[ignore = "integration"]
fn the_status_is_read_from_the_pull_requests_repository() {
  let stubs = Stubs::start();
  fs::write(stubs.root.path().join("changed.txt"), "web/index.html\n").unwrap();
  let output = stubs.run(
    &["pr", "merge", "-R", "stub-owner/stub-repo", "12", "--squash"],
    &[
      ("TOKEN_EXIT", "0"),
      ("SCREENSHOTS_EXIT", "1"),
      ("SCREENSHOTS_OUT", "web page change: 1 path(s)"),
      ("STATUS_STATE", "success"),
      ("CWD_REPO", "cwd-owner/cwd-repo"),
    ],
  );

  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(output.status.success(), "{stderr}");
  assert!(stubs.record().contains("argv:merge\n"), "{}", stubs.record());
  assert!(
    !stubs.record().contains("cwd-owner"),
    "the status was read from the current directory: {}",
    stubs.record()
  );
}

fn commit_in(dir: &Path, message: &str) {
  git_in(
    dir,
    &[
      "-c",
      "user.name=stub",
      "-c",
      "user.email=stub@example.invalid",
      "-c",
      "commit.gpgsign=false",
      "commit",
      "-q",
      "-m",
      message,
    ],
  );
}

/// A merge of a pull request in another repository passes the gate untouched, on real git fixtures: the gate reads the
/// CharlieBot checkout's origin and the pull request's URL, runs no classifier and no diff, reads no status, and the
/// merge reaches gh. The fixture's head adds a web page, so a gate that ran the diff would have classified it.
#[test]
#[ignore = "integration"]
fn a_merge_of_another_repositorys_pull_request_passes_untouched() {
  let stubs = Stubs::start();
  let fixture = stubs.root.path().join("fixture");
  fs::create_dir(&fixture).unwrap();
  git_in(&fixture, &["init", "-q"]);
  fs::write(fixture.join("README.md"), "readme\n").unwrap();
  git_in(&fixture, &["add", "README.md"]);
  commit_in(&fixture, "base");
  let base = git_in(&fixture, &["rev-parse", "HEAD"]).trim().to_string();
  fs::create_dir(fixture.join("web")).unwrap();
  fs::write(fixture.join("web/index.html"), "<p>web</p>\n").unwrap();
  git_in(&fixture, &["add", "web/index.html"]);
  commit_in(&fixture, "head");
  let head = git_in(&fixture, &["rev-parse", "HEAD"]).trim().to_string();

  // The real git stays on PATH; the stub git directory does not.
  let output = Command::new(script())
    .args(["pr", "merge", "-R", "other/repo", "12", "--squash"])
    .current_dir(&fixture)
    .env(
      "PATH",
      format!("{}:{}:/usr/bin:/bin", stubs.bin.display(), real_git().parent().unwrap().display()),
    )
    .env_remove("GH_TOKEN")
    .env_remove("GITHUB_TOKEN")
    .env(TOKEN_COMMAND_VAR, stubs.bin.join("token-cmd"))
    .env("CHARLIEBOT_REPO_ROOT", &stubs.checkout)
    .env("PR_URL", "https://github.com/other/repo/pull/12")
    .env("BASE_SHA", &base)
    .env("HEAD_SHA", &head)
    .output()
    .expect("the wrapper script runs");

  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(output.status.success(), "{stderr}");
  assert!(stubs.record().contains("argv:merge\n"), "{}", stubs.record());
  assert!(
    charliebot_record(&stubs).is_empty(),
    "the classifier ran: {}",
    charliebot_record(&stubs)
  );
}

/// A gate that cannot read the CharlieBot repository or the pull request's repository refuses the merge before any
/// classification, and the error names the identity it could not read.
#[test]
#[ignore = "integration"]
fn a_merge_whose_gate_cannot_read_an_identity_is_refused_by_name() {
  let cases: [(&[(&str, &str)], &str); 3] = [
    (&[("CHARLIEBOT_REPO_ROOT", "")], "CHARLIEBOT_REPO_ROOT"),
    (&[("CHARLIEBOT_REPO_ROOT", "/synthetic/no-checkout")], "the CharlieBot repository"),
    (&[("PR_URL", "")], "the pull request's repository"),
  ];
  for (extra, identity) in cases {
    let stubs = Stubs::start();
    let mut environment = vec![("TOKEN_EXIT", "0")];
    environment.extend_from_slice(extra);
    let output =
      stubs.run(&["pr", "merge", "-R", "stub-owner/stub-repo", "12", "--squash"], &environment);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cannot read"), "{stderr}");
    assert!(stderr.contains(identity), "{stderr}");
    assert!(stubs.record().is_empty(), "the call reached gh: {}", stubs.record());
    assert!(charliebot_record(&stubs).is_empty(), "the classifier ran");
  }
}

/// The gh API writes that merge a pull request of the CharlieBot repository or set a commit status are refused. A merge of
/// another repository passes untouched, and so do the reads.
#[test]
#[ignore = "integration"]
fn rest_merges_and_commit_statuses_are_refused_for_agents() {
  let cases: Vec<Vec<&str>> = vec![
    vec!["api", "-X", "POST", "repos/stub-owner/stub-repo/pulls/12/merge"],
    vec![
      "api",
      "-X",
      "PUT",
      "repos/stub-owner/stub-repo/pulls/12/merge",
      "-f",
      "merge_method=squash",
    ],
    vec!["api", "repos/stub-owner/stub-repo/pulls/12/merge", "-f", "merge_method=squash"],
    vec![
      "api",
      "--method=POST",
      "https://api.github.com/repos/stub-owner/stub-repo/pulls/12/merge",
    ],
    vec!["api", "-X", "POST", "repos/{owner}/{repo}/pulls/12/merge"],
    vec!["api", "-X", "POST", "repos/o/r/statuses/abc123"],
    vec!["api", "-X", "POST", "repos/{owner}/{repo}/statuses/abc123"],
  ];
  for args in &cases {
    let stubs = Stubs::start();
    let output = stubs.run(args, &[("TOKEN_EXIT", "0")]);
    assert_refused(&output, &stubs, "this REST");
  }

  let stubs = Stubs::start();
  let output =
    stubs.run(&["api", "-X", "POST", "repos/o/r/pulls/12/merge"], &[("TOKEN_EXIT", "0")]);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.record().contains("argv:repos/o/r/pulls/12/merge\n"), "{}", stubs.record());

  for args in
    [vec!["api", "repos/o/r/pulls/12/merge"], vec!["api", "repos/o/r/commits/abc123/statuses"]]
  {
    let stubs = Stubs::start();
    let output = stubs.run(&args, &[]);
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    assert!(
      stubs.record().contains(&format!("argv:{}\n", args[1])),
      "{args:?}: {}",
      stubs.record()
    );
  }
}

/// The GraphQL merge and commit-status mutations are refused, inline or from a file.
#[test]
#[ignore = "integration"]
fn graphql_merges_and_commit_statuses_are_refused_for_agents() {
  let mutations = [
    "mutation { mergePullRequest(input: {pullRequestId: \"x\"}) { clientMutationId } }",
    "mutation { createCommitStatus(input: {}) { clientMutationId } }",
  ];
  for mutation in mutations {
    let stubs = Stubs::start();
    let output =
      stubs.run(&["api", "graphql", "-f", &format!("query={mutation}")], &[("TOKEN_EXIT", "0")]);
    assert_refused(&output, &stubs, "this GraphQL merge or commit status write");

    let stubs = Stubs::start();
    fs::write(stubs.root.path().join("write.graphql"), mutation).unwrap();
    let output =
      stubs.run(&["api", "graphql", "-F", "query=@write.graphql"], &[("TOKEN_EXIT", "0")]);
    assert_refused(&output, &stubs, "this GraphQL merge or commit status write");
  }
}

/// Without the App token command, every call passes unchanged: no gate, no refusal.
#[test]
#[ignore = "integration"]
fn without_the_token_command_the_gate_and_the_refusals_are_off() {
  let stubs = Stubs::start();
  fs::write(stubs.root.path().join("changed.txt"), "dev/improve/web-evidence.sh\n").unwrap();
  let output = stubs.run_without_token_command(&[
    "pr",
    "merge",
    "-R",
    "stub-owner/stub-repo",
    "12",
    "--squash",
  ]);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.record().contains("argv:merge\n"), "{}", stubs.record());
  assert!(charliebot_record(&stubs).is_empty(), "the classifier ran");

  let stubs = Stubs::start();
  let output = stubs.run_without_token_command(&["api", "-X", "POST", "repos/o/r/statuses/abc123"]);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.record().contains("argv:repos/o/r/statuses/abc123\n"), "{}", stubs.record());
}
