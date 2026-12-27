//! The sweep's time shares and the closed-roots cut, checked with the shell functions that decide them. Each test gives
//! the clock as a number, so nothing waits: the shares are arithmetic over the start, the read's end and the budget end.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use base64::Engine as _;
use charliebot_shell_harness as harness;

/// Runs `script` under bash in `dir`, with `dev/remote-run`'s sweep modules sourced and `stub_dir` first on PATH.
/// The script gets the scripts directory as `$scripts`.
fn run_sweep_shell(script: &str, dir: &Path, stub_dir: &Path) -> Output {
  let scripts = harness::repo_root().join("dev/remote-run");
  let path = format!("{}:{}", stub_dir.display(), std::env::var("PATH").expect("PATH is set"));
  let prelude = "set -eu\nscripts=$1\nsource \"$scripts/sweep-shares.sh\"\nsource \"$scripts/closed-trees.sh\"\n";
  let output = Command::new("bash")
    .arg("-c")
    .arg(format!("{prelude}{script}"))
    .arg("bash")
    .arg(&scripts)
    .current_dir(dir)
    .env("PATH", path)
    .output()
    .expect("bash runs");
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  output
}

/// A directory with a `charliebot` stub that ends with the status timeout(1) gives when its limit ends the command.
/// The closed-roots read is then cut at its limit, and the test never waits for one.
fn stub_charliebot_at_the_limit(dir: &Path) -> PathBuf {
  let stub_dir = dir.join("stubs");
  fs::create_dir(&stub_dir).expect("the stub directory");
  let stub = stub_dir.join("charliebot");
  fs::write(&stub, "#!/bin/sh\nexit 124\n").expect("the stub");
  fs::set_permissions(&stub, Permissions::from_mode(0o755)).expect("the stub is executable");
  stub_dir
}

/// A closed-roots read that reaches its limit is cut short: no root is known closed, so the run removes no tree as
/// closed. The shares of the listing, the trees and the room still leave each of them time after the read's end. The
/// read ends at its limit on a set clock, and the control shows that the same tree is a closed one when the read answers.
#[test]
fn a_closed_read_cut_at_its_limit_leaves_its_shares_time_and_removes_no_tree_as_closed() {
  let dir = tempfile::tempdir().expect("a work directory");
  let stub_dir = stub_charliebot_at_the_limit(dir.path());
  let local_root = dir.path().join("local-root");
  fs::create_dir(&local_root).expect("the local root");
  let record = format!("host=build-a\nroot={}\n", local_root.display());
  let encoded = base64::engine::general_purpose::STANDARD.encode(record);
  fs::write(dir.path().join("state"), format!("D build-tree\nO build-tree 1000 {encoded}\n"))
    .expect("the state");
  fs::write(dir.path().join("closed-control"), format!("{}\n", local_root.display()))
    .expect("the control roots");

  let output = run_sweep_shell(
    r#"
REMOTE_RUN_SWEEP_BUDGET_SECS=570
budget_end=$((1000 + REMOTE_RUN_SWEEP_BUDGET_SECS))
remote_run_read_closed_roots
read_end=$((1000 + REMOTE_RUN_CLOSED_READ_LIMIT_SECS))
printf 'cut=%s\n' "$REMOTE_RUN_CLOSED_CUT"
printf 'limit=%s\n' "$REMOTE_RUN_CLOSED_READ_LIMIT_SECS"
printf 'roots=%s\n' "$REMOTE_RUN_CLOSED_ROOTS"
list_end=$(sweep_share_end "$read_end" "$budget_end" 40)
tree_end=$(sweep_share_end "$read_end" "$budget_end" 70)
printf 'list=%s\n' $((list_end - read_end))
printf 'trees=%s\n' $((tree_end - list_end))
printf 'room=%s\n' "$(sweep_room_share "$budget_end" "$tree_end" 2)"
printf '%s' "$REMOTE_RUN_CLOSED_ROOTS" > closed
perl "$scripts/sweep-plan.pl" plan --caller build-a --now 1500 --retention 3 --state state --closed closed > plan
perl "$scripts/sweep-plan.pl" plan --caller build-a --now 1500 --retention 3 --state state \
  --closed closed-control > plan-control
printf 'plan=%s\n' "$(cut -f5,6 plan)"
printf 'control=%s\n' "$(cut -f5,6 plan-control)"
"#,
    dir.path(),
    &stub_dir,
  );

  assert_eq!(
    String::from_utf8_lossy(&output.stdout),
    "cut=1\nlimit=240\nroots=\nlist=132\ntrees=99\nroom=49\nplan=-\t0\ncontrol=closed\t1\n",
  );
  assert!(
    String::from_utf8_lossy(&output.stderr).contains("reached its 240 s limit"),
    "{}",
    String::from_utf8_lossy(&output.stderr)
  );
}

/// A closed-roots read never outlasts the sweep: a budget shorter than the read's limit is the read's limit.
#[test]
fn a_closed_read_never_outlasts_a_shorter_sweep_budget() {
  let dir = tempfile::tempdir().expect("a work directory");
  let stub_dir = stub_charliebot_at_the_limit(dir.path());

  let output = run_sweep_shell(
    r#"
REMOTE_RUN_SWEEP_BUDGET_SECS=100
remote_run_read_closed_roots
printf 'cut=%s\n' "$REMOTE_RUN_CLOSED_CUT"
"#,
    dir.path(),
    &stub_dir,
  );

  assert_eq!(String::from_utf8_lossy(&output.stdout), "cut=1\n");
  assert!(
    String::from_utf8_lossy(&output.stderr).contains("reached its 100 s limit"),
    "{}",
    String::from_utf8_lossy(&output.stderr)
  );
}

/// A first host that uses up its room part leaves the next host its part: each host gets the time left divided by the
/// hosts still to do, so the second host's part is the time its first host left.
#[test]
fn a_host_that_uses_up_its_room_part_leaves_the_next_host_its_part() {
  let dir = tempfile::tempdir().expect("a work directory");

  let output = run_sweep_shell(
    r#"
budget_end=1570
first=$(sweep_room_share "$budget_end" 1400 2)
second=$(sweep_room_share "$budget_end" $((1400 + first)) 1)
printf 'first=%s\nsecond=%s\nended=%s\n' "$first" "$second" "$(sweep_room_share "$budget_end" 1600 2)"
"#,
    dir.path(),
    dir.path(),
  );

  assert_eq!(String::from_utf8_lossy(&output.stdout), "first=85\nsecond=85\nended=0\n");
}
