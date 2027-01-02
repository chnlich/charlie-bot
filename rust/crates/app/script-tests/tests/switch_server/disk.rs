//! The switch's disk preflight (scripts/switch-server.sh) waits a bounded time for a quiet root disk. Its error
//! names the heaviest readers.
//!
//! The tests inject the disk-rate sampler by replacing `disk_read_rate_mb`. They read their cgroup and process
//! accounting from the world's fake cgroup and proc roots, so no test depends on the live disk.

use std::fs;
use std::path::{Path, PathBuf};

use super::backup::FakeBackup;
use super::sweep::FakeSweep;
use super::world::{self, World};
use super::{drain_line, resume_line};

/// A sampler that answers each sample from `rates`, in order, and repeats the last value.
fn sequence_sampler(world: &World, rates: &[u64]) -> String {
  let counter = world.root().join("disk-samples");
  let values = rates.iter().map(|rate| rate.to_string()).collect::<Vec<_>>().join(" ");
  format!(
    r#"disk_read_rate_mb() {{
  [ "$OLD_STOPPED" = 0 ] || return 1
  [ -z "$HOLDER_PID" ] || return 1
  local n=0
  [ -f {counter} ] && n=$(cat {counter})
  n=$((n + 1))
  echo "$n" > {counter}
  local value=0 index=1
  for value in {values}; do
    [ "$index" -ge "$n" ] && break
    index=$((index + 1))
  done
  echo "$value"
}}
"#,
    counter = world::quote(&counter),
  )
}

/// Stub that records every walk of the read tables in the file `walks`: the gate's quiet path must take no walk.
fn walk_probe(world: &World) -> (PathBuf, String) {
  let walks = world.root().join("walks");
  let stub = format!(
    r#"session_rbytes_table() {{ printf 'walk\n' >> {walks}; }}
process_io_table() {{ printf 'walk\n' >> {walks}; }}
"#,
    walks = world::quote(&walks),
  );
  (walks, stub)
}

#[test]
#[ignore = "integration"]
fn test_disk_preflight_proceeds_at_once_on_a_quiet_disk() {
  let world = World::new();
  let (walks, probe) = walk_probe(&world);
  let prepend = format!("{probe}disk_read_rate_mb() {{ echo 3; }}\n");
  let run = world.stubbed_preflight_with(
    &format!("rust {}", world.rust_sha),
    "rust",
    &world.rust_sha,
    &prepend,
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let quiet = "root disk read 3 MB/s over 0s, at or below 40 MB/s; proceeding";
  assert!(run.stdout.contains(quiet), "{}", world.report(&run));
  assert!(!run.stdout.contains("waiting for the root disk"), "{}", world.report(&run));
  assert!(!walks.exists(), "{}", world.report(&run));
  assert!(run.stdout.contains("preflight passed:"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_disk_preflight_proceeds_after_a_busy_disk_falls_under_the_threshold() {
  let mut world = World::new();
  world.allow_slow_disk_waits();
  let (walks, probe) = walk_probe(&world);
  let prepend = format!("{probe}{}", sequence_sampler(&world, &[100, 5]));
  let run = world.stubbed_preflight_with(
    &format!("rust {}", world.rust_sha),
    "rust",
    &world.rust_sha,
    &prepend,
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let waiting = "waiting for the root disk: 100 MB/s read over 0s, above 40 MB/s; up to 60s";
  assert!(run.stdout.contains(waiting), "{}", world.report(&run));
  let quiet = "root disk read 5 MB/s over 0s, at or below 40 MB/s; proceeding";
  assert!(run.stdout.contains(quiet), "{}", world.report(&run));
  assert!(!run.stdout.contains("heaviest"), "{}", world.report(&run));
  assert!(!walks.exists(), "{}", world.report(&run));
  assert!(run.stdout.contains("preflight passed:"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_disk_preflight_times_out_and_names_the_heaviest_cgroup_and_process() {
  let mut world = World::new();
  world.write_session_cgroup("charliebot-sess-aaaa", 1000);
  world.write_process(1234, "grep", 5000);
  let io_stat = world.cgroups.join("charliebot-sess-aaaa/io.stat");
  let process_io = world.proc.join("1234/io");
  // The report's window is the gate's last sample, taken after the walks. The sampler therefore advances both
  // counters on every call: the window's after snapshot sees one more increment than its before snapshot.
  let counter = world.root().join("disk-samples");
  let sampler = format!(
    r#"disk_read_rate_mb() {{
  local n=0
  [ -f {counter} ] && n=$(cat {counter})
  n=$((n + 1))
  echo "$n" > {counter}
  printf '8:0 rbytes=%d wbytes=0 rios=2 wios=0 dbytes=0 dios=0\n' $((2000 + 1000 * n)) > {io_stat}
  printf 'read_bytes: %d\n' $((5000 + 4000 * n)) > {process_io}
  echo 100
}}
"#,
    counter = world::quote(&counter),
    io_stat = world::quote(&io_stat),
    process_io = world::quote(&process_io),
  );
  world.env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "0".to_string());

  let run = world.stubbed_preflight_with(
    &format!("rust {}", world.rust_sha),
    "rust",
    &world.rust_sha,
    &sampler,
  );

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let logged = world.report(&run);
  assert!(logged.contains("waiting for the root disk: 100 MB/s"), "{logged}");
  assert!(
    logged.contains("preflight failed: the root disk read stayed above 40 MB/s within 0s"),
    "{logged}"
  );
  assert!(logged.contains("cgroup charliebot-sess-aaaa 1000 bytes (io.stat)"), "{logged}");
  assert!(logged.contains("process 1234 (grep) 4000 bytes"), "{logged}");
  // The switch's own log is its stdout; the prior switch's seeded record holds a stop line of its own.
  assert!(!run.stdout.contains("stopping the old server"), "{logged}");
  // The report sampled one window of its own after the wait ran out.
  assert_eq!(fs::read_to_string(&counter).expect("the sample count").trim(), "2", "{logged}");
}

#[test]
#[ignore = "integration"]
fn test_session_rbytes_table_names_a_missing_io_stat_and_reads_proc_instead() {
  let world = World::new();
  let pid = 4321;
  world.write_session_cgroup_without_io("charliebot-sess-bbbb", "cpu memory pids", &[pid]);
  world.write_process(pid, "rg", 777);

  let run = world.disk_command("session_rbytes_table");

  assert_eq!(run.code, 1, "{}", run.describe());
  let io_stat = world.cgroups.join("charliebot-sess-bbbb/io.stat");
  let row = format!(
    "charliebot-sess-bbbb\tproc\t777\tio.stat missing: {}; cgroup.controllers reads: cpu memory pids",
    io_stat.display()
  );
  assert!(run.stdout.contains(&row), "{}", run.describe());
  assert!(!run.stdout.contains("charliebot-sess-bbbb\tio.stat\t0"), "{}", run.describe());
}

/// A sampler's exit code reaches the preflight: a sampler that cannot read the disk fails it instead of waiting.
#[test]
#[ignore = "integration"]
fn test_disk_preflight_fails_when_the_sampler_cannot_read_the_disk() {
  let world = World::new();
  let run = world.stubbed_preflight_with(
    &format!("rust {}", world.rust_sha),
    "rust",
    &world.rust_sha,
    "disk_read_rate_mb() { return 1; }\n",
  );

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("cannot read the root disk's read rate"), "{}", world.report(&run));
  assert!(!run.stdout.contains("preflight passed:"), "{}", world.report(&run));
}

/// The root disk resolved for a fake diskstats table with `/` mounted on the device `root_dev`.
fn resolved_root_disk(world: &mut World, diskstats: &str, root_dev: &str) -> String {
  let diskstats_path = world.root().join("root-disk-diskstats");
  let mountinfo_path = world.root().join("root-disk-mountinfo");
  fs::write(&diskstats_path, diskstats).expect("the fake diskstats");
  fs::write(
    &mountinfo_path,
    format!("28 1 {root_dev} / / rw,relatime shared:1 - ext4 /dev/root rw\n"),
  )
  .expect("the fake mountinfo");
  world.env.insert("CHARLIEBOT_SWITCH_DISKSTATS".to_string(), diskstats_path.display().to_string());
  world.env.insert("CHARLIEBOT_SWITCH_MOUNTINFO".to_string(), mountinfo_path.display().to_string());
  let run = world.disk_command("root_disk_name");
  assert_eq!(run.code, 0, "{}", world.report(&run));
  run.stdout.trim().to_string()
}

/// Linux names the partitions of a disk whose name ends in a digit "<disk>p<N>", so partition 10 of sda is a partition
/// of sda, not of sda1. The root disk is the disk that holds the root partition, whatever the partition's number.
#[test]
#[ignore = "integration"]
fn test_root_disk_resolves_a_partition_numbered_above_nine_to_its_own_disk() {
  let mut world = World::new();
  assert_eq!(resolved_root_disk(&mut world, "8 0 sda\n8 1 sda1\n8 10 sda10\n", "8:10"), "sda");
  assert_eq!(
    resolved_root_disk(&mut world, "259 0 nvme0n1\n259 1 nvme0n1p1\n259 12 nvme0n1p12\n", "259:12"),
    "nvme0n1"
  );
}

/// A process that starts inside the report's sample window read its bytes inside that window, so the timeout report
/// names it. The window is the gate's last sample, taken after the timeout, so the sampler starts the process on its
/// second call.
#[test]
#[ignore = "integration"]
fn test_disk_preflight_names_a_process_that_started_inside_the_last_sample() {
  let mut world = World::new();
  // A process that was already running gives the before snapshot a baseline, as every real host has.
  world.write_process(1000, "bash", 100);
  let process = world.proc.join("5555");
  let counter = world.root().join("disk-samples");
  let sampler = format!(
    r#"disk_read_rate_mb() {{
  local n=0
  [ -f {counter} ] && n=$(cat {counter})
  n=$((n + 1))
  echo "$n" > {counter}
  if [ "$n" -ge 2 ]; then
    mkdir -p {process}
    printf 'rg\n' > {comm}
    printf 'read_bytes: 6000\n' > {io}
  fi
  echo 100
}}
"#,
    counter = world::quote(&counter),
    process = world::quote(&process),
    comm = world::quote(&process.join("comm")),
    io = world::quote(&process.join("io")),
  );
  world.env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "0".to_string());

  let run = world.stubbed_preflight_with(
    &format!("rust {}", world.rust_sha),
    "rust",
    &world.rust_sha,
    &sampler,
  );

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let logged = world.report(&run);
  assert!(logged.contains("process 5555 (rg) 6000 bytes"), "{logged}");
}

/// A cgroup root that cannot be listed is a failed read, not a switch with no sessions.
#[test]
#[ignore = "integration"]
fn test_session_rbytes_table_fails_when_the_cgroup_root_is_missing() {
  let mut world = World::new();
  let missing = world.root().join("no-cgroup-root");
  world.env.insert("CHARLIEBOT_SWITCH_CGROUP_ROOT".to_string(), missing.display().to_string());

  let run = world.disk_command("session_rbytes_table");

  assert_eq!(run.code, 1, "{}", run.describe());
  let row = format!(
    "unavailable\tunavailable\t-\tcannot list the session cgroups under {}",
    missing.display()
  );
  assert!(run.stdout.contains(&row), "{}", run.describe());
}

// ---- the last sample before the old server stops ------------------------------------------------------------------

/// The fake io-pressure file the pre-stop sample reads, under the world's proc root.
fn write_io_pressure(world: &World, some_avg60: u32) {
  let dir = world.proc.join("pressure");
  fs::create_dir_all(&dir).expect("the pressure directory");
  let text = format!(
    "some avg10=0.00 avg60={some_avg60}.00 avg300=0.00 total=0\n\
     full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
  );
  fs::write(dir.join("io"), text).expect("the fake pressure.io");
}

/// The first sample passes. The second must hold the stop until the third sample clears.
#[test]
#[ignore = "integration"]
fn test_busy_disk_after_preflight_holds_the_stop() {
  let mut world = World::new();
  world.allow_slow_disk_waits();
  world.seed_live_run("run-rate", Some("claude-opus"));
  world.record_outcome("run-rate", "success");
  world.disk_stub = sequence_sampler(&world, &[3, 100, 5]);
  world.disk_stub.push_str("wait_for_quiet_disk || exit 9\n");
  // A call that has ended does not hold the stop.
  write_server_log(&world, "x talk_relay_opened\nx talk_relay_closed\n");
  let run = world.switch_forward(world.live[0].id(), &drain_line("run-rate"), ":");
  assert_eq!(run.code, 0, "{}", world.report(&run));
  // The sample after the wait's read pass is the last one.
  assert_eq!(fs::read_to_string(world.root().join("disk-samples")).unwrap().trim(), "4");
}

#[test]
#[ignore = "integration"]
fn test_pressure_at_the_limit_after_a_quiet_sample_leaves_the_server_running() {
  let mut world = World::new();
  world.seed_live_run("run-pressure", Some("claude-opus"));
  write_io_pressure(&world, 25);
  world.env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "0".to_string());
  world.disk_stub = sequence_sampler(&world, &[3]);
  world.disk_stub.push_str("wait_for_quiet_disk || exit 9\n");
  let run = world.switch_forward(world.live[0].id(), &drain_line("run-pressure"), ":");
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(world.live[0].try_wait().unwrap().is_none(), "{}", world.report(&run));
  assert!(world.systemctl_records().is_empty());
  assert_eq!(fs::read_to_string(world.root().join("disk-samples")).unwrap().trim(), "3");

  // The refused switch stopped nothing, so check A still reads the switch before it: its own record lists live runs
  // that no new server reattached.
  let logs = world.root().join("refused-logs");
  fs::create_dir_all(&logs).expect("the log directory");
  let passed = "switch: preflight passed: fixture\n";
  let moved = logs.join("switch_20260101_000000.log");
  fs::write(&moved, passed).expect("the earlier switch record");
  let refused = format!("{passed}{}", run.stdout);
  fs::write(logs.join("switch_20260102_000000.log"), refused).expect("the refused switch record");
  let prior = world.disk_command(&format!("LOG_DIR='{}'; prior_switch_log", logs.display()));
  assert_eq!(prior.stdout.trim(), moved.display().to_string(), "{}", prior.describe());
}

#[test]
#[ignore = "integration"]
fn test_last_disk_refusal_omits_the_pass_line() {
  let mut world = World::new();
  write_io_pressure(&world, 25);
  world.env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "0".to_string());
  let run = world.stubbed_preflight_flags(
    &format!("rust {}", world.rust_sha),
    "rust",
    &world.rust_sha,
    "disk_read_rate_mb() { echo 3; }\nrun_detached\nexit $?\n",
    &["--detached", world.logs.join("switch_test.log").to_str().unwrap()],
  );
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("disk check failed before the stop"), "{}", world.report(&run));
  assert!(!run.stdout.contains("switch: preflight passed: "), "{}", world.report(&run));
}

// ---- the reading after the second read of the live runs -----------------------------------------------------------

/// Stubs for a disk whose pressure turns high during the second read: `disk_read_rate_mb` answers a quiet rate and
/// runs `in_wait` for every sample taken after that read. The exit trap logs whether the old server still runs.
fn pressure_after_the_read(in_wait: &str) -> String {
  format!(
    r#"set_pressure() {{ printf 'some avg60=%s\n' "$1" > "$PROC_ROOT/pressure/io"; }}
eval "$(declare -f record_live_runs | sed '1s/^record_live_runs/real_record_live_runs/')"
READS=0
record_live_runs() {{
  real_record_live_runs || return 1
  READS=$((READS + 1))
  [ "$READS" != 1 ] || set_pressure 30
}}
disk_read_rate_mb() {{
  if [ "$READS" -ge 1 ]; then
    {in_wait}
  fi
  echo 3
}}
trap 'kill -0 "$LISTENER_PID" && echo "old server alive"; kill "$LISTENER_PID"' EXIT
"#
  )
}

#[test]
#[ignore = "integration"]
fn test_pressure_after_the_second_read_waits_and_reads_the_runs_again() {
  let mut world = World::new();
  world.allow_slow_disk_waits();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  write_io_pressure(&world, 10);
  // The run starts during the second wait.
  world.disk_stub = pressure_after_the_read(
    r#"mkdir -p "$GAP_DIR" && cp "$GAP_RECORD" "$GAP_DIR/metadata.json"; set_pressure 10"#,
  );
  world.disk_stub.push_str("prewarm_checkpoints() { log \"read pass ${1:-first}\"; }\n");
  let launch = format!("{}\n{}\n", resume_line("run-first"), resume_line("run-gap"));

  let run = world.switch_forward_with_disk_run("run-gap", &gap_record, &launch);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.switch_logs_text();
  let held = log.find("io pressure some avg60 30 after the live runs were read").expect("the hold");
  let read = log.find("read pass again").expect("the read pass after the wait");
  let added = log.find("re-scan added live run run-gap").expect("the second read");
  let stop = log.find("stopping the old server").expect("the stop");
  assert!(held < read && read < added && added < stop, "{log}");
  let runs = fs::read_to_string(world.logs.join("switch_test.runs")).expect("the runs file");
  let recorded: Vec<&str> = runs.lines().filter_map(|line| line.split('\t').nth(2)).collect();
  assert_eq!(recorded, ["run-first", "run-gap"], "{log}");
}

#[test]
#[ignore = "integration"]
fn test_pressure_that_stays_high_after_the_second_read_refuses_at_the_shared_bound() {
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  write_io_pressure(&world, 10);
  world.env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "1".to_string());
  world.disk_stub = pressure_after_the_read(":");

  let run = world.switch_forward_with_disk_run("run-gap", &gap_record, "");

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let log_path = world.logs.join("switch_test.log");
  let log = fs::read_to_string(&log_path).expect("the switch's log");
  assert!(log.contains("the root disk stayed busy for 1s"), "{log}");
  assert!(log.contains("old server alive"), "{log}");
  assert!(!log.contains("stopping the old server"), "{log}");
  assert!(!log.contains("listener handoff"), "{log}");
  assert!(!log.contains("switch: preflight passed: "), "{log}");
  assert_eq!(follower_reads(&world, &log_path), "the root disk stayed busy", "{log}");
}

/// What the follower's own `host_refusal` reads in the switch log at `log`.
pub(super) fn follower_reads(world: &World, log: &Path) -> String {
  let scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../scripts");
  let read = world.disk_command(&format!(
    ". {} && . {} && eval \"$(sed -n '/^host_refusal()/,/^}}/p' {})\" && SWITCH_LOG={} host_refusal",
    world::quote(&scripts.join("switch/talk-open.sh")),
    world::quote(&scripts.join("switch/backup-alive.sh")),
    world::quote(&scripts.join("release-follow.sh")),
    world::quote(log),
  ));
  assert_eq!(read.code, 0, "{}", read.describe());
  read.stdout.trim().to_string()
}

fn write_server_log(world: &World, text: &str) {
  fs::write(world.logs.join("server-latest.log"), text).expect("the server log");
}

/// The call opens during the second read of the live runs, after every check of the preflight.
#[test]
#[ignore = "integration"]
fn test_a_voice_call_opened_after_the_switch_started_refuses_the_stop() {
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  write_io_pressure(&world, 10);
  write_server_log(&world, "");
  world.disk_stub =
    r#"eval "$(declare -f record_live_runs | sed '1s/^record_live_runs/real_record_live_runs/')"
record_live_runs() {
  real_record_live_runs && echo "x talk_relay_opened" >> "$LOG_DIR/server-latest.log"
}
disk_read_rate_mb() { echo 3; }
trap 'kill -0 "$LISTENER_PID" && echo "old server alive"; kill "$LISTENER_PID"' EXIT
"#
    .to_string();
  let current = fs::read_link(world.releases.join("current")).expect("the current link");

  let run = world.switch_forward_with_disk_run("run-gap", &gap_record, "");

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let log_path = world.logs.join("switch_test.log");
  let log = fs::read_to_string(&log_path).expect("the switch's log");
  assert!(log.contains("old server alive"), "{log}");
  assert!(!log.contains("stopping the old server"), "{log}");
  assert!(!log.contains("switch: preflight passed: "), "{log}");
  assert_eq!(fs::read_link(world.releases.join("current")).unwrap(), current, "{log}");
  assert_eq!(world.git(&world.clone, &["rev-parse", "HEAD"]).trim(), world.old_sha, "{log}");
  assert_eq!(follower_reads(&world, &log_path), "a voice call is open", "{log}");
}

/// The backup starts during the second read of the live runs, after every check of the preflight.
#[test]
#[ignore = "integration"]
fn test_a_backup_started_after_the_switch_refuses_the_stop() {
  refuses_the_stop_for_a_restic_started_after_the_switch(r#"backup "$HOME_DIR""#);
}

#[test]
#[ignore = "integration"]
fn test_a_forget_started_after_the_switch_refuses_the_stop() {
  refuses_the_stop_for_a_restic_started_after_the_switch("forget --keep-daily 3 --prune");
}

/// A forget whose environment names no CHARLIEBOT_HOME is the default home's, $HOME/.charliebot.
#[test]
#[ignore = "integration"]
fn test_a_forget_without_charliebot_home_holds_only_the_default_home() {
  let world = World::new();
  let user_home = world.home.join("user");
  let default_home = user_home.join(".charliebot");
  let other_home = world.home.join("other");
  fs::create_dir_all(&default_home).expect("the default home");
  fs::create_dir_all(&other_home).expect("the other home");
  let _forget = FakeBackup::forget(&user_home, None);
  // A restore of the other home's snapshot, run by its server, holds nothing there.
  let _restore = FakeBackup::restore(&other_home);
  let scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../scripts");
  let alive = |home: &Path| {
    let run = world.disk_command(&format!(
      ". {} && backup_alive {}",
      world::quote(&scripts.join("switch/backup-alive.sh")),
      world::quote(home),
    ));
    run.code == 0
  };

  assert!(alive(&default_home));
  assert!(!alive(&other_home));
}

/// The probe runs inside the switch and the follower, so it leaves their stderr open for what they report later.
#[test]
#[ignore = "integration"]
fn test_the_sweep_probe_keeps_the_callers_stderr() {
  let world = World::new();
  let scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../scripts");
  let probe = || {
    let run = world.disk_command(&format!(
      ". {} && {{ sweep_alive {}; echo after-probe >&2; }}",
      world::quote(&scripts.join("switch/backup-alive.sh")),
      world::quote(&world.home),
    ));
    assert!(run.stderr.contains("after-probe"), "{}", run.describe());
  };

  let sweep = FakeSweep::start(&world.home);
  probe();
  // The sign file stays once its holder is gone, and the probe of the free file keeps stderr too.
  drop(sweep);
  probe();
}

fn refuses_the_stop_for_a_restic_started_after_the_switch(arguments: &str) {
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  write_io_pressure(&world, 10);
  // The fake backup waits in the builtin `read` on a pipe that never ends, so it holds no child and no output.
  world.disk_stub =
    r#"eval "$(declare -f record_live_runs | sed '1s/^record_live_runs/real_record_live_runs/')"
record_live_runs() {
  real_record_live_runs || return 1
  (CHARLIEBOT_HOME="$HOME_DIR" exec -a restic bash -c 'read -r -t 50 _ <> <(:)' -- ARGUMENTS > /dev/null 2>&1) &
  BACKUP_PID=$!
  until grep -qa '^restic' "/proc/$BACKUP_PID/cmdline"; do :; done
}
disk_read_rate_mb() { echo 3; }
trap 'kill "$BACKUP_PID"; kill -0 "$LISTENER_PID" && echo "old server alive"; kill "$LISTENER_PID"' EXIT
"#
    .replace("ARGUMENTS", arguments);

  let run = world.switch_forward_with_disk_run("run-gap", &gap_record, "");

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let log_path = world.logs.join("switch_test.log");
  let log = fs::read_to_string(&log_path).expect("the switch's log");
  assert!(log.contains("old server alive"), "{log}");
  assert!(!log.contains("stopping the old server"), "{log}");
  assert!(!log.contains("switch: preflight passed: "), "{log}");
  assert_eq!(follower_reads(&world, &log_path), "the backup of this home is running", "{log}");
}

/// A disk sweep holds its sign for its whole run, so a switch that starts while one runs refuses before the stop.
#[test]
#[ignore = "integration"]
fn test_a_running_disk_sweep_refuses_the_stop() {
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  write_io_pressure(&world, 10);
  let _sweep = FakeSweep::start(&world.home);
  world.disk_stub =
    r#"trap 'kill -0 "$LISTENER_PID" && echo "old server alive"; kill "$LISTENER_PID"' EXIT
disk_read_rate_mb() { echo 3; }
"#
    .to_string();

  let run = world.switch_forward_with_disk_run("run-gap", &gap_record, "");

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let log_path = world.logs.join("switch_test.log");
  let log = fs::read_to_string(&log_path).expect("the switch's log");
  assert!(log.contains("old server alive"), "{log}");
  assert!(!log.contains("stopping the old server"), "{log}");
  assert!(!log.contains("switch: preflight passed: "), "{log}");
  assert_eq!(
    follower_reads(&world, &log_path),
    "the disk sweep or session-file move of this home is running",
    "{log}"
  );
}

#[test]
#[ignore = "integration"]
fn test_a_switch_back_does_not_wait_for_high_pressure_an_open_call_a_backup_or_a_sweep() {
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  write_io_pressure(&world, 90);
  write_server_log(&world, "x talk_relay_opened\n");
  let _backup = FakeBackup::start(Path::new(&world.env["CHARLIEBOT_HOME"]));
  let _sweep = FakeSweep::start(&world.home);
  world.env.insert("CHARLIEBOT_SWITCH_BACK_RUN".to_string(), "1".to_string());
  let launch = format!("{}\n", resume_line("run-first"));

  let run = world.switch_forward_with_disk_run("run-gap", &gap_record, &launch);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.switch_logs_text();
  assert!(log.contains("stopping the old server"), "{log}");
  assert!(!log.contains("waits for the root disk"), "{log}");
  assert!(!log.contains("waiting for the root disk"), "{log}");
}
