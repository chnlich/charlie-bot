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
const CONFIG_BEFORE: &str =
  "publish:\n  dir: ~/charliebot-publish\n  public_base_url: https://example.test/charliebot_pub\n";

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
exit 1
"#,
    );
    sandbox.stub("systemctl", "printf '%s\\n' \"$*\" >> \"$SYSTEMCTL_LOG\"\nexit 0\n");
    sandbox.stub("ps", "cat \"$SANDBOX_PROCESS_TABLE\"\n");
    let process_table = sandbox.dir("ps").join("table");
    fs::write(&process_table, "").unwrap();

    Self { sandbox, home, profile }
  }

  fn env(&self) -> Env {
    let mut env = self.sandbox.env();
    env.insert("HOME".to_string(), self.home.display().to_string());
    env.insert("CHARLIEBOT_HOME".to_string(), self.profile.display().to_string());
    env.insert(
      "SYSTEMCTL_LOG".to_string(),
      self.sandbox.root().join("systemctl.calls").display().to_string(),
    );
    env.insert("SANDBOX_PROCESS_TABLE".to_string(), self.process_table().display().to_string());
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

fn lock_tree(path: &Path) -> Vec<String> {
  vec![format!("lock {}", fs::metadata(path).unwrap().len())]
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
  let before: Vec<Vec<String>> = locations
    .iter()
    .map(
      |(old, _)| if old.ends_with("charliebot-release.lock") { lock_tree(old) } else { tree(old) },
    )
    .collect();
  let boot_before = fs::read_to_string(fixture.units().join("charliebot-boot.service")).unwrap();
  let publish_before =
    fs::read_to_string(fixture.units().join("charliebot-publish.service")).unwrap();
  let excludes_before = exclude_lines(&fixture);

  for group in GROUPS {
    let run = fixture.migrate(group, "forward", true);
    assert_eq!(run.code, 0, "forward {group}: {}", run.describe());
  }

  for ((old, new), expected) in locations.iter().zip(&before) {
    assert!(fs::symlink_metadata(old).is_err(), "{} is gone", old.display());
    let actual = if new.ends_with("release.lock") { lock_tree(new) } else { tree(new) };
    assert_eq!(&actual, expected, "{} retains its tree", new.display());
    if new.ends_with("release.lock") {
      assert!(!new.with_file_name("release.lock.holder").exists());
    }
  }
  assert_eq!(
    fs::read_to_string(fixture.profile.join("config.yaml")).unwrap(),
    format!(
      "publish:\n  dir: {}\n  public_base_url: https://example.test/charliebot_pub\n",
      fixture.profile.join("publish").display()
    )
  );
  let boot_after = fs::read_to_string(fixture.units().join("charliebot-boot.service")).unwrap();
  assert!(
    boot_after
      .contains(&fixture.home.join("tools/charliebot-releases/current").display().to_string())
  );
  let publish_after =
    fs::read_to_string(fixture.units().join("charliebot-publish.service")).unwrap();
  assert!(publish_after.contains(&fixture.profile.join("publish").display().to_string()));
  assert_eq!(exclude_lines(&fixture), EXCLUSIONS.map(str::to_string));
  let status = git(&fixture.profile, &["status", "--porcelain"]);
  assert_eq!(status, " M config.yaml\n", "only the tracked publish.dir edit remains: {status}");
  for excluded in EXCLUSIONS {
    assert!(!status.contains(excluded), "git status includes {excluded}: {status}");
  }
  assert!(!exclude_lines(&fixture).iter().any(|line| line == "releases/"));
  let systemctl = fs::read_to_string(fixture.sandbox.root().join("systemctl.calls")).unwrap();
  assert!(systemctl.contains("--user daemon-reload"), "{systemctl}");
  assert!(systemctl.contains("--user restart charliebot-publish.service"), "{systemctl}");

  for group in GROUPS.iter().rev() {
    let run = fixture.migrate(group, "rollback", true);
    assert_eq!(run.code, 0, "rollback {group}: {}", run.describe());
  }
  for ((old, _), expected) in locations.iter().zip(&before) {
    let actual = if old.ends_with("charliebot-release.lock") { lock_tree(old) } else { tree(old) };
    assert_eq!(&actual, expected, "{} is restored", old.display());
  }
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
  assert!(!fixture.home.join("charliebot_runs").exists());
  assert!(fixture.profile.join("remote-runs/job-1/log").is_file());
}

#[test]
#[ignore = "integration"]
fn releases_forward_rewrites_a_braced_unit_and_rollback_restores_its_bytes() {
  let fixture = Fixture::new();
  let boot_unit = fixture.units().join("charliebot-boot.service");
  let before = br#"[Service]
ExecStart=/bin/sh -c 'releases="$${CHARLIEBOT_RELEASES_DIR:-$$HOME/charliebot-releases}";'
# keep $HOME/charliebot-releases-extra unchanged
"#;
  fs::write(&boot_unit, before).unwrap();

  let forward = fixture.migrate("releases", "forward", true);
  assert_eq!(forward.code, 0, "{}", forward.describe());
  let new_path = fixture.home.join("tools/charliebot-releases").display().to_string();
  let replacement = new_path + "}";
  let expected = String::from_utf8(before.to_vec())
    .unwrap()
    .replace("$$HOME/charliebot-releases}", &replacement);
  assert_eq!(fs::read(&boot_unit).unwrap(), expected.as_bytes(), "{}", forward.describe());

  let rollback = fixture.migrate("releases", "rollback", true);
  assert_eq!(rollback.code, 0, "{}", rollback.describe());
  assert_eq!(fs::read(&boot_unit).unwrap(), before, "{}", rollback.describe());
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
