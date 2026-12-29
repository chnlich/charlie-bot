//! The tests that an improve round's write boundary refuses. The `improve-round` profile drops this module
//! (`rust/.config/nextest.toml`). A new test that the boundary refuses goes here.

use super::*;

/// Race 2: a command arrives while the cleaner deletes its tree's build directory. The hook runs right after the removal,
/// with the owner lock and the tree's activity lock still held, and holds the cleaner there until the test has started
/// the command's check. The check waits for the owner lock, so the command passes its check and its claim only after
/// the removal, and then it runs in the tree, which the claim keeps.
#[test]
#[ignore = "integration"]
fn a_command_that_arrives_during_a_deletion_waits_and_then_succeeds() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let now = now_epoch();
  let local_root = sandbox.dir("local-a");
  let deleted = install_room_tree(&base, "tree-a", &local_root, now - 30 * 3600);
  install_room_tree(&base, "tree-c", &sandbox.dir("local-c"), now - 3600);
  let deleting = sandbox.root().join("deleting");
  let arrived = sandbox.root().join("arrived");
  let hook = sandbox.root().join("driver-hook.sh");
  fs::write(
    &hook,
    format!(
      "touch '{}'\nfor _ in $(seq 300); do [ -e '{}' ] && exit 0; sleep 0.1; done\n",
      deleting.display(),
      arrived.display()
    ),
  )
  .expect("write the driver hook");
  let env = room_env(&sandbox, &home, 45, 2, &hook);
  let cleaner = spawn_make_room(&env);
  let deadline = Instant::now() + Duration::from_secs(10);
  while !deleting.exists() {
    assert!(Instant::now() < deadline, "the cleaner never reached the deletion");
    thread::sleep(Duration::from_millis(50));
  }
  assert!(!deleted.exists(), "the build directory is still there during its deletion");

  let tree = base.join("trees/tree-a");
  let tree_text = tree.display().to_string();
  let encoded_root =
    base64::engine::general_purpose::STANDARD.encode(local_root.display().to_string());
  let mut check = Command::new("perl");
  check.arg(remote_exec_pl()).args([
    "--check-tree",
    "host-a",
    tree_text.as_str(),
    encoded_root.as_str(),
  ]);
  check.env_clear();
  check.envs(&env);
  check.stdout(Stdio::piped()).stderr(Stdio::piped());
  let mut check = check.spawn().expect("start the check");
  thread::sleep(Duration::from_secs(1));
  assert!(
    check.try_wait().expect("poll the check").is_none(),
    "the check ran while the cleaner held the owner lock"
  );
  fs::write(&arrived, "").expect("release the cleaner");

  let cleaned = cleaner.wait_with_output().expect("wait for the make-room call");
  assert_eq!(
    cleaned.status.code(),
    Some(0),
    "the make-room call failed: {}",
    String::from_utf8_lossy(&cleaned.stderr)
  );
  let checked = check.wait_with_output().expect("wait for the check");
  let checked_stderr = String::from_utf8_lossy(&checked.stderr);
  assert_eq!(checked.status.code(), Some(0), "{checked_stderr}");
  assert_eq!(String::from_utf8_lossy(&checked.stdout).trim(), "ready", "{checked_stderr}");
  let mut claim = Command::new("perl");
  claim.arg(remote_exec_pl()).args([
    "--claim-tree",
    "host-a",
    tree_text.as_str(),
    encoded_root.as_str(),
  ]);
  claim.env_clear();
  claim.envs(&env);
  let claimed = harness::run(&mut claim);
  assert_eq!(claimed.code, 0, "{}", claimed.describe());

  let driven = spawn_driver(&env, &tree, "", &["echo", "remote"])
    .wait_with_output()
    .expect("wait for the driver");
  let driven_stderr = String::from_utf8_lossy(&driven.stderr);
  assert_eq!(driven.status.code(), Some(0), "{driven_stderr}");
  assert!(
    String::from_utf8_lossy(&driven.stdout).contains("remote"),
    "the command did not run: {driven_stderr}"
  );
}

#[test]
#[ignore = "integration"]
fn a_running_remote_driver_holds_its_tree_lock_and_names_its_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let tree = sandbox.root().join("scripts/remote-run/trees/proj");
  let owner_root = sandbox.dir("owner-root");
  fs::create_dir_all(sandbox.root().join("scripts/remote-run/tree-owners"))
    .expect("the owner-record directory");
  fs::write(
    sandbox.root().join("scripts/remote-run/tree-owners/proj"),
    owner_record("host-a", &owner_root),
  )
  .expect("write the driver owner record");
  fs::write(tree.join("content.txt"), "tree\n").expect("write tree content");
  set_tree_old(&tree);
  let pid_file = sandbox.root().join("driver-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut driver = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_command_child(&pid_file, &driver);
  let driver_cmdline =
    fs::read(format!("/proc/{}/cmdline", driver.id())).expect("read driver command line");
  assert!(
    driver_cmdline
      .windows(tree.as_os_str().as_encoded_bytes().len())
      .any(|part| part == tree.as_os_str().as_encoded_bytes())
  );

  let run = sweep_tree(&env, &tree, "live", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(tree.exists(), "the active driver's tree was removed: {}", run.describe());
  signal::kill(Pid::from_raw(driver.id() as i32), Signal::SIGTERM).expect("stop remote driver");
  let status = driver.wait().expect("wait for remote driver");
  assert_eq!(status.code(), Some(143));
  assert!(!Path::new(&format!("/proc/{child_pid}")).exists(), "the driver's child survived");
}

/// A gone-root sweep keeps a tree whose driver is running: the driver holds the tree's activity lock, and the sweep
/// neither stops the driver nor its child nor removes the tree.
#[test]
#[ignore = "integration"]
fn a_gone_root_sweep_keeps_a_running_driver_and_its_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let tree = sandbox.root().join("scripts/remote-run/trees/proj");
  let gone_root = sandbox.root().join("gone-owner-root");
  fs::create_dir_all(sandbox.root().join("scripts/remote-run/tree-owners"))
    .expect("the owner-record directory");
  fs::write(
    sandbox.root().join("scripts/remote-run/tree-owners/proj"),
    owner_record("host-a", &gone_root),
  )
  .expect("write the driver owner record");
  fs::write(tree.join("content.txt"), "tree\n").expect("write tree content");
  let pid_file = sandbox.root().join("driver-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut driver = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_command_child(&pid_file, &driver);

  let run = sweep_tree(&env, &tree, "gone", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(
    tree.exists(),
    "the gone-root tree with a running driver was removed: {}",
    run.describe()
  );
  assert!(driver.try_wait().expect("check the driver").is_none(), "the sweep stopped the driver");
  assert!(
    Path::new(&format!("/proc/{child_pid}")).exists(),
    "the sweep stopped the driver's child"
  );
  signal::kill(Pid::from_raw(driver.id() as i32), Signal::SIGTERM).expect("stop remote driver");
  driver.wait().expect("wait for remote driver");
}

#[test]
#[ignore = "integration"]
fn a_run_compiles_through_sccache_after_an_overlapping_earlier_run_ends() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let base = sandbox.root().join("scripts/remote-run");
  harness::write_executable(&base.join("bin/sccache"), STAND_IN_SCCACHE);
  // The stand-in cargo compiles once through the wrapper the runner set.
  harness::write_executable(
    &base.join("cargo/bin/cargo"),
    "#!/usr/bin/env bash\n\"$RUSTC_WRAPPER\" \"$@\"\n",
  );
  // A run holds its tree's lock, so the overlapping run needs a second tree.
  let other = base.join("trees/other");
  std::fs::create_dir_all(&other).expect("the second tree");
  let env = remote_exec_env(&sandbox);
  let home = sandbox.root();

  // The first run starts its server and ends once the second run's request is open.
  let first = spawn_remote_exec(&env, &payload(".", "", &["cargo", "first-open", "second-open"]));
  wait_for_file(&home.join("first-open"));
  let second = spawn_driver(&env, &other, ".", &["cargo", "second-open", "first-ended"]);
  let first = first.wait_with_output().expect("the first run ends");
  assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
  std::fs::write(home.join("first-ended"), "").expect("mark the first run's end");
  let second = second.wait_with_output().expect("the second run ends");
  assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
}

#[test]
#[ignore = "integration"]
fn a_command_gets_a_short_tmpdir_and_its_own_exit_code() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let payload = payload(".", "", &["sh", "-c", "printf '%s' \"$TMPDIR\"; exit 42"]);
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 42, "{}", run.describe());
  assert!(run.stdout.starts_with("/dev/shm/r"), "{}", run.describe());
  assert!(run.stdout.len() <= 25, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn only_the_host_pid_namespace_removes_a_temp_dir_whose_owner_it_cannot_see() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  // No process has a pid this high, as a child PID namespace sees the owner of another run's directory.
  let other = PathBuf::from(format!("/dev/shm/r7{:07x}-1", std::process::id()));
  fs::create_dir(&other).expect("the ownerless temp dir");

  let run = run_remote_exec(&env, &payload(".", "", &["true"]));

  let kept = other.exists();
  let _ = fs::remove_dir(&other);
  assert_eq!(run.code, 0, "{}", run.describe());
  let namespace = fs::read_link("/proc/self/ns/pid").expect("read the PID namespace");
  assert_eq!(kept, namespace != Path::new("pid:[4026531836]"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_command_gets_the_remote_run_exec_marker() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let mut env = remote_exec_env(&sandbox);
  // A run started inside remote-run's own execution environment inherits the marker; the test
  // removes it so the value the command sees is the one remote-exec sets.
  env.remove("REMOTE_RUN_EXEC");
  let payload = payload(".", "", &["sh", "-c", "printf '%s' \"$REMOTE_RUN_EXEC\""]);
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "1", "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_command_leaving_a_daemon_does_not_hold_the_runner() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let payload =
    payload(".", "", &["sh", "-c", "setsid sh -c 'sleep 30' >/dev/null 2>&1 <&- & sleep 0.2"]);
  let started = Instant::now();
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(started.elapsed().as_secs() < 5, "the daemon held the runner: {}", run.describe());
  assert!(run.stderr.contains("command left child processes"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_signal_to_remote_exec_stops_the_command_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let pid_file = sandbox.root().join("command-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut remote_exec = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_command_child(&pid_file, &remote_exec);

  signal::kill(Pid::from_raw(remote_exec.id() as i32), Signal::SIGTERM)
    .expect("signal remote-exec");
  let status = remote_exec.wait().expect("wait for remote-exec");
  let mut stderr = String::new();
  remote_exec
    .stderr
    .take()
    .expect("remote-exec stderr")
    .read_to_string(&mut stderr)
    .expect("read stderr");

  assert_eq!(status.code(), Some(143), "{stderr}");
  assert!(
    !Path::new(&format!("/proc/{child_pid}")).exists(),
    "the command child survived: {stderr}"
  );
}

#[test]
#[ignore = "integration"]
fn a_closed_ssh_output_channel_stops_the_command_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let pid_file = sandbox.root().join("command-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut remote_exec = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_command_child(&pid_file, &remote_exec);
  drop(remote_exec.stdout.take());

  let status = remote_exec.wait().expect("wait for remote-exec after SSH loss");
  let mut stderr = String::new();
  remote_exec
    .stderr
    .take()
    .expect("remote-exec stderr")
    .read_to_string(&mut stderr)
    .expect("read stderr");

  assert_eq!(status.code(), Some(143), "{stderr}");
  assert!(
    !Path::new(&format!("/proc/{child_pid}")).exists(),
    "the command child survived SSH loss: {stderr}"
  );
}

#[test]
#[ignore = "integration"]
fn a_scoped_shell_cannot_signal_a_process_it_did_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let probe = "kill -CONT \"$1\"; echo \"outside=$?\"; sleep 30 & own=$!; kill -TERM \"$own\"; echo \"own=$?\"";
  let (run, mut outside) = run_scope_probe(&env, &["sh", "-c", probe, "probe"]);
  assert_scope_probe(&run, &mut outside);
}

#[test]
#[ignore = "integration"]
fn a_scoped_script_cannot_signal_a_process_it_did_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let script = sandbox.root().join("scripts/remote-run/trees/proj/probe.sh");
  fs::write(
    &script,
    "#!/bin/sh\nkill -CONT \"$1\"\necho \"outside=$?\"\nsleep 30 &\nown=$!\nkill -TERM \"$own\"\necho \"own=$?\"\n",
  )
  .expect("write the probe script");
  fs::set_permissions(&script, Permissions::from_mode(0o755))
    .expect("make the probe script executable");
  let script = script.display().to_string();
  let (run, mut outside) = run_scope_probe(&env, &[script.as_str()]);
  assert_scope_probe(&run, &mut outside);
}

#[test]
#[ignore = "integration"]
fn a_scoped_python_cannot_signal_a_process_it_did_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let probe = "import os, signal, subprocess, sys\n\
    try:\n    os.kill(int(sys.argv[1]), signal.SIGCONT)\n    print('outside=0')\n\
    except (PermissionError, ProcessLookupError):\n    print('outside=1')\n\
    except OSError as error:\n    print('outside=%d' % error.errno)\n\
    child = subprocess.Popen(['sleep', '30'])\n\
    child.send_signal(signal.SIGTERM)\n\
    child.wait()\n\
    print('own=%d' % (0 if child.returncode == -signal.SIGTERM else 1))\n";
  let (run, mut outside) = run_scope_probe(&env, &["python3", "-c", probe]);
  assert_scope_probe(&run, &mut outside);
}

/// The pre-land check reads these two lines to tell a run's slot wait from its check time, and `run-pre-land.mjs`
/// yields on the first.
#[test]
#[ignore = "integration"]
fn a_run_reports_when_it_waits_for_a_build_slot_and_when_it_gets_one() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let base = sandbox.root().join("scripts/remote-run");
  let held = hold_slots(&base, 4);
  let env = remote_exec_env(&sandbox);
  let mut run = spawn_remote_exec(&env, &payload(".", "", &["cargo", "build"]));
  let mut stderr = BufReader::new(run.stderr.take().expect("the stderr pipe"));
  let mut line = String::new();
  while line != "remote-exec: waiting for a build slot\n" {
    line.clear();
    assert_ne!(
      stderr.read_line(&mut line).expect("read stderr"),
      0,
      "the run ended without waiting"
    );
  }
  drop(held);
  let mut rest = String::new();
  stderr.read_to_string(&mut rest).expect("read the rest of stderr");
  let output = finish_within(run, 30);
  assert!(output.status.success(), "{rest}");
  assert!(
    rest.lines().any(
      |line| line.starts_with("remote-exec: build slot acquired after ") && line.ends_with(" s")
    ),
    "{rest}"
  );
}

#[test]
#[ignore = "integration"]
fn cargo_fmt_starts_while_every_build_slot_is_held() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let _held = hold_slots(&sandbox.root().join("scripts/remote-run"), 4);
  let env = remote_exec_env(&sandbox);
  let run = spawn_remote_exec(&env, &payload(".", "", &["cargo", "fmt", "--check"]));
  let output = finish_within(run, 30);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
#[ignore = "integration"]
fn a_cargo_command_without_slots_is_refused() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  std::fs::remove_dir_all(sandbox.root().join("scripts/remote-run/slots"))
    .expect("remove the slots");
  let env = remote_exec_env(&sandbox);
  let payload = payload(".", "", &["cargo", "test"]);
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("build slot is missing"), "{}", run.describe());
}

/// A `node ... --cargo-build` command compiles through cargo under node (pre-land-legs.mjs): it takes a build slot
/// and gets sccache like cargo itself, while a plain node command takes neither.
#[test]
#[ignore = "integration"]
fn a_node_command_with_cargo_build_takes_a_slot_and_sccache() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let base = sandbox.root().join("scripts/remote-run");
  std::fs::create_dir_all(base.join("node/bin")).expect("the node directory");
  harness::write_executable(
    &base.join("node/bin/node"),
    "#!/usr/bin/env bash\nprintf 'wrapper=%s jobs=%s\\n' \"${RUSTC_WRAPPER:-none}\" \"${CARGO_BUILD_JOBS:-none}\"\n",
  );
  let mut env = remote_exec_env(&sandbox);
  env.remove("RUSTC_WRAPPER");
  env.remove("CARGO_BUILD_JOBS");

  let marked =
    run_remote_exec(&env, &payload(".", "", &["node", "legs.mjs", "request", "--cargo-build"]));
  assert_eq!(marked.code, 0, "{}", marked.describe());
  assert!(
    marked.stdout.contains(&format!("wrapper={}/bin/sccache jobs=4", base.display())),
    "{}",
    marked.describe()
  );
  let slot_log = fs::read_to_string(base.join("slot-waits.log")).expect("the slot wait log");
  assert!(slot_log.contains("node legs.mjs request"), "{slot_log}");

  let plain = run_remote_exec(&env, &payload(".", "", &["node", "legs.mjs", "request"]));
  assert_eq!(plain.code, 0, "{}", plain.describe());
  assert!(plain.stdout.contains("wrapper=none jobs=none"), "{}", plain.describe());
  let slot_log = fs::read_to_string(base.join("slot-waits.log")).expect("the slot wait log");
  assert_eq!(slot_log.lines().count(), 1, "a plain node command took a slot: {slot_log}");
}

/// The command and its grandchild run at oom_score_adj 500, and the runner, the command's parent, keeps the value it
/// started with.
#[test]
#[ignore = "integration"]
fn a_command_and_its_grandchild_run_at_the_command_oom_score() {
  let sandbox = Sandbox::new();
  let base = install_fake_build_home(&sandbox);
  install_room_tree(&base, "tree-a", &sandbox.dir("local-a"), now_epoch());
  let env = room_env(&sandbox, &sandbox.root().join("build-home"), 200, 0, &empty_hook(&sandbox));
  let script = "cat /proc/$$/oom_score_adj; sh -c 'cat /proc/$$/oom_score_adj; true'; \
                cat /proc/$PPID/oom_score_adj";
  let run = spawn_driver(&env, &base.join("trees/tree-a"), "", &["sh", "-c", script])
    .wait_with_output()
    .expect("wait for the driver");
  let own = fs::read_to_string("/proc/self/oom_score_adj").expect("the test's own score");
  assert_eq!(
    String::from_utf8_lossy(&run.stdout),
    format!("500\n500\n{own}"),
    "{}",
    String::from_utf8_lossy(&run.stderr)
  );
}

#[test]
#[ignore = "integration"]
fn a_command_that_allocates_over_the_limit_ends_the_run() {
  assert_run_reaches_the_limit(&format!("exec {ALLOCATE}"));
}

#[test]
#[ignore = "integration"]
fn tmpdir_files_over_the_limit_end_the_run() {
  assert_run_reaches_the_limit(
    "exec dd if=/dev/zero of=\"$TMPDIR/big\" bs=1M count=400 status=none",
  );
}

#[test]
#[ignore = "integration"]
fn a_command_that_hides_the_kill_still_fails_the_run() {
  assert_run_reaches_the_limit(&format!("{ALLOCATE}; exit 0"));
}

#[test]
#[ignore = "integration"]
fn a_grandchild_that_allocates_over_the_limit_ends_the_run() {
  assert_run_reaches_the_limit(&format!(
    "cat >\"$TMPDIR/allocate\" <<'END'\n{ALLOCATE}\nEND\nsh -c 'sh \"$TMPDIR/allocate\"; true'; exit 0"
  ));
}

/// The command's cgroup carries the limit and no swap, and the runner is alone in the cgroup beside it.
#[test]
#[ignore = "integration"]
fn a_command_runs_under_the_limit_and_the_runner_does_not() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let script = format!(
    "cat {OWN_CGROUP}/memory.max {OWN_CGROUP}/memory.swap.max; cut -d: -f3 /proc/self/cgroup; \
     wc -l <{OWN_CGROUP}/../runner/cgroup.procs"
  );
  let run = run_remote_exec(&env, &payload(".", "", &["sh", "-c", &script]));
  assert_eq!(run.code, 0, "{}", run.describe());
  let lines: Vec<&str> = run.stdout.lines().collect();
  let [max, swap, own, runners] = lines[..] else { panic!("{}", run.describe()) };
  assert_eq!((max, swap), ("21474836480", "0"), "{}", run.describe());
  assert!(own.ends_with("/command"), "{}", run.describe());
  assert_eq!(runners, "1", "{}", run.describe());
}
