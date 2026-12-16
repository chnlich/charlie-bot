//! The assertions-only check of a page whose ids sit only in link targets and a closed fold: the body text shows no id,
//! so the check passes. Kept out of `artifact.rs`, whose key-file growth is capped.

use super::tests::{no_judge, test_host};
use super::*;
use crate::test_support::{plan_page, repo_root};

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
      r#"<details><summary>Sources</summary><p>zz123, session {session}</p></details>"#,
    ),
    session = session,
  );
  let artifact = home.path().join("page.html");
  std::fs::write(&artifact, plan_page(&goal)).unwrap();
  let args = CheckArgs {
    file: artifact.display().to_string(),
    genre: artifact_check::Genre::Plan,
    trigger: None,
    assertions_only: true,
  };
  let host = test_host(home.path(), &repo_root());
  let inputs = CheckInputs {
    home: home.path().to_path_buf(),
    cwd: home.path().to_path_buf(),
    session_env: None,
    repo_root: repo_root(),
  };

  let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut no_judge).unwrap() else {
    panic!("the assertions finish without a cold read");
  };

  assert_eq!(output.exit, 0, "{}", output.stdout);
}
