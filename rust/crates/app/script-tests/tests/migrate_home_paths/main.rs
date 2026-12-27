//! Runs the home path migration script against a synthetic profile, with `ps`, `charliebot` and `systemctl` supplied by
//! the shell harness. The migration decisions therefore use the fixture process table and never inspect host work.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};

const GROUPS: [&str; 5] = ["releases", "logs", "lock", "publish", "remote-runs"];
const RELEASE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const EXCLUSIONS: [&str; 4] = ["logs/release/", "run/", "publish/", "remote-runs/"];
const CONFIG_BEFORE: &str = "publish:\n  dir: ~/charliebot-publish\n  public_base_url: https://example.test/charliebot_pub\n\
disk_sweep:\n  protected:\n    - ~/charliebot-releases\n  release_logs:\n    roots:\n      - ~/charliebot-release-logs\n    releases_dir: ~/charliebot-releases\n";

struct Fixture {
  sandbox: Sandbox,
  home: PathBuf,
  profile: PathBuf,
}

impl Fixture {
  fn new() -> Self {
    let sandbox = Sandbox::new();
    let home = sandbox.dir("home");
    let profile = home.join(".charliebot");
    fs::create_dir_all(profile.join("sessions")).unwrap();
    git(&profile, &["init", "-q"]);

    let releases = home.join("charliebot-releases");
    fs::create_dir_all(releases.join(RELEASE_SHA)).unwrap();
    fs::write(releases.join(RELEASE_SHA).join("charliebot"), b"binary").unwrap();
    symlink(RELEASE_SHA, releases.join("current")).unwrap();
    let logs = home.join("charliebot-release-logs").join(format!("{RELEASE_SHA}-20261201T000000Z"));
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("release.log"), b"stage=install verdict=pass\n").unwrap();
    fs::write(home.join("charliebot-release.lock"), b"").unwrap();
    fs::write(home.join("charliebot-release.lock.holder"), b"previous holder\n").unwrap();
    let publish = home.join("charliebot-publish");
    fs::create_dir_all(&publish).unwrap();
    fs::write(publish.join("index.html"), b"published").unwrap();
    let runs = home.join("charliebot_runs").join("job-1");
    fs::create_dir_all(&runs).unwrap();
    fs::write(runs.join("log"), b"run record\n").unwrap();

    fs::write(profile.join("config.yaml"), CONFIG_BEFORE).unwrap();
    git(&profile, &["add", "config.yaml"]);
    git(
      &profile,
      &[
        "-c",
        "user.name=Synthetic Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "-qm",
        "profile baseline",
      ],
    );
    let units = home.join(".config/systemd/user");
    fs::create_dir_all(&units).unwrap();
    fs::write(
      units.join("charliebot-boot.service"),
      "[Service]\nExecStart=/bin/true $$HOME/charliebot-releases/current\n",
    )
    .unwrap();
    fs::write(
      units.join("charliebot-publish.service"),
      format!(
        "[Service]\nExecStart=/usr/bin/python3 publish.py {}/charliebot-publish\n",
        home.display()
      ),
    )
    .unwrap();

    sandbox.stub(
      "charliebot",
      r#"if [ -n "${EXPECTED_CHARLIEBOT_CWD:-}" ] && [ "$PWD" != "$EXPECTED_CHARLIEBOT_CWD" ]; then echo "unexpected cwd: $PWD" >&2; exit 1; fi
if [ "$1 $2 $3" = "land queue list" ]; then echo 'the landing queue is empty'; exit 0; fi
if [ "$1 $2" = "release-helper config-render" ]; then cat "$3"; exit 0; fi
exit 1
"#,
    );
    // The stub answers only through the user bus that systemd-user.sh selects from XDG_RUNTIME_DIR, as the user manager does.
    sandbox.stub(
      "systemctl",
      r#"printf '%s\n' "$*" >> "$SYSTEMCTL_LOG"
if [ "${DBUS_SESSION_BUS_ADDRESS:-}" != "unix:path=${XDG_RUNTIME_DIR:-}/bus" ]; then
  echo "Failed to connect to bus: no user bus at ${DBUS_SESSION_BUS_ADDRESS:-unset}" >&2
  exit 1
fi
if [ -n "${SYSTEMCTL_FAIL_VERB:-}" ] && [ "${2:-}" = "$SYSTEMCTL_FAIL_VERB" ]; then exit 1; fi
exit 0
"#,
    );
    sandbox.stub("ps", "cat \"$SANDBOX_PROCESS_TABLE\"\n");
    let process_table = sandbox.dir("ps").join("table");
    fs::write(&process_table, "").unwrap();

    Self { sandbox, home, profile }
  }

  fn env(&self) -> Env {
    let mut env = self.sandbox.env();
    // A run inherits the server's releases dir and repo root; a test that needs either sets it itself.
    for name in [
      "CHARLIEBOT_RUN_TOKEN",
      "CHARLIEBOT_RELEASES_DIR",
      "CHARLIEBOT_REPO_ROOT",
      "CHARLIEBOT_RELEASE_LOCK",
      "EXPECTED_CHARLIEBOT_CWD",
      "SYSTEMCTL_FAIL_VERB",
    ] {
      env.remove(name);
    }
    env.insert("HOME".to_string(), self.home.display().to_string());
    env.insert("CHARLIEBOT_HOME".to_string(), self.profile.display().to_string());
    env.insert(
      "SYSTEMCTL_LOG".to_string(),
      self.sandbox.root().join("systemctl.calls").display().to_string(),
    );
    env.insert("SANDBOX_PROCESS_TABLE".to_string(), self.process_table().display().to_string());
    env.insert("XDG_RUNTIME_DIR".to_string(), self.sandbox.dir("runtime").display().to_string());
    // The user manager's bus is selected by systemd-user.sh, so the inherited bus address does not answer.
    env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
    env
  }

  fn process_table(&self) -> PathBuf {
    self.sandbox.dir("ps").join("table")
  }

  fn set_process_table(&self, table: &str) {
    fs::write(self.process_table(), table).unwrap();
  }

  fn units(&self) -> PathBuf {
    self.home.join(".config/systemd/user")
  }

  fn systemctl_calls(&self) -> String {
    fs::read_to_string(self.sandbox.root().join("systemctl.calls")).unwrap()
  }

  fn migrate(&self, group: &str, direction: &str, confirm: bool) -> Run {
    self.migrate_with_env(group, direction, confirm, self.env())
  }

  fn migrate_with_env(&self, group: &str, direction: &str, confirm: bool, env: Env) -> Run {
    let mut command = harness::command("bash", &env);
    command
      .arg(harness::repo_root().join("scripts/migrate-home-paths.sh"))
      .arg(group)
      .arg(direction);
    if confirm {
      command.arg("--confirm");
    }
    harness::run(&mut command)
  }
}

fn git(directory: &Path, arguments: &[&str]) -> String {
  let output = Command::new("git").arg("-C").arg(directory).args(arguments).output().unwrap();
  assert!(
    output.status.success(),
    "git {arguments:?}: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8_lossy(&output.stdout).into_owned()
}

fn tree(path: &Path) -> Vec<String> {
  fn walk(root: &Path, directory: &Path, paths: &mut Vec<String>) {
    let mut entries: Vec<_> =
      fs::read_dir(directory).unwrap().map(|entry| entry.unwrap().path()).collect();
    entries.sort();
    for entry in entries {
      let relative = entry.strip_prefix(root).unwrap().display().to_string();
      let metadata = fs::symlink_metadata(&entry).unwrap();
      if metadata.file_type().is_symlink() {
        paths.push(format!("{relative} -> {}", fs::read_link(&entry).unwrap().display()));
      } else if metadata.is_dir() {
        paths.push(format!("{relative}/"));
        walk(root, &entry, paths);
      } else {
        paths.push(format!("{relative} {}", metadata.len()));
      }
    }
  }
  let mut paths = Vec::new();
  walk(path, path, &mut paths);
  paths
}

// The content at a path, through any link: a lock is a file, every other component is a directory.
fn content(path: &Path) -> Vec<String> {
  if path.is_file() {
    vec![format!("lock {}", fs::metadata(path).unwrap().len())]
  } else {
    tree(path)
  }
}

fn locations(fixture: &Fixture) -> Vec<(PathBuf, PathBuf)> {
  vec![
    (fixture.home.join("charliebot-releases"), fixture.home.join("tools/charliebot-releases")),
    (fixture.home.join("charliebot-release-logs"), fixture.profile.join("logs/release")),
    (fixture.home.join("charliebot-release.lock"), fixture.profile.join("run/release.lock")),
    (fixture.home.join("charliebot-publish"), fixture.profile.join("publish")),
    (fixture.home.join("charliebot_runs"), fixture.profile.join("remote-runs")),
  ]
}

// The config after every group has moved: each path in the disk_sweep section and the publish dir name the new home.
fn migrated_config(fixture: &Fixture) -> String {
  let releases = fixture.home.join("tools/charliebot-releases").display().to_string();
  let logs = fixture.profile.join("logs/release").display().to_string();
  let publish = fixture.profile.join("publish").display().to_string();
  format!(
    concat!(
      "publish:\n  dir: {publish}\n  public_base_url: https://example.test/charliebot_pub\n",
      "disk_sweep:\n  protected:\n    - {releases}\n  release_logs:\n    roots:\n      - {logs}\n",
      "    releases_dir: {releases}\n"
    ),
    publish = publish,
    logs = logs,
    releases = releases,
  )
}

fn exclude_lines(fixture: &Fixture) -> Vec<String> {
  fs::read_to_string(fixture.profile.join(".git/info/exclude"))
    .unwrap_or_default()
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .map(str::to_string)
    .collect()
}

#[test]
#[ignore = "integration"]
fn forward_and_rollback_move_all_five_components_and_restore_host_files() {
  let fixture = Fixture::new();
  let locations = locations(&fixture);
  let before: Vec<Vec<String>> = locations.iter().map(|(old, _)| content(old)).collect();
  let boot_before = fs::read_to_string(fixture.units().join("charliebot-boot.service")).unwrap();
  let publish_before =
    fs::read_to_string(fixture.units().join("charliebot-publish.service")).unwrap();
  let excludes_before = exclude_lines(&fixture);

  for group in GROUPS {
    let run = fixture.migrate(group, "forward", true);
    assert_eq!(run.code, 0, "forward {group}: {}", run.describe());
  }

  for ((old, new), expected) in locations.iter().zip(&before) {
    assert!(
      fs::symlink_metadata(old).unwrap().file_type().is_symlink(),
      "{} is a link",
      old.display()
    );
    assert_eq!(&fs::read_link(old).unwrap(), new, "{} links to its new home", old.display());
    assert_eq!(&content(new), expected, "{} retains its content", new.display());
    assert_eq!(&content(old), expected, "{} resolves to its content", old.display());
  }
  assert_eq!(
    fs::read_link(fixture.home.join("charliebot-release.lock.holder")).unwrap(),
    fixture.profile.join("run/release.lock.holder")
  );
  assert!(!fixture.profile.join("run/release.lock.holder").exists());
  assert_eq!(
    fs::read_to_string(fixture.profile.join("config.yaml")).unwrap(),
    migrated_config(&fixture)
  );
  assert_eq!(
    fs::read_to_string(fixture.units().join("charliebot-boot.service")).unwrap(),
    boot_before,
    "the boot unit is not edited; its old path is a link"
  );
  let publish_after =
    fs::read_to_string(fixture.units().join("charliebot-publish.service")).unwrap();
  assert!(publish_after.contains(&fixture.profile.join("publish").display().to_string()));
  assert_eq!(exclude_lines(&fixture), EXCLUSIONS.map(str::to_string));
  let status = git(&fixture.profile, &["status", "--porcelain"]);
  assert_eq!(status, " M config.yaml\n", "only the tracked config edit remains: {status}");
  for excluded in EXCLUSIONS {
    assert!(!status.contains(excluded), "git status includes {excluded}: {status}");
  }
  assert!(!exclude_lines(&fixture).iter().any(|line| line == "releases/"));
  let systemctl = fixture.systemctl_calls();
  assert!(systemctl.contains("--user daemon-reload"), "{systemctl}");
  assert!(systemctl.contains("--user restart charliebot-publish.service"), "{systemctl}");

  for group in GROUPS.iter().rev() {
    let run = fixture.migrate(group, "rollback", true);
    assert_eq!(run.code, 0, "rollback {group}: {}", run.describe());
  }
  for ((old, new), expected) in locations.iter().zip(&before) {
    assert!(
      !fs::symlink_metadata(old).unwrap().file_type().is_symlink(),
      "{} is a real path again",
      old.display()
    );
    assert_eq!(&content(old), expected, "{} is restored", old.display());
    assert_eq!(&fs::read_link(new).unwrap(), old, "{} links back to its old path", new.display());
  }
  assert!(fs::symlink_metadata(fixture.home.join("charliebot-release.lock.holder")).is_err());
  assert_eq!(fs::read_to_string(fixture.profile.join("config.yaml")).unwrap(), CONFIG_BEFORE);
  assert_eq!(
    fs::read_to_string(fixture.units().join("charliebot-boot.service")).unwrap(),
    boot_before
  );
  assert_eq!(
    fs::read_to_string(fixture.units().join("charliebot-publish.service")).unwrap(),
    publish_before
  );
  assert_eq!(exclude_lines(&fixture), excludes_before);
}

#[test]
#[ignore = "integration"]
fn confirmation_is_required_before_the_script_touches_home_paths() {
  let fixture = Fixture::new();
  let run = fixture.migrate("logs", "forward", false);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("--confirm"), "{}", run.describe());
  assert!(fixture.home.join("charliebot-release-logs").is_dir());
  assert!(!fixture.profile.join("logs/release").exists());
}

#[test]
#[ignore = "integration"]
fn process_table_refuses_release_switch_and_land_work() {
  let fixture = Fixture::new();
  for (line, expected) in [
    ("4242 bash bash scripts/release.sh deadbeef\n", "release, switch or land"),
    ("4243 bash bash scripts/switch-server.sh rust deadbeef\n", "release, switch or land"),
    ("4244 charliebot charliebot land --pr 5572\n", "release, switch or land"),
    ("4246 timeout timeout 900 bash scripts/release.sh deadbeef\n", "release, switch or land"),
    (
      "4247 bash bash -c cd /srv && bash scripts/switch-server.sh rust deadbeef\n",
      "release, switch or land",
    ),
    ("4248 timeout timeout 900 charliebot land --pr 5572\n", "release, switch or land"),
  ] {
    fixture.set_process_table(line);
    let run = fixture.migrate("publish", "forward", true);
    assert_eq!(run.code, 1, "{}", run.describe());
    assert!(run.stderr.contains(expected), "{}", run.describe());
    assert!(fixture.home.join("charliebot-publish").is_dir());
  }
}

#[test]
#[ignore = "integration"]
fn a_script_whose_name_only_contains_release_sh_does_not_block_the_migration() {
  let fixture = Fixture::new();
  fixture.set_process_table("4245 bash bash /opt/tools/wait_release.sh\n");
  let run = fixture.migrate("logs", "forward", true);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(fixture.profile.join("logs/release").is_dir());
}

#[test]
#[ignore = "integration"]
fn pending_watch_for_an_old_run_path_blocks_forward() {
  let fixture = Fixture::new();
  let triggers = fixture.profile.join("sessions/s1/triggers");
  fs::create_dir_all(&triggers).unwrap();
  let trigger = triggers.join("watch.json");
  fs::write(
    &trigger,
    format!(
      r#"{{"status":"pending","watch_targets":[{{"kind":"local_pid","pid":41,"exit_file":"{}/charliebot_runs/job/exit"}}]}}"#,
      fixture.home.display()
    ),
  )
  .unwrap();
  let run = fixture.migrate("remote-runs", "forward", true);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains(&fixture.home.join("charliebot_runs").display().to_string()),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains(&trigger.display().to_string()), "{}", run.describe());
  assert!(fixture.home.join("charliebot_runs").is_dir());
}

#[test]
#[ignore = "integration"]
fn remote_watch_targets_with_the_same_home_prefix_do_not_block_local_migration() {
  let fixture = Fixture::new();
  let triggers = fixture.profile.join("sessions/s1/triggers");
  fs::create_dir_all(&triggers).unwrap();
  let exit_file = fixture.home.join("charliebot_runs/job/exit");
  fs::write(
    triggers.join("watch.json"),
    format!(
      r#"{{"status":"pending","watch_targets":[{{"kind":"remote_pid","host":"synthetic-host","exit_file":"{0}"}},{{"kind":"remote_pid","exit_file":"{0}"}},{{"kind":"slurm","host":"synthetic-host","exit_file":"{0}"}}]}}"#,
      exit_file.display()
    ),
  )
  .unwrap();

  let run = fixture.migrate("remote-runs", "forward", true);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(fixture.home.join("charliebot_runs").is_symlink());
  assert!(fixture.profile.join("remote-runs/job-1/log").is_file());
}

#[test]
#[ignore = "integration"]
fn publish_forward_rewrites_a_braced_unit_and_rollback_restores_its_bytes() {
  let fixture = Fixture::new();
  let unit = fixture.units().join("charliebot-publish.service");
  let before = br#"[Service]
ExecStart=/bin/sh -c 'publish="$${CHARLIEBOT_PUBLISH_DIR:-$$HOME/charliebot-publish}";'
# keep $HOME/charliebot-publish-extra unchanged
"#;
  fs::write(&unit, before).unwrap();

  let forward = fixture.migrate("publish", "forward", true);
  assert_eq!(forward.code, 0, "{}", forward.describe());
  let replacement = fixture.profile.join("publish").display().to_string() + "}";
  let expected =
    String::from_utf8(before.to_vec()).unwrap().replace("$$HOME/charliebot-publish}", &replacement);
  assert_eq!(fs::read(&unit).unwrap(), expected.as_bytes(), "{}", forward.describe());

  let rollback = fixture.migrate("publish", "rollback", true);
  assert_eq!(rollback.code, 0, "{}", rollback.describe());
  assert_eq!(fs::read(&unit).unwrap(), before, "{}", rollback.describe());
}

#[test]
#[ignore = "integration"]
fn logs_and_releases_forward_rewrite_the_disk_sweep_paths_in_config() {
  let fixture = Fixture::new();
  let releases = fixture.migrate("releases", "forward", true);
  assert_eq!(releases.code, 0, "{}", releases.describe());
  let logs = fixture.migrate("logs", "forward", true);
  assert_eq!(logs.code, 0, "{}", logs.describe());

  let config = fs::read_to_string(fixture.profile.join("config.yaml")).unwrap();
  let new_releases = fixture.home.join("tools/charliebot-releases").display().to_string();
  let new_logs = fixture.profile.join("logs/release").display().to_string();
  assert!(config.contains(&new_releases), "{config}");
  assert!(config.contains(&new_logs), "{config}");
  assert!(!config.contains("~/charliebot-releases"), "{config}");
  assert!(!config.contains("~/charliebot-release-logs"), "{config}");
}

#[test]
#[ignore = "integration"]
fn releases_and_logs_skip_a_disk_sweep_without_their_paths() {
  let fixture = Fixture::new();
  // The standard host layout: disk_sweep names no charliebot-releases or charliebot-release-logs path.
  let config = "disk_sweep:\n  protected:\n    - ~/.charliebot\n  classes:\n    tmp:\n      - /tmp/synthetic-sweep\n";
  fs::write(fixture.profile.join("config.yaml"), config).unwrap();
  let releases_before = content(&fixture.home.join("charliebot-releases"));
  let logs_before = content(&fixture.home.join("charliebot-release-logs"));

  for group in ["releases", "logs"] {
    let forward = fixture.migrate(group, "forward", true);
    assert_eq!(forward.code, 0, "forward {group}: {}", forward.describe());
  }
  assert_eq!(fs::read_to_string(fixture.profile.join("config.yaml")).unwrap(), config);
  assert!(!fixture.profile.join("run/migrate-home-paths/releases/edits.tsv").exists());
  assert!(!fixture.profile.join("run/migrate-home-paths/logs/edits.tsv").exists());
  assert_eq!(
    fs::read_link(fixture.home.join("charliebot-releases")).unwrap(),
    fixture.home.join("tools/charliebot-releases")
  );
  assert_eq!(
    fs::read_link(fixture.home.join("charliebot-release-logs")).unwrap(),
    fixture.profile.join("logs/release")
  );
  assert_eq!(content(&fixture.home.join("tools/charliebot-releases")), releases_before);
  assert_eq!(content(&fixture.profile.join("logs/release")), logs_before);

  for group in ["logs", "releases"] {
    let rollback = fixture.migrate(group, "rollback", true);
    assert_eq!(rollback.code, 0, "rollback {group}: {}", rollback.describe());
  }
  assert_eq!(fs::read_to_string(fixture.profile.join("config.yaml")).unwrap(), config);
  assert!(fs::symlink_metadata(fixture.home.join("charliebot-releases")).unwrap().is_dir());
  assert!(fs::symlink_metadata(fixture.home.join("charliebot-release-logs")).unwrap().is_dir());
  assert_eq!(content(&fixture.home.join("charliebot-releases")), releases_before);
  assert_eq!(content(&fixture.home.join("charliebot-release-logs")), logs_before);
}

#[test]
#[ignore = "integration"]
fn a_reinstalled_boot_unit_does_not_block_the_releases_rollback() {
  let fixture = Fixture::new();
  let forward = fixture.migrate("releases", "forward", true);
  assert_eq!(forward.code, 0, "{}", forward.describe());
  // release.sh reinstalls the boot unit for the new release; the migration never edits that unit.
  let boot_unit = fixture.units().join("charliebot-boot.service");
  fs::write(
    &boot_unit,
    "[Service]\nExecStart=/bin/true $$HOME/charliebot-releases/current\n# reinstalled by release.sh\n",
  )
  .unwrap();

  let rollback = fixture.migrate("releases", "rollback", true);

  assert_eq!(rollback.code, 0, "{}", rollback.describe());
  assert!(fs::read_to_string(&boot_unit).unwrap().contains("# reinstalled by release.sh"));
  assert!(fixture.home.join("charliebot-releases").join(RELEASE_SHA).join("charliebot").is_file());
}

#[test]
#[ignore = "integration"]
fn a_profile_home_without_git_moves_without_an_exclusion() {
  let fixture = Fixture::new();
  fs::remove_dir_all(fixture.profile.join(".git")).unwrap();

  let run = fixture.migrate("logs", "forward", true);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!fixture.profile.join(".git").exists());
  assert_eq!(
    fs::read_link(fixture.home.join("charliebot-release-logs")).unwrap(),
    fixture.profile.join("logs/release")
  );
  assert!(
    fixture
      .profile
      .join("logs/release")
      .join(format!("{RELEASE_SHA}-20261201T000000Z/release.log"))
      .is_file()
  );
}

#[test]
#[ignore = "integration"]
fn a_new_log_home_that_exists_takes_the_old_entries_one_by_one() {
  let fixture = Fixture::new();
  let newer = fixture.profile.join("logs/release/newer-run");
  fs::create_dir_all(&newer).unwrap();
  fs::write(newer.join("release.log"), b"stage=verify verdict=pass\n").unwrap();
  let entry = format!("{RELEASE_SHA}-20261201T000000Z");
  let old = fixture.home.join("charliebot-release-logs");

  let forward = fixture.migrate("logs", "forward", true);

  assert_eq!(forward.code, 0, "{}", forward.describe());
  assert_eq!(fs::read_link(&old).unwrap(), fixture.profile.join("logs/release"));
  assert!(fixture.profile.join("logs/release").join(&entry).join("release.log").is_file());
  assert!(newer.join("release.log").is_file());
  assert!(old.join(&entry).join("release.log").is_file());

  let rollback = fixture.migrate("logs", "rollback", true);

  assert_eq!(rollback.code, 0, "{}", rollback.describe());
  assert!(
    fs::symlink_metadata(&old).unwrap().file_type().is_dir(),
    "the old path is a directory again"
  );
  assert!(fs::symlink_metadata(old.join(&entry)).unwrap().file_type().is_dir());
  assert_eq!(
    fs::read_link(fixture.profile.join("logs/release").join(&entry)).unwrap(),
    old.join(&entry)
  );
  assert!(fixture.profile.join("logs/release/newer-run/release.log").is_file());
}

#[test]
#[ignore = "integration"]
fn a_refused_rewrite_moves_nothing() {
  let fixture = Fixture::new();
  let config = fixture.profile.join("config.yaml");
  fs::write(&config, "publish:\n  dir: /elsewhere\n").unwrap();

  let run = fixture.migrate("publish", "forward", true);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("contains no charliebot-publish path"), "{}", run.describe());
  assert!(
    fs::symlink_metadata(fixture.home.join("charliebot-publish")).unwrap().file_type().is_dir()
  );
  assert!(!fixture.profile.join("publish").exists());
  assert_eq!(fs::read_to_string(&config).unwrap(), "publish:\n  dir: /elsewhere\n");
}

#[test]
#[ignore = "integration"]
fn a_failed_restart_leaves_the_old_publish_path_usable() {
  let fixture = Fixture::new();
  let mut env = fixture.env();
  env.insert("SYSTEMCTL_FAIL_VERB".to_string(), "restart".to_string());

  let run = fixture.migrate_with_env("publish", "forward", true, env);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains("restart of charliebot-publish.service failed"),
    "{}",
    run.describe()
  );
  assert_eq!(
    fs::read_link(fixture.home.join("charliebot-publish")).unwrap(),
    fixture.profile.join("publish")
  );
  assert_eq!(fs::read(fixture.home.join("charliebot-publish/index.html")).unwrap(), b"published");
}

#[test]
#[ignore = "integration"]
fn publish_forward_reloads_the_units_through_the_user_bus() {
  let fixture = Fixture::new();

  let run = fixture.migrate("publish", "forward", true);

  assert_eq!(run.code, 0, "{}", run.describe());
  let systemctl = fixture.systemctl_calls();
  assert!(systemctl.contains("--user daemon-reload"), "{systemctl}");
  assert!(systemctl.contains("--user restart charliebot-publish.service"), "{systemctl}");
}

#[test]
#[ignore = "integration"]
fn an_inherited_releases_dir_is_neither_read_nor_written() {
  let fixture = Fixture::new();
  let scratch = fixture.sandbox.root().join("scratch-releases");
  let mut env = fixture.env();
  env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), scratch.display().to_string());

  let run = fixture.migrate_with_env("releases", "forward", true, env);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!scratch.exists(), "the inherited releases dir is not written");
  assert!(
    fixture.home.join("tools/charliebot-releases").join(RELEASE_SHA).join("charliebot").is_file()
  );
}

#[test]
#[ignore = "integration"]
fn charliebot_repo_root_override_sets_the_queue_lookup_directory() {
  let fixture = Fixture::new();
  let mut env = fixture.env();
  let repo_root = fixture.profile.display().to_string();
  env.insert("CHARLIEBOT_REPO_ROOT".to_string(), repo_root.clone());
  env.insert("EXPECTED_CHARLIEBOT_CWD".to_string(), repo_root);

  let run = fixture.migrate_with_env("logs", "forward", true, env);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(fixture.profile.join("logs/release").is_dir());
}

#[test]
#[ignore = "integration"]
fn the_moved_release_lock_refuses_a_concurrent_caller() {
  let fixture = Fixture::new();
  let run = fixture.migrate("lock", "forward", true);
  assert_eq!(run.code, 0, "{}", run.describe());
  let lock = fixture.profile.join("run/release.lock");
  let mut child = Command::new("flock")
    .arg(&lock)
    .args(["-c", "echo ready; read -r _"])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
  let mut ready = String::new();
  BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut ready).unwrap();
  assert_eq!(ready.trim(), "ready");
  let second = fixture.migrate("logs", "forward", true);
  drop(child.stdin.take());
  child.wait().unwrap();
  assert_eq!(second.code, 1, "{}", second.describe());
  assert!(second.stderr.contains("is held"), "{}", second.describe());
}

#[test]
#[ignore = "integration"]
fn rollback_refuses_to_overwrite_a_changed_config_file() {
  let fixture = Fixture::new();
  let forward = fixture.migrate("publish", "forward", true);
  assert_eq!(forward.code, 0, "{}", forward.describe());
  let config = fixture.profile.join("config.yaml");
  let edited = format!("{}# operator edit\n", fs::read_to_string(&config).unwrap());
  fs::write(&config, edited).unwrap();
  let rollback = fixture.migrate("publish", "rollback", true);
  assert_eq!(rollback.code, 1, "{}", rollback.describe());
  assert!(rollback.stderr.contains("changed after the forward"), "{}", rollback.describe());
  assert!(fixture.profile.join("publish").is_dir());
}

#[test]
#[ignore = "integration"]
fn a_byte_order_mark_stays_in_the_rewritten_config() {
  let fixture = Fixture::new();
  let config = fixture.profile.join("config.yaml");
  fs::write(&config, format!("\u{feff}# operator note\n{CONFIG_BEFORE}")).unwrap();
  let run = fixture.migrate("publish", "forward", true);
  assert_eq!(run.code, 0, "{}", run.describe());
  let rewritten = fs::read(&config).unwrap();
  assert!(rewritten.starts_with("\u{feff}# operator note\n".as_bytes()), "{}", run.describe());
  let text = String::from_utf8(rewritten).unwrap();
  assert!(
    text.contains(&fixture.profile.join("publish").display().to_string()),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_byte_order_mark_before_the_publish_key_refuses_the_config() {
  let fixture = Fixture::new();
  let config = fixture.profile.join("config.yaml");
  let before = format!("\u{feff}{CONFIG_BEFORE}");
  fs::write(&config, &before).unwrap();
  let run = fixture.migrate("publish", "forward", true);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("contains no charliebot-publish path"), "{}", run.describe());
  assert_eq!(fs::read_to_string(&config).unwrap(), before);
}

#[test]
#[ignore = "integration"]
fn a_byte_order_mark_in_a_pending_trigger_refuses_the_migration() {
  let fixture = Fixture::new();
  let triggers = fixture.profile.join("sessions/s1/triggers");
  fs::create_dir_all(&triggers).unwrap();
  let watch = r#"{"status":"pending","watch_targets":[{"kind":"remote_pid","host":"synthetic-host","exit_file":"/remote/x/exit"}]}"#;
  fs::write(triggers.join("watch.json"), format!("\u{feff}{watch}")).unwrap();
  let run = fixture.migrate("remote-runs", "forward", true);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("cannot inspect pending watches"), "{}", run.describe());
  assert!(fixture.home.join("charliebot_runs/job-1/log").is_file());
}

#[test]
#[ignore = "integration"]
fn python_json_constants_in_a_pending_trigger_do_not_block_the_migration() {
  let fixture = Fixture::new();
  let triggers = fixture.profile.join("sessions/s1/triggers");
  fs::create_dir_all(&triggers).unwrap();
  fs::write(
    triggers.join("watch.json"),
    r#"{"status":"pending","rate":NaN,"limit":Infinity,"floor":-Infinity,"watch_targets":[{"kind":"remote_pid","host":"synthetic-host","exit_file":"/remote/home/charliebot_runs/job/exit"}]}"#,
  )
  .unwrap();
  let run = fixture.migrate("remote-runs", "forward", true);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(fixture.profile.join("remote-runs/job-1/log").is_file());
}

#[test]
#[ignore = "integration"]
fn a_long_string_in_a_pending_trigger_does_not_block_the_migration() {
  let fixture = Fixture::new();
  let triggers = fixture.profile.join("sessions/s1/triggers");
  fs::create_dir_all(&triggers).unwrap();
  let note = "a".repeat(16 * 1024 * 1024);
  let watch = format!(
    r#"{{"status":"pending","note":"{note}","watch_targets":[{{"kind":"remote_pid","host":"synthetic-host","exit_file":"/remote/home/charliebot_runs/job/exit"}}]}}"#
  );
  fs::write(triggers.join("watch.json"), watch).unwrap();
  let run = fixture.migrate("remote-runs", "forward", true);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(fixture.profile.join("remote-runs/job-1/log").is_file());
}

#[test]
#[ignore = "integration"]
fn a_config_star_home_moves_only_after_its_paths_are_edited_by_hand() {
  let fixture = Fixture::new();
  let star = fixture.profile.join("config.star");
  // The stub renders the file as it is, so its text is the evaluated YAML.
  fs::write(&star, CONFIG_BEFORE).unwrap();

  let refused = fixture.migrate("publish", "forward", true);

  assert_eq!(refused.code, 1, "{}", refused.describe());
  assert!(refused.stderr.contains("does not edit config.star"), "{}", refused.describe());
  assert_eq!(fs::read_to_string(&star).unwrap(), CONFIG_BEFORE);
  assert!(!fixture.profile.join("publish").exists());
  assert!(!fixture.profile.join("run/migrate-home-paths/publish").exists());

  let edited = CONFIG_BEFORE
    .replace("~/charliebot-publish", &fixture.profile.join("publish").display().to_string());
  fs::write(&star, &edited).unwrap();
  let run = fixture.migrate("publish", "forward", true);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(fixture.profile.join("publish/index.html").is_file());
  assert_eq!(fs::read_to_string(&star).unwrap(), edited);
}
