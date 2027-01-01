//! The outbound check of a classified text write: the wrapper records the texts the call sends, asks
//! `charliebot outbound-guard` before the token command or the real gh runs, and a refusal sends nothing.

use std::io::Write;
use std::process::Stdio;

use super::*;

/// A text write scans its recorded texts against the repository the call names, and the check runs before the
/// token command and the real gh.
#[test]
#[ignore = "integration"]
fn a_text_write_scans_its_recorded_texts_before_the_token() {
  let stubs = Stubs::start();
  fs::write(stubs.root.path().join("body.md"), "the quick brown fox\n").unwrap();

  let output = stubs.run(
    &["pr", "comment", "-R", "o/r", "12", "--body-file", "body.md", "-b", "and a literal"],
    &[("TOKEN_EXIT", "0")],
  );

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let scanned = stubs.outbound_record();
  assert!(scanned.contains("outbound-guard o/r "), "{scanned}");
  assert!(scanned.contains("body file\t"), "{scanned}");
  assert!(scanned.contains("the quick brown fox"), "{scanned}");
  assert!(scanned.contains("and a literal"), "{scanned}");
  // The scan ran before the token command minted the write's token.
  assert!(stubs.token_record().contains("argv:o/r\n"), "{}", stubs.token_record());
}

/// A refusal of the outbound check exits 1 with the check's reason, and nothing reaches the token command or gh.
#[test]
#[ignore = "integration"]
fn a_refused_scan_sends_nothing() {
  let stubs = Stubs::start();
  let output = stubs.run(
    &["pr", "comment", "-R", "o/r", "12", "-b", "text"],
    &[
      ("TOKEN_EXIT", "0"),
      ("OUTBOUND_EXIT", "1"),
      ("OUTBOUND_ERR", "outbound check refused the write"),
    ],
  );

  assert_eq!(output.status.code(), Some(1));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("outbound check refused the write"), "{stderr}");
  assert!(stubs.record().is_empty(), "gh ran: {}", stubs.record());
  assert!(stubs.token_record().is_empty(), "the token command ran");
}

/// The warning and the notice of a passing scan print on stderr and the write keeps its usual exit code.
#[test]
#[ignore = "integration"]
fn a_scan_warning_passes_the_write_through() {
  let stubs = Stubs::start();
  let output = stubs.run(
    &["issue", "create", "-R", "o/r", "--title", "t", "--body", "b"],
    &[("TOKEN_EXIT", "0"), ("OUTBOUND_ERR", "outbound check: a private name was found")],
  );

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("outbound check: a private name was found"), "{stderr}");
  assert!(stubs.record().contains("argv:--title\n"), "{}", stubs.record());
}

/// The texts of the file and standard-input forms reach the scan: `-F` on a release names its notes file, and
/// `gh api --input -` hands the scan the standard input once, which gh then reads back.
#[test]
#[ignore = "integration"]
fn file_and_stdin_texts_are_scanned() {
  let stubs = Stubs::start();
  fs::write(stubs.root.path().join("notes.md"), "notes from a file\n").unwrap();

  let output =
    stubs.run(&["release", "create", "-R", "o/r", "v1", "-F", "notes.md"], &[("TOKEN_EXIT", "0")]);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let scanned = stubs.outbound_record();
  assert!(scanned.contains("notes file\t"), "{scanned}");
  assert!(scanned.contains("notes from a file"), "{scanned}");

  let stubs = Stubs::start();
  fs::write(stubs.root.path().join("body"), "field content").unwrap();
  let output = stubs.run(&["api", "repos/o/r/issues", "-F", "body=@body"], &[]);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.outbound_record().contains("field content"));

  let stubs = Stubs::start();
  let mut child = Command::new(script())
    .args(["api", "-X", "POST", "repos/o/r/issues", "--input", "-"])
    .current_dir(stubs.root.path())
    .env("PATH", format!("{}:{}:/usr/bin:/bin", stubs.bin.display(), stubs.stub_git.display()))
    .env_remove("GH_TOKEN")
    .env_remove("GITHUB_TOKEN")
    .env(TOKEN_COMMAND_VAR, stubs.bin.join("token-cmd"))
    .env("CHARLIEBOT_REPO_ROOT", &stubs.checkout)
    .env("TOKEN_EXIT", "0")
    .stdin(Stdio::piped())
    .spawn()
    .expect("the wrapper script runs");
  child
    .stdin
    .as_mut()
    .expect("stdin is piped")
    .write_all(b"{\"title\":\"from stdin\"}")
    .expect("stdin writes");
  drop(child.stdin.take());
  let output = child.wait_with_output().expect("the wrapper script ends");

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let scanned = stubs.outbound_record();
  assert!(scanned.contains("api body\t"), "{scanned}");
  assert!(scanned.contains("from stdin"), "{scanned}");
  assert!(stubs.record().contains("argv:--input\n"), "{}", stubs.record());
}

/// A write the wrapper does not classify as carrying text never reaches the check.
#[test]
#[ignore = "integration"]
fn an_unclassified_call_skips_the_check() {
  let stubs = Stubs::start();
  let output = stubs.run(&["pr", "view", "-R", "o/r", "12"], &[("TOKEN_EXIT", "0")]);

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.outbound_record().is_empty(), "{}", stubs.outbound_record());
}

#[test]
#[ignore = "integration"]
fn an_unresolved_repository_scans_as_public_without_a_token_command() {
  let stubs = Stubs::start();
  let output = stubs.run_without_token_command(&["api", "-X", "POST", "user", "-f", "name=x"]);
  assert!(output.status.success());
  assert!(stubs.outbound_record().contains("outbound-guard  "));
  assert!(stubs.token_record().is_empty());
}

/// A write whose target the checkout does not decide scans as public, so a private checkout cannot skip it.
#[test]
#[ignore = "integration"]
fn a_write_whose_target_the_checkout_does_not_decide_scans_as_public() {
  let url = "https://github.com/o/public/pull/1";
  let cases: [(&[&str], &str); 3] = [
    (&["pr", "edit", "--add-label", "ready", url, "--body", "b"], ""),
    (&["api", "graphql", "-f", "query=mutation { addComment }"], ""),
    (&["api", "repos/{owner}/{repo}/issues", "-f", "title=t"], "o/r"),
  ];
  for (args, gh_repo) in cases {
    let stubs = Stubs::start();
    let output = stubs.run(args, &[("TOKEN_EXIT", "0"), ("GH_REPO", gh_repo)]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(stubs.outbound_record().contains("outbound-guard  "), "{}", stubs.outbound_record());
  }
}

/// A boolean short flag that takes a value in another subcommand does not swallow the text flag after it.
#[test]
#[ignore = "integration"]
fn a_text_after_a_boolean_short_flag_is_scanned() {
  let cases: [&[&str]; 4] = [
    &["pr", "create", "-R", "o/r", "-f", "-b", "sample text"],
    &["pr", "create", "-R", "o/r", "-fb", "sample text"],
    &["release", "create", "-R", "o/r", "v1", "-pn", "sample text"],
    &["pr", "review", "-R", "o/r", "12", "-cb", "sample text"],
  ];
  for args in cases {
    let stubs = Stubs::start();
    let output = stubs.run(args, &[("TOKEN_EXIT", "0")]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let scanned = stubs.outbound_record();
    assert!(scanned.contains("sample text"), "{args:?}: {scanned}");
  }
}

#[test]
#[ignore = "integration"]
fn api_fields_scan_keys_and_values_when_remotes_differ() {
  let stubs = Stubs::start();
  git_in(stubs.root.path(), &["init", "-q"]);
  for remote in ["origin", "upstream"] {
    let url = format!("https://github.com/example/{remote}.git");
    git_in(stubs.root.path(), &["remote", "add", remote, &url]);
  }
  let output = stubs.run(
    &["api", "repos/{owner}/{repo}/issues", "-f", "sample_key=sample_value"],
    &[("GH_REPO", "")],
  );
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let scanned = stubs.outbound_record();
  assert!(scanned.contains("outbound-guard  "), "{scanned}");
  assert!(scanned.contains("sample_key") && scanned.contains("sample_value"));
  assert_eq!(stubs.token_record(), "argv:--write\nargv:example/origin\n");
}
