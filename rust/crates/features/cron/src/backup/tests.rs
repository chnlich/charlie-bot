//! The `backup:` section's rules and the exclusion list a snapshot uses.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::config::SectionValue;
use serde_yaml::Value;

use crate::backup::config::{BackupConfig, NAME, ResticAuth, ResticSettings, section};
use crate::backup::{SelectedPath, exclude_patterns};

fn parse(yaml: &str) -> BackupConfig {
  let raw: Value = serde_yaml::from_str(yaml).expect("the test YAML parses");
  let value = (section().parse)(&raw).expect("the backup section parses");
  value.downcast_ref::<BackupConfig>().expect("the section holds a BackupConfig").clone()
}

#[test]
fn a_missing_repository_or_password_file_fails_with_its_key() {
  let home = Path::new("/synthetic/home");
  assert_eq!(
    BackupConfig::default().settings(home).unwrap_err().to_string(),
    "backup.repository is not set"
  );

  for yaml in [
    "repository: dir:/repo\n",
    "repository: dir:/repo\ninsecure_no_password: false\n",
    "repository: dir:/repo\npassword_file: ' '\n",
  ] {
    assert_eq!(
      parse(yaml).settings(home).unwrap_err().to_string(),
      "backup.password_file is not set",
      "{yaml}"
    );
  }

  let no_repository =
    BackupConfig { password_file: Some("/key".to_string()), ..BackupConfig::default() };
  assert_eq!(no_repository.settings(home).unwrap_err().to_string(), "backup.repository is not set");
}

#[test]
fn settings_expand_the_home_variable_and_a_tilde() {
  let home = Path::new("/synthetic/home");
  let configured = parse(
    "\
repository: sftp:backup-host:/synthetic/repository
password_file: $CHARLIEBOT_HOME/secrets/backup-restic.key
",
  );
  assert_eq!(
    configured.settings(home).unwrap(),
    ResticSettings {
      repository: "sftp:backup-host:/synthetic/repository".to_string(),
      auth: ResticAuth::PasswordFile(PathBuf::from("/synthetic/home/secrets/backup-restic.key")),
    }
  );

  let tilde = parse("repository: dir:/repo\npassword_file: ~/keys/restic\n");
  let ResticAuth::PasswordFile(password_file) = tilde.settings(home).unwrap().auth else {
    panic!("a password file is configured");
  };
  assert!(password_file.is_absolute(), "{} is not absolute", password_file.display());
  assert!(password_file.ends_with("keys/restic"), "{} did not expand ~", password_file.display());
}

#[test]
fn an_empty_password_is_an_explicit_choice_that_excludes_a_password_file() {
  let home = Path::new("/synthetic/home");
  let empty = parse("repository: dir:/repo\ninsecure_no_password: true\n");
  assert_eq!(empty.settings(home).unwrap().auth, ResticAuth::InsecureNoPassword);

  let both = parse("repository: dir:/repo\npassword_file: /key\ninsecure_no_password: true\n");
  let error = both.settings(home).unwrap_err().to_string();
  assert!(
    error.contains("backup.password_file") && error.contains("backup.insecure_no_password"),
    "{error}"
  );
}

#[test]
fn the_section_dumps_its_configured_values() {
  let value: SectionValue = Arc::new(parse("repository: dir:/repo\npassword_file: /key\n"));
  let dumped = (section().dump)(&value).expect("the section dumps");
  assert_eq!(dumped["repository"], serde_json::json!("dir:/repo"));
  assert_eq!(dumped["password_file"], serde_json::json!("/key"));
  assert!(dumped.get("insecure_no_password").is_none());
  let value: SectionValue = Arc::new(parse("repository: dir:/repo\ninsecure_no_password: true\n"));
  let dumped = (section().dump)(&value).expect("the section dumps");
  assert_eq!(dumped["insecure_no_password"], serde_json::json!(true));
  assert_eq!(NAME, "backup");
}

#[test]
fn selected_paths_validate_and_build_literal_patterns() {
  let home = Path::new("/synthetic/home");
  let selected = |given: &str| SelectedPath::new(home, given).unwrap();

  assert_eq!(selected("config.yaml").pattern, "/config.yaml");
  assert_eq!(selected("sessions/s1").pattern, "/sessions/s1");
  assert_eq!(selected("weird[1].txt").pattern, "/weird\\[1\\].txt");
  assert_eq!(selected("star*file.txt").pattern, "/star\\*file.txt");
  assert_eq!(selected("back\\slash.txt").pattern, "/back\\\\slash.txt");
  assert_eq!(selected("a/./b").pattern, "/a/b");
  assert_eq!(selected("./a").pattern, "/a");
  assert_eq!(selected("dir/").pattern, "/dir");
  assert_eq!(selected(".").pattern, "");
  assert_eq!(selected(".").absolute, home);
  assert_eq!(selected("a/b").absolute, home.join("a/b"));

  for refused in ["", "/absolute", "../escape", "a/../b"] {
    assert!(SelectedPath::new(home, refused).is_err(), "{refused} is refused");
  }
}

#[test]
fn exclusions_name_every_path_the_snapshot_leaves_out() {
  let patterns = exclude_patterns(Path::new("/synthetic/home"));
  assert_eq!(
    patterns,
    [
      "/synthetic/home/opencode".to_string(),
      "/synthetic/home/sessions/**/.git".to_string(),
      "/synthetic/home/state/**/.git".to_string(),
      ".claude".to_string(),
      "credentials.yaml".to_string(),
      "credentials.yaml.*".to_string(),
      "/synthetic/home/credentials".to_string(),
      "__pycache__".to_string(),
      "*.pyc".to_string(),
      "/synthetic/home/sessions/*/threads".to_string(),
      "/synthetic/home/logs/release".to_string(),
      "/synthetic/home/publish".to_string(),
      "/synthetic/home/remote-runs".to_string(),
      "/synthetic/home/run/release.lock".to_string(),
      "/synthetic/home/run/release.lock.holder".to_string(),
      "/synthetic/home/usage/ledger.sqlite3".to_string(),
      "/synthetic/home/usage/ledger.sqlite3-wal".to_string(),
      "/synthetic/home/usage/ledger.sqlite3-shm".to_string(),
    ]
  );
}

/// A store that changes under a snapshot gets another snapshot, and one that never holds still is reported.
#[test]
fn a_snapshot_is_taken_again_until_the_memory_store_holds_still() {
  let run = |states: &[u8]| {
    let mut states = states.iter();
    let mut snapshots = 0;
    let still = super::memory_store::until_still(
      || Ok(*states.next().expect("a state per reading")),
      || {
        snapshots += 1;
        Ok(())
      },
    )
    .unwrap();
    (still, snapshots)
  };
  assert_eq!(run(&[1, 1]), (true, 1));
  assert_eq!(run(&[1, 2, 2]), (true, 2));
  assert_eq!(run(&[1, 2, 3, 4]), (false, 3));
}

#[test]
fn a_linked_usage_directory_leaves_external_files_untouched() {
  let home = tempfile::tempdir().unwrap();
  let outside = tempfile::tempdir().unwrap();
  std::os::unix::fs::symlink(outside.path(), home.path().join("usage")).unwrap();
  let (live, staged) = super::ledger::paths(home.path());
  std::fs::write(&staged, b"external").unwrap();

  super::ledger::adopt(Path::new("/synthetic/home"), home.path()).unwrap();
  assert!(!live.exists());
  assert!(super::ledger::stage(home.path()).is_err());
  assert_eq!(std::fs::read(staged).unwrap(), b"external");
}
