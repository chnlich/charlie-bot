//! The tmpfs refusal of `publish.rs`: it names the artifact, the durable-path rule and the directory
//! to write in. Kept out of `publish.rs`, whose key-file growth is capped.

use std::path::PathBuf;

use super::tests::test_host;
use super::*;

#[test]
fn a_tmpfs_artifact_refusal_names_the_file_and_the_directory_to_write_in() {
  let home = tempfile::tempdir().unwrap();
  let host = test_host(home.path());
  let page = PathBuf::from("/tmp/publish-page.html");
  let args = PublishArgs { artifact: page.clone(), lane_options: Vec::new() };

  for (session, dir) in [
    (Some("pub-session"), home.path().join("sessions").join("pub-session")),
    (None, home.path().to_path_buf()),
  ] {
    let error = publish_parsed_for_session(&args, &host, session).unwrap_err();
    assert_eq!(error.code, 2);
    let message = error.body["error"].as_str().unwrap();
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
    assert!(message.contains(&format!("write it in {}", dir.display())), "{message}");
  }
}
