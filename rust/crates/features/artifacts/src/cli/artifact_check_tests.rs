//! The assertions-only checks that `artifact.rs` hands this module: a page whose ids sit only in link targets and a
//! closed fold passes, and a sitrep statement without a label fails and names its sentence; and the refusal of a check
//! without `--trigger`. Kept out of `artifact.rs`, whose key-file growth is capped.

use super::tests::test_host;
use super::*;
use crate::test_support::{plan_page, repo_checkout, repo_root};

#[test]
#[ignore = "integration"]
fn an_id_in_a_link_target_or_a_closed_fold_passes_the_assertions_only_check() {
  let home = tempfile::tempdir().unwrap();
  let chrome = crate::test_support::chrome_program(home.path(), json!([{"exit": 0}]));
  crate::headless_render::set_test_height(&chrome, "2600");
  let mut config = format!("headless_chrome_bin: {}\n", chrome.display());
  config.push_str("user_text_checks:\n  internal_id_patterns: ['zz\\d{3}']\n");
  std::fs::write(home.path().join("config.yaml"), config).unwrap();
  let session = "5b0c5a7e-1f2d-4c3b-9a8e-7d6c5b4a3f2e";
  let goal = format!(
    concat!(
      r#"The <a href="https://example.invalid/?session={session}">Harbor review</a> session filed "#,
      r#"<a href="https://example.invalid/items/zz123">the harbor item</a>."#,
    ),
    session = session,
  );
  let artifact = home.path().join("page.html");
  let page = plan_page(&goal).replacen(
    "</p></section>",
    &format!(
      "</p><details><summary>Sources</summary><p data-nolabel>zz123, session {session}</p></details></section>"
    ),
    1,
  );
  std::fs::write(&artifact, page).unwrap();
  let args = CheckArgs {
    file: artifact.display().to_string(),
    genre: Genre::Plan,
    trigger: None,
    assertions_only: true,
  };
  let host = test_host(home.path(), &repo_root());
  let inputs = CheckInputs {
    home: home.path().to_path_buf(),
    cwd: home.path().to_path_buf(),
    session_env: None,
    repo_root: repo_checkout(),
  };

  let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs).unwrap()
  else {
    panic!("the assertions finish without a cold read");
  };

  assert_eq!(output.exit, 0, "{}", output.stdout);
}

#[test]
#[ignore = "integration"]
fn a_sitrep_statement_without_a_label_fails_the_assertions_only_check_and_names_it() {
  let home = tempfile::tempdir().unwrap();
  let chrome = crate::test_support::chrome_program(home.path(), json!([{"exit": 0}]));
  crate::headless_render::set_test_height(&chrome, "800");
  std::fs::write(
    home.path().join("config.yaml"),
    format!("headless_chrome_bin: {}\n", chrome.display()),
  )
  .unwrap();
  let template = std::fs::read_to_string(repo_root().join("prompts/sitrep_template.html")).unwrap();
  let broken =
    template.replacen("<section id=\"s2\">", "<section id=\"s2\"><p>The job ran twice.</p>", 1);
  let artifact = home.path().join("page.html");
  std::fs::write(&artifact, &broken).unwrap();
  let args = CheckArgs {
    file: artifact.display().to_string(),
    genre: Genre::Sitrep,
    trigger: None,
    assertions_only: true,
  };
  let host = test_host(home.path(), &repo_root());
  let inputs = CheckInputs {
    home: home.path().to_path_buf(),
    cwd: home.path().to_path_buf(),
    session_env: None,
    repo_root: repo_checkout(),
  };

  let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs).unwrap()
  else {
    panic!("the assertions finish without a cold read");
  };
  assert_eq!(output.exit, 1, "{}", output.stdout);
  let line = output
    .stdout
    .lines()
    .find(|line| line.starts_with("FAIL claim-labels:"))
    .expect("the CLI prints the label failure");
  assert!(line.contains("The job ran twice."), "{line}");
  assert!(line.contains("section '2 The numbers that moved'"), "{line}");

  std::fs::write(&artifact, &template).unwrap();
  let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs).unwrap()
  else {
    panic!("the assertions finish without a cold read");
  };
  assert_eq!(output.exit, 0, "{}", output.stdout);
}

#[test]
fn a_check_without_a_trigger_asks_for_it_and_offers_no_way_around_the_read() {
  let args = CheckArgs {
    file: "/synthetic/sitrep_page.html".to_string(),
    genre: Genre::Sitrep,
    trigger: None,
    assertions_only: false,
  };
  let lazy_host = LazyHost::new(|| anyhow::bail!("the host was composed"));

  let exit = check(&args, &lazy_host).err().expect("the check is a usage refusal");

  let error = exit.body["error"].as_str().unwrap();
  assert!(error.contains("--trigger") && error.contains("scheduled prompt"), "{error}");
  assert!(!error.contains("--assertions-only"), "{error}");
}
