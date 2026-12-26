//! The target switch owns the helper interface, including when the runtime clone is at an older commit.

use std::fs;
use std::os::unix::fs::symlink;

use charliebot_shell_harness::{self as harness, Run, write_executable};
use serde_json::json;

use super::delegation::SPAWN_ERROR;
use super::world::{World, install_release, replace_charliebot, write_behavior};
use super::{cpu_weight_of, installed_slice_text, slice_at};

#[test]
#[ignore = "integration"]
fn target_script_reads_the_target_helper_after_an_interface_change() {
  let mut world = World::new();
  let scripts = world.clone.join("scripts");
  let runtime_script = scripts.join("switch-server.sh");
  let script = fs::read_to_string(&runtime_script).unwrap();
  let start = script.find("  PORT=\"$(home_helper config)\"").unwrap();
  let end_marker = "  [ \"$read_rc\" -eq 0 ] || fail \"cannot read the access key in $HOME_DIR/credentials.yaml\"\n";
  let end = script[start..].find(end_marker).unwrap() + start + end_marker.len();
  let old_parser = r#"  CONFIG="$(home_helper config)" || fail "cannot read config"
  PORT="$(printf '%s\n' "$CONFIG" | sed -n 1p)"
  KEY="$(printf '%s\n' "$CONFIG" | sed -n 2p)"
  [ -n "$KEY" ] || fail "the old config interface returned no access key"
"#;
  fs::write(&runtime_script, format!("{}{}{}", &script[..start], old_parser, &script[end..]))
    .unwrap();
  let git = |args: &[&str]| {
    let mut command = harness::command("git", &world.env);
    command.arg("-C").arg(&world.clone).args(args);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    run.stdout.trim().to_owned()
  };
  git(&["add", "scripts"]);
  git(&[
    "-c",
    "user.name=fixture",
    "-c",
    "user.email=fixture@example.invalid",
    "commit",
    "-qm",
    "old interface",
  ]);
  let runtime = git(&["rev-parse", "HEAD"]);
  write_executable(
    &scripts.join("switch-server.sh"),
    r#"#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/switch/interface.sh"
helper="$CHARLIEBOT_RELEASES_DIR/$2/charliebot"
[ "$("$helper" switch-helper home-helper config "$CHARLIEBOT_HOME")" = 18498 ]
"$helper" switch-helper home-helper access-key "$CHARLIEBOT_HOME" "$CHARLIEBOT_HOME/key"
[ "$(cat "$CHARLIEBOT_HOME/key")" = fixture-key ]
printf '%s\n' "$INTERFACE" > "$CHARLIEBOT_HOME/used-interface"
"#,
  );
  fs::write(scripts.join("switch/interface.sh"), "INTERFACE=target-file-interface\n").unwrap();
  git(&["add", "scripts"]);
  git(&[
    "-c",
    "user.name=fixture",
    "-c",
    "user.email=fixture@example.invalid",
    "commit",
    "-qm",
    "target interface",
  ]);
  let target = git(&["rev-parse", "HEAD"]);
  git(&["checkout", "-q", &runtime]);
  let release = world.releases.join(&target);
  fs::create_dir(&release).unwrap();
  write_executable(
    &release.join("charliebot"),
    r#"#!/usr/bin/env bash
set -euo pipefail
if [ "$2" = --help ]; then exit 0; fi
if [ "$2" = run-first-command ] || [ "$3" = own-failure ]; then exit 1; fi
case "$3" in
  config) printf '18498\n' ;;
  access-key) printf 'fixture-key\n' > "$5" ;;
  *) exit 2 ;;
esac
"#,
  );
  let mut checksum = harness::command("sha256sum", &world.env);
  checksum.current_dir(&release).arg("charliebot");
  let checksum = harness::run(&mut checksum);
  assert_eq!(checksum.code, 0, "{}", checksum.describe());
  fs::write(release.join("sha256sums.txt"), checksum.stdout).unwrap();
  let mut helper = harness::command(release.join("charliebot"), &world.env);
  helper.args(["switch-helper", "home-helper", "config"]).arg(&world.home);
  let old_parser_input = harness::run(&mut helper);
  assert_eq!(old_parser_input.code, 0, "{}", old_parser_input.describe());
  assert_eq!(old_parser_input.stdout.lines().nth(1), None, "the old parser receives no access key");
  let temp = world.sandbox.dir("switch-temp");
  world.env.insert("TMPDIR".to_owned(), temp.display().to_string());

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(
    fs::read_to_string(world.home.join("used-interface")).unwrap(),
    "target-file-interface\n"
  );
  assert_eq!(fs::read_dir(&temp).unwrap().count(), 0, "the exported tree must be removed");
}

#[test]
#[ignore = "integration"]
fn older_target_finds_the_runtime_clone_and_uses_its_two_line_helper() {
  let mut world = World::new();
  let scripts = world.clone.join("scripts");
  write_executable(
    &scripts.join("switch-server.sh"),
    r#"#!/usr/bin/env bash
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
[ "$REPO_ROOT" = "$CHARLIEBOT_REPO_ROOT" ]
. "$SCRIPT_DIR/switch/interface.sh"
helper="$CHARLIEBOT_RELEASES_DIR/$2/charliebot"
KEY="$("$helper" switch-helper home-helper config "$CHARLIEBOT_HOME" | sed -n 2p)"
[ "$KEY" = fixture-key ]
printf '%s\n' "$INTERFACE" > "$CHARLIEBOT_HOME/used-interface"
[ ! -e "$CHARLIEBOT_HOME/fail-target" ] || exit 23
"#,
  );
  fs::write(scripts.join("switch/interface.sh"), "INTERFACE=legacy-two-line-interface\n").unwrap();
  world.git(&world.clone, &["add", "scripts"]);
  world.git(&world.clone, &["commit", "-qm", "legacy interface"]);
  let target = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(&world.clone, &["checkout", "-q", &world.old_sha]);
  let release = world.releases.join(&target);
  fs::create_dir(&release).unwrap();
  write_executable(
    &release.join("charliebot"),
    "#!/usr/bin/env bash\nprintf '18498\\nfixture-key\\n'\n",
  );
  let temp = world.sandbox.dir("switch-temp");
  world.env.insert("TMPDIR".to_owned(), temp.display().to_string());

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(
    fs::read_to_string(world.home.join("used-interface")).unwrap(),
    "legacy-two-line-interface\n"
  );
  assert_eq!(fs::read_dir(&temp).unwrap().count(), 0, "the exported tree must be removed");
  assert!(fs::read_dir(&world.clone).unwrap().all(|entry| {
    !entry.unwrap().file_name().to_string_lossy().starts_with(".charliebot-switch-")
  }));

  fs::write(world.home.join("fail-target"), "").unwrap();
  let failed = world.switch(&["rust", &target]);
  assert_eq!(failed.code, 23, "{}", world.report(&failed));
  assert_eq!(
    fs::read_dir(temp).unwrap().count(),
    0,
    "a failed target must remove the exported tree"
  );
  assert!(fs::read_dir(&world.clone).unwrap().all(|entry| {
    !entry.unwrap().file_name().to_string_lossy().starts_with(".charliebot-switch-")
  }));
}

#[test]
#[ignore = "integration"]
fn detached_entry_refuses_the_runtime_scripts() {
  let world = World::new();
  let log = world.logs.join("detached.log");
  let run = world.switch(&["rust", &world.rust_sha, "--detached", log.to_str().unwrap()]);
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(!log.exists(), "the detached switch must not run from the runtime checkout");
}

/// The last release whose runtime switch helper read the home's config as two lines, the port and the access key.
/// Its switch script is the one that ran the 2026-12-05 release, read from this repository's history.
const E2FE661EA: &str = "e2fe661ea19a625aaaa9fda57e02e9a89acb3ed0";

/// The tree `e2fe661ea:scripts`. A build host's synced tree has no history, and `dev/remote-run/base-commit.sh` ships
/// this tree to it in place of the commit.
const E2FE661EA_SCRIPTS_TREE: &str = "e1a7311b070773ef74a40a1d060256fe1e410e73";

/// The `charliebot` of a release that predates 1340c6a2a: `home-helper config` prints the port and then the access key,
/// two lines. Every other subcommand is the fake the switch tests use for the release's helper.
const TWO_LINE_HELPER: &str = r#"real="$(dirname "$0")/charliebot-real"
if [ "$1 $2 $3" = "switch-helper home-helper config" ]; then
  port="$("$real" "$@")" || exit $?
  "$real" switch-helper home-helper access-key "$4" "$(dirname "$0")/access-key.$$" || exit $?
  printf '%s\n%s\n' "$port" "$(cat "$(dirname "$0")/access-key.$$")"
  rm -f "$(dirname "$0")/access-key.$$"
  exit 0
fi
exec "$real" "$@"
"#;

/// Makes the runtime clone's `scripts/` the tree of `rev` in this repository, the real switch scripts of that commit,
/// and commits it on the clone. The release `current` names becomes that commit's release, with the two-line helper
/// when `rev` is E2FE661EA. Returns the commit, which the clone and `current` now name.
fn adopt_real_scripts(world: &mut World, rev: &str) -> String {
  let archive = world.sandbox.root().join("real-scripts.tar");
  let mut probe = harness::command("git", &world.env);
  probe.current_dir(harness::repo_root()).args(["cat-file", "-e", &format!("{rev}^{{tree}}")]);
  let has_rev = harness::run(&mut probe).code == 0;
  let mut export = harness::command("git", &world.env);
  export.current_dir(harness::repo_root()).args(["archive", "--format=tar", "-o"]).arg(&archive);
  if !has_rev && rev == E2FE661EA {
    export.args(["--prefix=scripts/", E2FE661EA_SCRIPTS_TREE]);
  } else {
    export.args([rev, "scripts"]);
  }
  let export = harness::run(&mut export);
  assert_eq!(export.code, 0, "{}", export.describe());
  fs::remove_dir_all(world.clone.join("scripts")).unwrap();
  let mut extract = harness::command("tar", &world.env);
  extract.arg("-xf").arg(&archive).arg("-C").arg(&world.clone);
  let extract = harness::run(&mut extract);
  assert_eq!(extract.code, 0, "{}", extract.describe());
  world.git(&world.clone, &["add", "-A", "scripts"]);
  world.git(
    &world.clone,
    &["-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", rev],
  );
  let sha = world.git(&world.clone, &["rev-parse", "HEAD"]);
  // The installed agents slice is this revision's unit file, as a host running that release has it.
  fs::copy(
    world.clone.join("scripts/systemd/charliebot-agents.slice"),
    world.user_units().join("charliebot-agents.slice"),
  )
  .unwrap();
  let release = world.releases.join(&sha);
  install_release(&world.releases, &sha);
  if rev == E2FE661EA {
    charliebot_shell_harness::copy_file(
      &release.join("charliebot"),
      &release.join("charliebot-real"),
    );
    replace_charliebot(&release, TWO_LINE_HELPER);
  }
  fs::remove_file(world.releases.join("current")).unwrap();
  symlink(&sha, world.releases.join("current")).unwrap();
  world.old_sha = sha.clone();
  sha
}

/// Runs the current checkout's switch entry with `world.clone` as the runtime checkout. The production entry exports
/// the target scripts tree and removes it and its checkout link when the switch ends.
fn switch_from_runtime_entry(world: &mut World, target: &str) -> Run {
  let temp = world.sandbox.dir("switch-temp");
  world.env.insert("TMPDIR".to_owned(), temp.display().to_string());
  world.env.insert("CHARLIEBOT_REPO_ROOT".to_owned(), world.clone.display().to_string());
  let mut command = harness::command("bash", &world.env);
  command.arg(harness::repo_root().join("scripts/switch-server.sh")).args(["rust", target]);
  let run = harness::run(&mut command);
  assert_eq!(fs::read_dir(&temp).unwrap().count(), 0, "the exported tree must be removed");
  assert!(fs::read_dir(&world.clone).unwrap().all(|entry| {
    !entry.unwrap().file_name().to_string_lossy().starts_with(".charliebot-switch-")
  }));
  run
}

fn clone_head(world: &World) -> String {
  world.git(&world.clone, &["rev-parse", "HEAD"])
}

#[test]
#[ignore = "integration"]
fn real_e2fe661ea_clone_switches_forward_by_the_target_tree() {
  let mut world = World::new();
  let old = adopt_real_scripts(&mut world, E2FE661EA);
  let pane = world.start_pane();
  world.start_server(&pane);
  let target = world.new_sha.clone();

  // Reproduce the old runtime entry first: e2fe661ea parses the target helper's one-line config as port + key and
  // refuses before changing the serving release. The checkout's current entry must then run the target scripts tree.
  let legacy_temp = world.sandbox.dir("legacy-switch-temp");
  world.env.insert("TMPDIR".to_owned(), legacy_temp.display().to_string());
  let legacy = world.switch(&["rust", &target]);
  let legacy_report = world.report(&legacy);
  assert_ne!(
    legacy.code, 0,
    "the old runtime entry should reject the one-line helper config: {legacy_report}"
  );
  assert!(legacy_report.contains("no charliebot.access_key"), "{legacy_report}");
  assert!(world.serves_release(&old), "{legacy_report}");
  assert_eq!(clone_head(&world), old);
  assert_eq!(
    fs::read_dir(&legacy_temp).unwrap().count(),
    0,
    "the old switch must clean its work directory"
  );

  let run = switch_from_runtime_entry(&mut world, &target);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(world.serves_release(&target), "{}", world.report(&run));
  assert_eq!(clone_head(&world), target);
  assert_ne!(target, old);
  // The serving release says 100 and the target says 20: the forward switch installs the target's weight.
  assert_eq!(cpu_weight_of(&slice_at(&world, &old)), "100");
  assert_eq!(cpu_weight_of(&slice_at(&world, &target)), "20");
  assert_eq!(cpu_weight_of(&installed_slice_text(&world)), "20", "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn real_e2fe661ea_is_the_switch_back_when_the_forward_switch_fails_after_ready() {
  let mut world = World::new();
  let old = adopt_real_scripts(&mut world, E2FE661EA);
  world.env.insert("CHARLIEBOT_SWITCH_DELEGATION_WAIT_S".to_string(), "2".to_string());
  let pane = world.start_pane();
  world.start_server(&pane);
  let target = world.new_sha.clone();
  write_behavior(
    &world.releases.join(&target),
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(SPAWN_ERROR)),
    ],
  );
  // The old script's preflight runs the target checkout's launcher and systemd adapter. The launcher now owns the new
  // release-root derivation, so it is the only expected difference from e2fe661ea; the adapter and slice units still
  // come from the checkout being tested.
  let changed_launcher = world
    .git(&world.clone, &["diff", "--name-only", &old, &target, "--", "scripts/start-server.sh"]);
  assert_eq!(changed_launcher, "scripts/start-server.sh");
  let changed_systemd_adapter = world
    .git(&world.clone, &["diff", "--name-only", &old, &target, "--", "scripts/systemd-user.sh"]);
  assert_eq!(changed_systemd_adapter, "");

  let run = switch_from_runtime_entry(&mut world, &target);

  let report = world.report(&run);
  assert_eq!(run.code, 2, "{report}");
  assert!(report.contains("switch back: the delegation check failed"), "{report}");
  // The preflight line names the release its script ran for and the commit the clone held: only a preflight of the old
  // script, run for e2fe661ea, prints this line during a switch back.
  assert!(report.contains(&format!("-> rust {old}; clone at {target}")), "{report}");
  assert!(
    report.contains(&format!("switched back: rust {old} serves port {}", world.port)),
    "{report}"
  );
  assert!(world.serves_release(&old), "{report}");
  assert_eq!(clone_head(&world), old);
}

#[test]
#[ignore = "integration"]
fn real_e2fe661ea_is_the_manual_switch_back_from_the_target_tree() {
  let mut world = World::new();
  let old = adopt_real_scripts(&mut world, E2FE661EA);
  let pane = world.start_pane();
  world.start_server(&pane);
  let target = world.new_sha.clone();
  let forward = switch_from_runtime_entry(&mut world, &target);
  assert_eq!(forward.code, 0, "{}", world.report(&forward));
  assert_eq!(cpu_weight_of(&installed_slice_text(&world)), "20", "{}", world.report(&forward));

  let back = switch_from_runtime_entry(&mut world, &old);

  assert_eq!(back.code, 0, "{}", world.report(&back));
  assert!(world.serves_release(&old), "{}", world.report(&back));
  assert_eq!(clone_head(&world), old);
  // The switch back installs the serving release's weight: 20 becomes 100 again.
  assert_eq!(
    cpu_weight_of(&installed_slice_text(&world)),
    cpu_weight_of(&slice_at(&world, &old)),
    "{}",
    world.report(&back)
  );
}
