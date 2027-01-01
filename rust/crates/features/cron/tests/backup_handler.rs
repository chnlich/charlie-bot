//! The scheduled handler end to end: a failed run, one that saved a partial snapshot included, DMs the host owner the
//! reason, and a successful run sends nothing.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use charliebot_core::config::CONFIG_FILENAME;
use charliebot_core::config::source::{CONFIG_STAR_FILENAME, set_config_star_evaluator};
use charliebot_cron::backup::config::{ResticAuth, ResticSettings};
use charliebot_services::test_home;
use charliebot_services::{FeatureContext, RuntimeHooks};
use futures_util::future::BoxFuture;
use serde_json::Map;
use tokio::runtime::Runtime;

/// Every DM the synthetic owner sender carries, in order.
static DMS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_owner_dm<'a>(
  _features: &'a FeatureContext,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    DMS.lock().expect("the synthetic DM record is never poisoned").push(text.to_string());
    Ok("synthetic-ts".to_string())
  })
}

/// A feature context over `home` holding the backup package and a synthetic owner-DM sender.
fn features_over(home: &Path) -> Arc<FeatureContext> {
  let mut hooks = RuntimeHooks::new();
  hooks
    .install_package("features.backup", charliebot_cron::backup::register)
    .expect("the backup package registers");
  hooks
    .install_package("features.synthetic", |hooks| hooks.owner_dm(record_owner_dm))
    .expect("the synthetic owner DM registers");
  test_home::features_over(home, Arc::new(hooks))
}

/// The home's `config.yaml`, written with the given backup section body.
fn write_backup_config(home: &Path, body: &str) {
  fs::write(home.join(CONFIG_FILENAME), format!("backup:\n{body}\n")).unwrap();
}

#[test]
#[ignore = "integration"]
fn the_handler_dms_the_owner_only_when_it_fails() {
  set_config_star_evaluator(charliebot_config_star::evaluate);
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  fs::create_dir(&home).unwrap();

  // A run without backup.repository fails with its reason before restic is called, and DMs that reason.
  write_backup_config(&home, "  password_file: $CHARLIEBOT_HOME/secrets/backup-restic.key");
  let features = features_over(&home);
  let handler =
    features.hooks.scheduled_handler_named("backup").expect("the backup handler registers");
  let error = Runtime::new()
    .unwrap()
    .block_on(handler(Arc::clone(&features), Map::new()))
    .expect_err("the handler needs backup.repository");
  assert!(error.to_string().contains("backup.repository is not set"), "{error:#}");
  let dms = DMS.lock().expect("the synthetic DM record is never poisoned").clone();
  assert_eq!(dms.len(), 1, "a failed run sends exactly one DM");
  assert!(dms[0].contains("backup.repository is not set"), "{}", dms[0]);

  // A successful run against a local repository sends nothing.
  DMS.lock().expect("the synthetic DM record is never poisoned").clear();
  let key = root.path().join("key");
  fs::write(&key, "synthetic-backup-password\n").unwrap();
  let settings = ResticSettings {
    repository: root.path().join("repo").display().to_string(),
    auth: ResticAuth::PasswordFile(key.clone()),
  };
  let mut init = Command::new(charliebot_cron::backup::restic_program().unwrap());
  init.arg("--repo").arg(&settings.repository).arg("--password-file").arg(&key).arg("init");
  assert!(init.status().unwrap().success(), "the local repository initializes");
  write_backup_config(
    &home,
    &format!("  repository: {}\n  password_file: {}", settings.repository, key.display()),
  );
  let features = features_over(&home);
  let result = Runtime::new().unwrap().block_on(handler(Arc::clone(&features), Map::new()));
  assert!(!result.unwrap().contains(&settings.repository));
  assert!(
    DMS.lock().expect("the synthetic DM record is never poisoned").is_empty(),
    "a successful run sends no DM"
  );

  // The snapshot holds config.star as it holds config.yaml.
  fs::write(
    home.join(CONFIG_STAR_FILENAME),
    format!(
      "{{\"backup\": {{\"repository\": \"{}\", \"password_file\": \"{}\"}}}}\n",
      settings.repository,
      key.display()
    ),
  )
  .unwrap();
  let star_features = features_over(&home);
  Runtime::new()
    .unwrap()
    .block_on(handler(Arc::clone(&star_features), Map::new()))
    .expect("the config.star run succeeds");
  let mut list = Command::new(charliebot_cron::backup::restic_program().unwrap());
  list.arg("--repo").arg(&settings.repository).arg("--password-file").arg(&key);
  let listing = list.args(["ls", "latest"]).output().unwrap();
  let listing = String::from_utf8_lossy(&listing.stdout);
  for name in [CONFIG_FILENAME, CONFIG_STAR_FILENAME] {
    assert!(listing.lines().any(|line| line.ends_with(&format!("/{name}"))), "{listing}");
  }
  fs::remove_file(home.join(CONFIG_STAR_FILENAME)).unwrap();

  // So does a run against an empty-password repository.
  let open_repository = root.path().join("open-repo").display().to_string();
  let mut init = Command::new(charliebot_cron::backup::restic_program().unwrap());
  init.arg("--repo").arg(&open_repository).args(["--insecure-no-password", "init"]);
  assert!(init.status().unwrap().success(), "the empty-password repository initializes");
  write_backup_config(
    &home,
    &format!("  repository: {open_repository}\n  insecure_no_password: true"),
  );
  let open_features = features_over(&home);
  Runtime::new()
    .unwrap()
    .block_on(handler(Arc::clone(&open_features), Map::new()))
    .expect("the empty-password run succeeds");
  assert!(
    DMS.lock().expect("the synthetic DM record is never poisoned").is_empty(),
    "a successful run sends no DM"
  );

  // A ledger file that is no database fails its copy, and restic cannot list a mode 000 directory: the snapshot is
  // saved with both parts missing.
  let locked = home.join("locked-dir");
  fs::create_dir(&locked).unwrap();
  fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
  assert!(fs::read_dir(&locked).is_err(), "run this test as a user that mode 000 stops, not root");
  fs::create_dir_all(home.join("usage")).unwrap();
  fs::write(home.join("usage").join("ledger.sqlite3"), b"not a sqlite ledger").unwrap();
  let error = Runtime::new()
    .unwrap()
    .block_on(handler(Arc::clone(&features), Map::new()))
    .expect_err("a run with a part missing fails");
  // Restored before any assert can panic, so the temporary directory can be removed.
  fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
  assert!(error.to_string().starts_with("the snapshot was saved"), "{error:#}");
  let dms = DMS.lock().expect("the synthetic DM record is never poisoned").clone();
  assert_eq!(dms.len(), 1, "{dms:?}");
  assert!(
    dms[0].contains("the snapshot was saved")
      && dms[0].contains("usage ledger")
      && dms[0].contains("locked-dir"),
    "{}",
    dms[0]
  );
  assert!(!dms[0].contains(&settings.repository), "{}", dms[0]);
}
