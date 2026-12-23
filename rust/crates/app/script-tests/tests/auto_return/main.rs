//! `scripts/auto-return.sh`, run for real from a scratch clone against a stand-in release, stub system commands and a
//! private tmux server. The stub `systemctl` runs the boot unit's own command, so a start goes through the unit, a tmux
//! pane and the launcher.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, copy_file, write_executable};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use tempfile::TempDir;

#[path = "../common/release_lock.rs"]
#[allow(dead_code)]
mod release_lock;
#[path = "../common/unit.rs"]
mod unit;

use release_lock::LockHolder;

const OPERATOR: &str = "U0SYNTHETIC";

/// The stand-in server: it holds the home's writer lock and a "listener" (the file that the stub `ss` reads) while it
/// runs. `@W@` is the test's root, whose flag files choose its behavior.
const SERVER: &str = r#"#!/usr/bin/env bash
w='@W@'
if [ "${1:-}" = --check-config ]; then
  exit 0
fi
if [ -e "$w/start-fails" ]; then
  echo "synthetic boot failure"
  exit 3
fi
mkdir -p "$CHARLIEBOT_HOME/state"
exec 9>> "$CHARLIEBOT_HOME/state/home_writer.lock"
flock -n 9 || exit 3
echo "$$" >> "$w/starts"
touch "$w/listening"
trap 'rm -f "$w/listening"; exit 0' INT TERM HUP
cat "$w/boot-lines"
while :; do
  sleep 60 9>&- > /dev/null 2>&1 &
  wait "$!"
done
"#;

const SYSTEMCTL: &str = r#"w='@W@'
case "$*" in
  "show user@"*) cat "$w/manager" 2> /dev/null || echo active ;;
  *is-system-running*) echo running ;;
  *"show charliebot-boot.service"*) cat "$w/boot-state" 2> /dev/null || echo inactive ;;
  *"restart charliebot-boot.service"*)
    echo restart >> "$w/restarts"
    bash "$w/boot-start.sh" >> "$w/unit.log" 2>&1
    ;;
  *charliebot-agents.slice*)
    printf '%s\n' ActiveState=active MemoryMax=1073741824 MemorySwapMax=0 CPUWeight=100 IOWeight=100
    ;;
esac
"#;

/// Lingering as cron can ask for it: a crontab process is in no login session, so the call names its user. With the
/// `enabled` flag the returning manager runs the boot unit, as an installed unit does.
const LOGINCTL: &str = r#"w='@W@'
[ "$*" = "enable-linger $(id -un)" ] || exit 1
echo "$*" >> "$w/linger"
[ ! -e "$w/no-manager" ] || exit 0
rm -f "$w/manager"
if [ -e "$w/enabled" ]; then
  bash "$w/boot-start.sh" >> "$w/unit.log" 2>&1 && echo active > "$w/boot-state"
fi
"#;

/// The stand-in `charliebot`: a `slack` call is recorded in place of a post; every other call is the real code.
const CHARLIEBOT: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '@W@/calls'
if [ "$1" = slack ]; then
  printf '%s\n' "$*" >> '@W@/posts'
  if [ ! -e '@W@/slack-real' ]; then
    [ ! -e '@W@/slack-fails' ]
    exit
  fi
fi
exec '@REAL@' "$@"
"#;

struct World {
  sandbox: Sandbox,
  clone: PathBuf,
  home: PathBuf,
  logs: PathBuf,
  release: PathBuf,
  env: Env,
  _tmux_dir: TempDir,
}

impl World {
  fn new() -> Self {
    let sandbox = Sandbox::new();
    let root = sandbox.root().display().to_string();
    let filled = |text: &str| text.replace("@W@", &root);
    let clone = sandbox.dir("clone");
    for script in [
      "scripts/auto-return.sh",
      "scripts/home-paths.sh",
      "scripts/log-writer.sh",
      "scripts/release/lock.sh",
      "scripts/server-log-retention.sh",
      "scripts/start-server.sh",
      "scripts/systemd-user.sh",
    ] {
      let target = clone.join(script);
      fs::create_dir_all(target.parent().expect("a script directory"))
        .expect("the clone's directories");
      copy_file(&harness::repo_root().join(script), &target);
    }
    fs::create_dir_all(clone.join("scripts/systemd")).expect("the unit directory");
    fs::write(
      clone.join("scripts/systemd/charliebot-agents.slice"),
      "[Slice]\nMemoryMax=1G\nMemorySwapMax=0\nCPUWeight=100\nIOWeight=100\n",
    )
    .expect("the agents slice");

    let home = sandbox.dir("home");
    let logs = sandbox.dir("logs");
    let releases = sandbox.dir("releases");
    let user_home = sandbox.dir("user-home");
    fs::write(user_home.join(".tmux.conf"), "set -g default-command 'bash --noprofile --norc'\n")
      .expect("the tmux config");
    // A unix socket path holds 108 bytes, which a sandbox under a long TMPDIR passes.
    let tmux_dir =
      tempfile::Builder::new().prefix("ar").tempdir_in("/tmp").expect("a tmux directory");
    let mut env = sandbox.env();
    for name in ["TMUX", "CHARLIEBOT_RUN_TOKEN", "CHARLIEBOT_SESSION_ID", "GIT_CONFIG_COUNT"] {
      env.remove(name);
    }
    for (name, value) in [
      ("HOME", user_home.display().to_string()),
      ("CHARLIEBOT_HOME", home.display().to_string()),
      ("CHARLIEBOT_RELEASES_DIR", releases.display().to_string()),
      ("CHARLIEBOT_LOG_DIR", logs.display().to_string()),
      ("CHARLIEBOT_RELEASE_LOCK", sandbox.root().join("release.lock").display().to_string()),
      ("TMUX_TMPDIR", tmux_dir.path().display().to_string()),
      ("XDG_RUNTIME_DIR", sandbox.dir("runtime").display().to_string()),
      ("DBUS_SESSION_BUS_ADDRESS", "disabled:".to_string()),
      ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
      ("GIT_AUTHOR_NAME", "auto-return".to_string()),
      ("GIT_AUTHOR_EMAIL", "auto-return@example.invalid".to_string()),
      ("GIT_COMMITTER_NAME", "auto-return".to_string()),
      ("GIT_COMMITTER_EMAIL", "auto-return@example.invalid".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_MANAGER_WAIT_S", "2".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_LAUNCH_WAIT_S", "10".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_READY_WAIT_S", "30".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_RECOVERY_WAIT_S", "5".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_OUTCOME_WAIT_S", "0".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_POST_RETRY_S", "0".to_string()),
      ("CHARLIEBOT_AUTO_RETURN_RETRY_WAIT_S", "0".to_string()),
    ] {
      env.insert(name.to_string(), value);
    }
    git(&env, &clone, &["init", "-q", "-b", "main"]);
    git(&env, &clone, &["add", "scripts"]);
    git(&env, &clone, &["commit", "-q", "-m", "the scripts"]);
    let sha = git(&env, &clone, &["rev-parse", "HEAD"]);

    let release = releases.join(&sha);
    fs::create_dir_all(&release).expect("the release directory");
    std::os::unix::fs::symlink(&sha, releases.join("current")).expect("the current link");
    fs::write(release.join("release.log"), format!("commit={sha}\n")).expect("the release record");
    write_executable(&release.join("charliebot-server"), filled(SERVER));
    write_executable(
      &release.join("charliebot"),
      filled(CHARLIEBOT).replace("@REAL@", env!("CARGO_BIN_EXE_fake-charliebot")),
    );

    sandbox.stub("systemctl", &filled(SYSTEMCTL));
    sandbox.stub("systemd-run", "while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n");
    sandbox.stub("journalctl", &filled("tail -n 3 '@W@/unit.log' 2> /dev/null\n"));
    sandbox.stub("loginctl", &filled(LOGINCTL));
    sandbox.stub(
      "ss",
      &filled("[ ! -e '@W@/listening' ] || echo 'LISTEN 0 1 *:1 *:* users:((\"s\",pid=1,fd=3))'\n"),
    );

    let unit_text =
      fs::read_to_string(harness::repo_root().join("scripts/systemd/charliebot-boot.service"))
        .expect("the boot unit");
    let command = unit::systemd_exec_start_args(&unit_text).remove(2);
    let command = command.replace("@REPO_ROOT@", &clone.display().to_string());
    fs::write(sandbox.root().join("boot-start.sh"), command).expect("the unit's command");
    fs::write(
      sandbox.root().join("boot-lines"),
      "2026-01-01 00:00:00.000Z [info     ] server/main.rs:1 server_ready ready_in_ms=1\n\
       2026-01-01 00:00:00.000Z [info     ] a/b.rs:1 task_recovery_drain session_id=aaaaaaaa-1 run_id=r1\n\
       2026-01-01 00:00:00.000Z [info     ] a/b.rs:2 task_tree_recovery_done nodes=1\n",
    )
    .expect("the server's boot lines");
    fs::write(
      home.join("config.yaml"),
      format!(
        "server:\n  port: 1\n  public_url: https://charlie.synthetic.test\n\
         slack:\n  allowed_user_ids: [{OPERATOR}]\n\
         backends:\n  options:\n  - id: claude-opus\n    type: cc-claude\n    label: Claude\n    model: claude-opus\n"
      ),
    )
    .expect("the home's config");
    Self { sandbox, clone, home, logs, release, env, _tmux_dir: tmux_dir }
  }

  fn flag(&self, name: &str) -> PathBuf {
    self.sandbox.root().join(name)
  }

  fn set(&self, name: &str, text: &str) {
    fs::write(self.flag(name), text).expect("write a flag file");
  }

  fn text(&self, name: &str) -> String {
    fs::read_to_string(self.flag(name)).unwrap_or_default()
  }

  fn lines(&self, name: &str) -> usize {
    self.text(name).lines().count()
  }

  fn actions(&self) -> String {
    fs::read_to_string(self.logs.join("auto-return.log")).unwrap_or_default()
  }

  /// A server log of an earlier launch, whose last lines are `tail`.
  fn old_log(&self, tail: &str) {
    let head = "2026-01-01 00:00:00.000 launcher: implementation=rust release=x\n";
    fs::write(self.logs.join("server_20260101_000000.log"), format!("{head}{tail}"))
      .expect("the old log");
  }

  fn stopped_with(&self, rc: u32) {
    self.old_log(&format!("2026-01-01 00:00:05.000 launcher: server exited rc={rc}\n"));
  }

  fn run(&self) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(self.clone.join("scripts/auto-return.sh"));
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}\n{}", run.describe(), self.actions());
    run
  }

  /// One run, then the count of server starts so far.
  fn run_and_count_starts(&self) -> usize {
    self.run();
    self.lines("starts")
  }

  fn tmux(&self, args: &[&str]) -> String {
    let mut command = harness::command("tmux", &self.env);
    command.args(args);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "tmux {args:?}: {}", run.describe());
    run.stdout.trim().to_string()
  }

  /// A run that the recovery drained, with the outcome its session recorded; returns the launch line that names it.
  fn drained(&self, session: &str, run: &str, outcome: &str) -> String {
    let data = self.home.join("sessions").join(session).join("data");
    fs::create_dir_all(data.join("runs").join(run)).expect("the run directory");
    fs::write(data.join("runs").join(run).join("metadata.json"), r#"{"kind": "work"}"#)
      .expect("the run record");
    let fact = format!(r#"{{"type": "run_finished", "run_id": "{run}", "outcome": "{outcome}"}}"#);
    fs::write(data.join("chat_events.jsonl"), format!("{fact}\n")).expect("the run's fact");
    event("task_recovery_drain", session, run)
  }

  fn lock_is_free(&self, path: &Path) -> bool {
    let mut command = harness::command("flock", &self.env);
    command.arg("-n").arg(path).arg("true");
    harness::run(&mut command).code == 0
  }

  fn lock_holder(&self, script: &str) -> LockHolder {
    LockHolder::start(&self.clone.join("scripts/release/lock.sh"), &self.env, script, "abc")
  }
}

impl Drop for World {
  fn drop(&mut self) {
    // The private server of TMUX_TMPDIR, whose panes hold every launcher and stand-in server started through it.
    let mut command = harness::command("tmux", &self.env);
    command.arg("kill-server").stdout(Stdio::null()).stderr(Stdio::null());
    if let Err(error) = command.status() {
      eprintln!("cannot run tmux kill-server: {error}");
    }
  }
}

fn event(name: &str, session: &str, run: &str) -> String {
  format!(
    "2026-01-01 00:00:00.000Z [info     ] a/b.rs:1 {name} session_id={session} run_id={run}\n"
  )
}

fn git(env: &Env, cwd: &Path, args: &[&str]) -> String {
  let mut command = harness::command("git", env);
  command.arg("-C").arg(cwd).args(args);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "git {args:?}: {}", run.describe());
  run.stdout.trim().to_string()
}

/// A process group that a test starts itself, killed when the guard drops.
struct Group(Child);

impl Group {
  fn start(mut command: Command) -> Self {
    command.process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Self(harness::spawn(&mut command))
  }
}

impl Drop for Group {
  fn drop(&mut self) {
    if let Err(error) = killpg(Pid::from_raw(self.0.id() as i32), Signal::SIGKILL) {
      eprintln!("cannot kill group {}: {error}", self.0.id());
    }
    if let Err(error) = self.0.wait() {
      eprintln!("cannot reap {}: {error}", self.0.id());
    }
  }
}

fn wait_for(mut done: impl FnMut() -> bool) {
  let deadline = Instant::now() + Duration::from_secs(30);
  while !done() {
    assert!(Instant::now() < deadline, "the condition never held");
    thread::sleep(Duration::from_millis(50));
  }
}

#[test]
#[ignore = "integration"]
fn a_server_that_is_up_or_starting_is_left_alone() {
  let world = World::new();
  world.stopped_with(143);
  let untouched = |case: &str| {
    let run = world.run();
    assert_eq!((run.stdout.as_str(), run.stderr.as_str()), ("", ""), "{case}");
    assert_eq!((world.lines("restarts"), world.actions()), (0, String::new()), "{case}");
    assert!(!world.flag("release.lock").exists(), "{case}: no lock is taken");
  };

  world.set("listening", "");
  untouched("a listener");
  fs::remove_file(world.flag("listening")).expect("no listener");

  // A server that has not bound its port yet: it holds the home's writer lock.
  fs::create_dir_all(world.home.join("state")).expect("the state directory");
  let writer_lock = world.home.join("state/home_writer.lock");
  let mut holder = harness::command("flock", &world.env);
  holder.arg(&writer_lock).args(["sleep", "60"]);
  let holder = Group::start(holder);
  wait_for(|| writer_lock.exists() && !world.lock_is_free(&writer_lock));
  untouched("a server process");
  drop(holder);

  // A launcher still in its checks.
  let server = world.release.join("charliebot-server");
  write_executable(&server, "#!/usr/bin/env bash\ntouch \"$0.checking\"\nsleep 60\n");
  let mut launcher = harness::command("bash", &world.env);
  launcher.arg(world.clone.join("scripts/start-server.sh"));
  let _launcher = Group::start(launcher);
  wait_for(|| world.release.join("charliebot-server.checking").exists());
  untouched("a launcher");
}

#[test]
#[ignore = "integration"]
fn a_deliberate_stop_and_a_given_up_stop_are_not_started() {
  let world = World::new();
  world.stopped_with(0);
  assert_eq!(world.run_and_count_starts(), 0);
  world.old_log(
    "2026-01-01 00:00:05.000 launcher: server exited rc=137\n2026-01-01 00:00:09.000 auto-return: gave up\n",
  );
  assert_eq!(world.run_and_count_starts(), 0);
  assert_eq!((world.lines("restarts"), world.text("posts")), (0, String::new()));
}

#[test]
#[ignore = "integration"]
fn an_unexpected_stop_is_started_once_and_reported_once() {
  for tail in [
    "2026-01-01 00:00:05.000 launcher: server exited rc=143\n",
    "2026-01-01 00:00:05.000 launcher: server exited rc=137\n",
    "",
  ] {
    let world = World::new();
    world.old_log(tail);
    assert_eq!(world.run_and_count_starts(), 1, "{tail:?}: {}", world.actions());
    let posts = world.text("posts");
    assert_eq!(posts.lines().count(), 1, "{posts}");
    assert!(posts.contains(&format!("<@{OPERATOR}>")), "{posts}");
    // The drained run of the boot lines has no success outcome, so the message links its session.
    assert!(posts.contains("https://charlie.synthetic.test/?session=aaaaaaaa-1|"), "{posts}");
    assert_eq!(world.run_and_count_starts(), 1, "the next run finds the server up");
    assert_eq!(world.lines("posts"), 1);

    // The tmux server that the start created lives on and holds neither lock.
    world.tmux(&["has-session", "-t", "=charliebot"]);
    assert!(world.lock_is_free(&world.flag("release.lock")));
    assert!(world.lock_is_free(&world.logs));
  }
}

#[test]
#[ignore = "integration"]
fn a_switch_that_holds_the_release_lock_stops_the_start_and_a_release_does_not() {
  let world = World::new();
  world.stopped_with(143);
  let mut switch = world.lock_holder("switch-server.sh");
  assert_eq!(world.run_and_count_starts(), 0);
  switch.kill();
  let _release = world.lock_holder("release.sh");
  assert_eq!(world.run_and_count_starts(), 1, "{}", world.actions());
}

#[test]
#[ignore = "integration"]
fn two_runs_at_once_start_one_server() {
  for release_is_running in [false, true] {
    let world = World::new();
    world.stopped_with(143);
    let _release = release_is_running.then(|| world.lock_holder("release.sh"));
    thread::scope(|scope| {
      scope.spawn(|| world.run());
      scope.spawn(|| world.run());
    });
    let counts = (world.lines("starts"), world.lines("restarts"), world.lines("posts"));
    assert_eq!(counts, (1, 1, 1), "{}", world.actions());
  }
}

#[test]
#[ignore = "integration"]
fn a_half_ended_switch_is_reported_once_and_not_started() {
  let world = World::new();
  world.stopped_with(143);
  git(&world.env, &world.clone, &["commit", "-q", "--allow-empty", "-m", "the clone moved"]);
  world.run();
  world.run();
  assert_eq!((world.lines("restarts"), world.lines("posts")), (0, 1), "{}", world.actions());
}

#[test]
#[ignore = "integration"]
fn three_failed_starts_give_up_with_one_message() {
  let world = World::new();
  world.stopped_with(143);
  world.set("start-fails", "");
  world.run();
  assert_eq!(world.lines("restarts"), 3, "{}", world.actions());
  let posts = world.text("posts");
  assert_eq!(posts.lines().count(), 1, "{posts}");
  assert!(posts.contains("synthetic boot failure"), "{posts}");
  world.run();
  assert_eq!((world.lines("restarts"), world.text("posts")), (3, posts));

  // A fault that ends during the wait after the first failed start.
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_AUTO_RETURN_RETRY_WAIT_S".to_string(), "5".to_string());
  world.stopped_with(143);
  world.set("start-fails", "");
  thread::scope(|scope| {
    scope.spawn(|| world.run());
    wait_for(|| world.actions().contains("start 1 failed"));
    fs::remove_file(world.flag("start-fails")).expect("the fault ends");
  });
  assert_eq!((world.lines("restarts"), world.lines("starts")), (2, 1), "{}", world.actions());
  let posts = world.text("posts");
  assert!(posts.contains("answered again"), "{posts}");
}

#[test]
#[ignore = "integration"]
fn a_fourth_automatic_start_within_an_hour_is_refused() {
  let world = World::new();
  let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
  let marks = format!("{stamp} auto-return: start 1\n").repeat(3);
  world.old_log(&format!("{marks}2026-01-01 00:00:05.000 launcher: server exited rc=137\n"));
  world.run();
  world.run();
  assert_eq!((world.lines("restarts"), world.lines("posts")), (0, 1), "{}", world.actions());
}

#[test]
#[ignore = "integration"]
fn a_failed_post_or_a_home_without_slack_causes_no_second_start() {
  let world = World::new();
  world.stopped_with(143);
  world.set("slack-fails", "");
  assert_eq!(world.run_and_count_starts(), 1);
  assert_eq!(world.run_and_count_starts(), 1);
  assert_eq!(world.lines("posts"), 3, "the post is tried three times");

  let world = World::new();
  world.stopped_with(143);
  let config = world.home.join("config.yaml");
  let text = fs::read_to_string(&config).expect("the config");
  fs::write(&config, text.replace(&format!("[{OPERATOR}]"), "[]")).expect("no operator");
  assert_eq!(world.run_and_count_starts(), 1, "{}", world.actions());
  assert_eq!(world.text("posts"), "");
}

#[test]
#[ignore = "integration"]
fn an_existing_session_gets_the_launcher_in_a_new_window() {
  for idle in [true, false] {
    let world = World::new();
    world.stopped_with(143);
    let pane = world.tmux(&["new-session", "-d", "-s", "charliebot", "-P", "-F", "#{pane_id}"]);
    if !idle {
      world.tmux(&["send-keys", "-t", &pane, "sleep 60", "Enter"]);
      let command = ["display-message", "-p", "-t", &pane, "#{pane_current_command}"];
      wait_for(|| world.tmux(&command) == "sleep");
    }
    assert_eq!(world.run_and_count_starts(), 1, "idle={idle}: {}", world.actions());
    let windows = world.tmux(&["list-windows", "-t", "=charliebot"]).lines().count();
    assert_eq!(windows, 2, "idle={idle}");
  }
}

#[test]
#[ignore = "integration"]
fn an_inactive_user_manager_is_started_by_lingering() {
  let world = World::new();
  world.stopped_with(143);
  world.set("manager", "inactive\n");
  assert_eq!(world.run_and_count_starts(), 1, "{}", world.actions());
  assert_eq!(world.lines("linger"), 1);

  let world = World::new();
  world.stopped_with(143);
  world.set("manager", "failed\n");
  world.set("no-manager", "");
  assert_eq!(world.run_and_count_starts(), 0);
  let posts = world.text("posts");
  assert!(posts.contains("login session"), "{posts}");
  assert_eq!(posts.lines().count(), 1);
}

#[test]
#[ignore = "integration"]
fn a_returning_manager_that_runs_the_boot_unit_gets_no_second_launcher() {
  let world = World::new();
  world.stopped_with(143);
  // A login shell takes a while to read the launcher that the unit typed into its pane.
  let conf = world.sandbox.root().join("user-home/.tmux.conf");
  fs::write(conf, "set -g default-command 'sleep 2; exec bash --noprofile --norc'\n")
    .expect("a slow shell");
  world.set("manager", "inactive\n");
  world.set("enabled", "");
  assert_eq!(world.run_and_count_starts(), 1, "{}", world.actions());
  let windows = world.tmux(&["list-windows", "-t", "=charliebot"]).lines().count();
  assert_eq!((world.lines("restarts"), windows), (0, 1), "{}", world.actions());
}

#[test]
#[ignore = "integration"]
fn the_message_counts_the_runs_that_recovery_did_not_carry_on() {
  let world = World::new();
  world.stopped_with(143);
  let mut lines = String::from(
    "2026-01-01 00:00:00.000Z [info     ] server/main.rs:1 server_ready ready_in_ms=1\n",
  );
  lines += &event("task_recovery_resume", "resumed0-1", "resumed");
  lines += &world.drained("failed00-1", "failed", "failed");
  lines += &world.drained("success0-1", "success", "success");
  // A run that ended failed on its quota, and whose session's next run took the work over on another account.
  lines += &world.drained("moved000-1", "moved", "failed");
  let runs = world.home.join("sessions/moved000-1/data/runs");
  fs::write(
    runs.join("moved/events.jsonl"),
    "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\"}}\n",
  )
  .expect("the rejection");
  fs::create_dir_all(runs.join("next")).expect("the successor");
  fs::write(
    runs.join("next/metadata.json"),
    r#"{"retry_of_run_id": "moved", "started_at": "2026-01-01T00:00:01Z"}"#,
  )
  .expect("the successor's record");
  // A failover that the new server registered, before its successor started.
  lines += &world.drained("failover-1", "switched", "failed");
  lines += &event("worker_quota_failover", "failover-1", "switched");
  // A live run that the server refused to resume.
  lines += &world
    .drained("refused0-1", "refused", "failed")
    .replace("task_recovery_drain ", "task_resume_refused ");
  // A drained run that recovery started again.
  lines += &world.drained("spawned0-1", "spawned", "failed");
  lines += "2026-01-01 00:00:00.000Z [info     ] a/b.rs:3 worker_spawned thread=spawned pid=1\n";
  lines += "2026-01-01 00:00:00.000Z [info     ] a/b.rs:2 task_tree_recovery_done nodes=7\n";
  world.set("boot-lines", &lines);

  assert_eq!(world.run_and_count_starts(), 1, "{}", world.actions());
  let posts = world.text("posts");
  assert!(posts.contains("did not continue: 2 ("), "{posts}");
  for (session, lost) in [
    ("resumed0-1", false),
    ("failed00-1", true),
    ("success0-1", false),
    ("moved000-1", false),
    ("failover-1", false),
    ("spawned0-1", false),
    ("refused0-1", true),
  ] {
    assert_eq!(posts.contains(&format!("?session={session}|")), lost, "{session}: {posts}");
  }
  let calls = world.text("calls");
  assert!(calls.contains("switch-helper home-helper outcome"), "{calls}");
  assert!(!calls.contains("home-helper scan"), "{calls}");
}

#[test]
#[ignore = "integration"]
fn a_second_stop_is_handled_while_the_first_run_still_waits_for_recovery() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_AUTO_RETURN_RECOVERY_WAIT_S".to_string(), "120".to_string());
  world.stopped_with(143);
  let ready = "2026-01-01 00:00:00.000Z [info     ] server/main.rs:1 server_ready ready_in_ms=1\n";
  let done = "2026-01-01 00:00:00.000Z [info     ] a/b.rs:2 task_tree_recovery_done nodes=1\n";
  let drain = |session: &str| event("task_recovery_drain", session, "r1");
  world.set("boot-lines", &format!("{ready}{}", drain("first000-1")));

  thread::scope(|scope| {
    scope.spawn(|| world.run());
    wait_for(|| world.actions().contains("the server answers again"));
    assert!(world.lock_is_free(&world.logs));
    assert!(!world.flag("release.lock.holder").exists());
    world.lock_holder("switch-server.sh").kill();
    let first_log = fs::read_link(world.logs.join("server-latest.log")).expect("the first log");

    // The second stop: the server this test's own run started is killed, and its launcher records that and ends.
    let pid = world.text("starts").trim().parse().expect("the server's pid");
    kill(Pid::from_raw(pid), Signal::SIGKILL).expect("kill the stand-in server");
    fs::remove_file(world.flag("listening")).expect("no listener");
    wait_for(|| {
      fs::read_to_string(&first_log).expect("the first log").contains("server exited rc=137")
    });
    // A log is named by its launch second.
    thread::sleep(Duration::from_secs(1));
    world.set("boot-lines", &format!("{ready}{}{done}", drain("second00-1")));
    assert_eq!(world.run_and_count_starts(), 2, "{}", world.actions());
    let posts = world.text("posts");
    assert_eq!(posts.lines().count(), 1, "the first run still waits: {posts}");
    assert!(posts.contains("?session=second00-1|"), "{posts}");

    let mut log = fs::OpenOptions::new().append(true).open(&first_log).expect("the first log");
    log.write_all(done.as_bytes()).expect("the first recovery ends");
  });
  let posts = world.text("posts");
  assert_eq!(posts.lines().count(), 2, "{posts}");
  let own = posts.lines().nth(1).expect("the first run's message");
  assert!(own.contains("?session=first000-1|") && !own.contains("second00-1"), "{own}");
}

#[test]
#[ignore = "integration"]
fn a_launcher_that_outlives_its_server_is_reported_once_and_not_started() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_AUTO_RETURN_SILENT_S".to_string(), "2".to_string());
  let server = world.release.join("charliebot-server");
  write_executable(&server, "#!/usr/bin/env bash\ntouch \"$0.checking\"\nsleep 60\n");
  let mut launcher = harness::command("bash", &world.env);
  launcher.arg(world.clone.join("scripts/start-server.sh"));
  let _launcher = Group::start(launcher);
  wait_for(|| world.release.join("charliebot-server.checking").exists());
  let log = fs::read_link(world.logs.join("server-latest.log")).expect("the launch's log");
  thread::sleep(Duration::from_secs(4));

  // Silent, but no server_ready: a server that is still starting.
  world.run();
  assert_eq!((world.lines("posts"), world.actions()), (0, String::new()));

  let ready = "2026-01-01 00:00:00.000Z [info     ] server/main.rs:1 server_ready ready_in_ms=1\n";
  let text = fs::read_to_string(&log).expect("the launch's log");
  fs::write(&log, format!("{text}{ready}")).expect("the ready line");
  thread::sleep(Duration::from_secs(3));
  world.run();
  world.run();
  assert_eq!((world.lines("restarts"), world.lines("posts")), (0, 1), "{}", world.actions());
  let text = fs::read_to_string(&log).expect("the launch's log");
  assert!(text.contains(" auto-return: gave up"), "{text}");
}

/// A config that does not parse, with text on the broken line that must reach no message or log.
fn break_config(world: &World) {
  let config = world.home.join("config.yaml");
  let text = fs::read_to_string(&config).expect("the config");
  fs::write(config, format!("{text}secret: [xoxb-SYNTHETIC-SECRET\n")).expect("a broken config");
}

/// A local proxy that records each request line and hangs up, so a real post ends here.
fn proxy(world: &mut World) -> Arc<Mutex<Vec<String>>> {
  let listener = TcpListener::bind("127.0.0.1:0").expect("a proxy port");
  let url = format!("http://{}", listener.local_addr().expect("the proxy's address"));
  for name in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"] {
    world.env.remove(name);
  }
  for name in ["HTTPS_PROXY", "https_proxy"] {
    world.env.insert(name.to_string(), url.clone());
  }
  let requests = Arc::new(Mutex::new(Vec::new()));
  let seen = Arc::clone(&requests);
  thread::spawn(move || {
    for stream in listener.incoming() {
      let mut line = String::new();
      BufReader::new(stream.expect("a connection")).read_line(&mut line).expect("a request line");
      seen.lock().expect("the request list").push(line.trim_end().to_string());
    }
  });
  requests
}

#[test]
#[ignore = "integration"]
fn a_down_server_with_an_unparseable_config_is_reported_once_and_not_started() {
  let mut world = World::new();
  let requests = proxy(&mut world);
  world.stopped_with(143);
  break_config(&world);
  fs::write(world.home.join("credentials.yaml"), "slack:\n  bot_token: synthetic-bot\n")
    .expect("the credentials");
  world.set("slack-real", "");
  let first = world.run();
  let second = world.run();

  // The real `slack request` passed every read of the home and reached the network, three times.
  let requests = requests.lock().expect("the request list").clone();
  assert_eq!(requests, vec!["CONNECT slack.com:443 HTTP/1.1"; 3], "{}", world.actions());
  assert_eq!((world.lines("restarts"), world.lines("starts"), world.lines("posts")), (0, 0, 3));
  let posts = world.text("posts");
  assert!(posts.contains(&format!("<@{OPERATOR}> CharlieBot server stopped at ")), "{posts}");
  assert!(posts.contains("config.yaml does not parse at line "), "{posts}");
  let log =
    fs::read_to_string(world.logs.join("server_20260101_000000.log")).expect("the server log");
  assert!(log.contains(" auto-return: gave up"), "{log}");
  for text in [posts, log, world.actions(), first.describe(), second.describe()] {
    assert!(!text.contains("SYNTHETIC-SECRET") && !text.contains("synthetic-bot"), "{text}");
  }
}

#[test]
#[ignore = "integration"]
fn an_unparseable_config_leaves_a_deliberate_stop_and_a_live_server_alone() {
  let world = World::new();
  break_config(&world);
  world.stopped_with(0);
  world.run();
  assert_eq!((world.text("posts"), world.actions()), (String::new(), String::new()));

  // A live server holds the writer lock; the port cannot be asked.
  world.stopped_with(143);
  fs::create_dir_all(world.home.join("state")).expect("the state directory");
  let writer_lock = world.home.join("state/home_writer.lock");
  let mut holder = harness::command("flock", &world.env);
  holder.arg(&writer_lock).args(["sleep", "60"]);
  let _holder = Group::start(holder);
  wait_for(|| writer_lock.exists() && !world.lock_is_free(&writer_lock));
  world.run();
  assert_eq!((world.text("posts"), world.actions()), (String::new(), String::new()));
}
