//! The assertions-only checks that `artifact.rs` hands this module: a page whose ids sit only in link targets and a
//! closed fold passes, and a sitrep statement without a label fails and names its sentence; the lines a delegated cold
//! read prints for each genre; and the refusal of a check without `--trigger`. Kept out of `artifact.rs`, whose
//! key-file growth is capped.

use std::sync::OnceLock;

use tempfile::TempDir;

use super::tests::test_host;
use super::*;
use crate::test_support::{plan_page, repo_checkout, repo_root};

#[test]
#[ignore = "integration"]
fn an_id_in_a_link_target_or_a_closed_fold_passes_the_assertions_only_check() {
  let home = tempfile::tempdir().unwrap();
  let chrome = crate::test_support::chrome_program(home.path(), json!([{"exit": 0}]));
  crate::headless_render::set_test_height(&chrome, "2600");
  let config = format!("headless_chrome_bin: {}\n", chrome.display());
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
fn a_delegated_cold_read_notes_two_source_checks_only_for_a_sitrep_debug_or_explain_page() {
  let cold_read_line = "cold read started: session sess run run\n";
  let noted = concat!(
    "cold read started: session sess run run\n",
    "source check: this page takes two runs of one task spec at the same time, each with --task-type verify and the default backend (skill file-server, Source Check)\n"
  );
  for genre in Genre::ALL {
    let expected = match genre {
      Genre::Sitrep | Genre::Debug | Genre::Explain => noted,
      Genre::Plan | Genre::Understanding | Genre::Waiting => cold_read_line,
    };
    assert_eq!(cold_read_started_lines(genre, "sess", "run"), expected, "{genre}");
  }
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

/// The home the check's tmpfs test composes its host over; a `LazyHost` factory is a `fn`, so the
/// test home reaches it through this static.
static CHECK_TMPFS_HOME: OnceLock<TempDir> = OnceLock::new();

fn check_tmpfs_host() -> anyhow::Result<CliHost> {
  let home = CHECK_TMPFS_HOME.get().expect("the check tmpfs test set its home");
  Ok(test_host(home.path(), &repo_root()))
}

#[test]
fn a_check_of_a_tmpfs_page_names_the_file_and_the_directory_to_write_in() {
  let home = tempfile::tempdir().unwrap();
  let home_display = home.path().display().to_string();
  CHECK_TMPFS_HOME.set(home).expect("one check tmpfs test");
  let outside = tempfile::tempdir().unwrap();
  let page = outside.path().join("page.html");
  std::fs::write(&page, "<p>page</p>").unwrap();
  let args = CheckArgs {
    file: page.display().to_string(),
    genre: Genre::Plan,
    trigger: None,
    assertions_only: true,
  };
  let lazy_host = LazyHost::new(check_tmpfs_host);

  let exit = check(&args, &lazy_host).err().expect("the tmpfs page is refused");

  assert_eq!(exit.code, 2);
  let message = exit.body["error"].as_str().unwrap();
  assert!(
    message.contains(&format!(
      "artifact {} is under a tmpfs root outside the profile home",
      page.display()
    )),
    "{message}"
  );
  assert!(
    message
      .contains("the file must be inside the session directory or elsewhere in the profile home"),
    "{message}"
  );
  assert!(message.contains(&home_display), "{message}");
}

#[test]
fn wrap_tmpfs_refusals_name_the_argument_and_the_directory_to_write_in() {
  let wrap_matches = |fragment: &str, output: &str| {
    with_infer_long_args(ArtifactCli::command())
      .try_get_matches_from([
        OsString::from("charliebot artifact"),
        OsString::from("wrap"),
        OsString::from(fragment),
        OsString::from("--genre"),
        OsString::from("plan"),
        OsString::from("--output"),
        OsString::from(output),
      ])
      .unwrap()
  };
  let home = Path::new("/home/someone/.charliebot");
  let durable_fragment = "/home/someone/.charliebot/fragment.html";
  let durable_page = "/home/someone/.charliebot/page.html";

  let fragment_only =
    refuse_wrap_tmpfs(&wrap_matches("/tmp/fragment.html", durable_page), home).unwrap_err();
  assert_eq!(fragment_only.code, 2);
  let message = fragment_only.body["error"].as_str().unwrap();
  assert!(
    message.contains("fragment /tmp/fragment.html is under a tmpfs root outside the profile home"),
    "{message}"
  );
  assert!(
    message
      .contains("the file must be inside the session directory or elsewhere in the profile home"),
    "{message}"
  );
  assert!(message.contains("write it in /home/someone/.charliebot"), "{message}");
  assert!(!message.contains("--output"), "{message}");

  let output_only =
    refuse_wrap_tmpfs(&wrap_matches(durable_fragment, "/tmp/page.html"), home).unwrap_err();
  let message = output_only.body["error"].as_str().unwrap();
  assert!(
    message.contains("--output /tmp/page.html is under a tmpfs root outside the profile home"),
    "{message}"
  );
  assert!(!message.contains("fragment"), "{message}");

  let both =
    refuse_wrap_tmpfs(&wrap_matches("/tmp/fragment.html", "/tmp/page.html"), home).unwrap_err();
  let message = both.body["error"].as_str().unwrap();
  assert!(
    message.contains(
      "fragment /tmp/fragment.html and --output /tmp/page.html are under a tmpfs root outside the \
       profile home"
    ),
    "{message}"
  );
  assert!(
    message
      .contains("the files must be inside the session directory or elsewhere in the profile home"),
    "{message}"
  );
  assert!(message.contains("write them in /home/someone/.charliebot"), "{message}");

  let allowed =
    wrap_matches("/tmp/charliebot-home/fragment.html", "/tmp/charliebot-home/page.html");
  refuse_wrap_tmpfs(&allowed, Path::new("/tmp/charliebot-home")).unwrap();
  let durable = wrap_matches(durable_fragment, durable_page);
  refuse_wrap_tmpfs(&durable, home).unwrap();
}
