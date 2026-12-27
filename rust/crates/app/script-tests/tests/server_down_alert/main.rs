//! `scripts/server-down-alert.sh`, run for real from a scratch clone against a stand-in release's `charliebot`.
//! The script reads the home's writer lock and the host release lock through /proc/locks, so the tests hold
//! them with real flock holders; it never starts, stops or signals a server, tmux or systemd.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, copy_file, write_executable};
use chrono::DateTime;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

const OPERATOR: &str = "U0SYNTHETIC";

/// The stand-in `charliebot`: a `slack` call is recorded in place of a post; with the `slack-real` flag the
/// call runs the release CLI's own `slack` command, so a home whose config does not parse reaches the real
/// mention check and the request itself.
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
  env: Env,
  uptime: PathBuf,
}

impl World {
  fn new() -> Self {
    let sandbox = Sandbox::new();
    let root = sandbox.root().display().to_string();
    let filled = |text: &str| text.replace("@W@", &root);
    let clone = sandbox.dir("clone");
    for script in
      ["scripts/server-down-alert.sh", "scripts/home-paths.sh", "scripts/release/lock.sh"]
    {
      let target = clone.join(script);
      fs::create_dir_all(target.parent().expect("a script directory"))
        .expect("the clone's directories");
      copy_file(&harness::repo_root().join(script), &target);
    }

    let home = sandbox.dir("home");
    let logs = sandbox.dir("logs");
    let releases = sandbox.dir("releases");
    let user_home = sandbox.dir("user-home");
    let uptime = sandbox.dir("uptime-src").join("uptime");
    fs::write(&uptime, "100000.00 0.00\n").expect("the uptime file");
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
      ("CHARLIEBOT_SERVER_DOWN_ALERT_GAP_S", "2".to_string()),
      ("CHARLIEBOT_SERVER_DOWN_ALERT_UPTIME_FILE", uptime.display().to_string()),
      ("TZ", "UTC".to_string()),
    ] {
      env.insert(name.to_string(), value);
    }
    let release = releases.join("abc123");
    fs::create_dir_all(&release).expect("the release directory");
    std::os::unix::fs::symlink("abc123", releases.join("current")).expect("the current link");
    write_executable(
      &release.join("charliebot"),
      filled(CHARLIEBOT).replace("@REAL@", env!("CARGO_BIN_EXE_fake-charliebot")),
    );
    Self { sandbox, clone, home, logs, env, uptime }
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

  fn posts(&self) -> String {
    self.text("posts")
  }

  /// A server log `server_<stamp>.log` whose launch head is fixed and whose tail is `tail`.
  fn server_log(&self, name: &str, tail: &str) {
    let head = "2026-01-01 00:00:00.000 launcher: implementation=rust release=abc123\n";
    fs::write(self.logs.join(name), format!("{head}{tail}")).expect("the server log");
  }

  /// A server log whose last write is `written`: the instant a stop's time names.
  fn server_log_at(&self, name: &str, tail: &str, written: SystemTime) {
    self.server_log(name, tail);
    File::options()
      .write(true)
      .open(self.logs.join(name))
      .expect("the server log")
      .set_modified(written)
      .expect("the log's last write");
  }

  /// The stopped server's log `server_20260101_000000.log` with the launcher's exit line for `rc`.
  /// The exit line's own time is not the stop's: the log's last write, four seconds on, is.
  fn stopped_log(&self, rc: u32) {
    self.server_log_at(
      "server_20260101_000000.log",
      &format!("2026-01-01 00:00:05.000 launcher: server exited rc={rc}\n"),
      at("2026-01-01T00:00:09Z"),
    );
  }

  /// A second launch's log that the home writer fence refused: the server's refusal line as
  /// `server_startup_refused_home_writer_fence` writes it, then the launcher's rc=3 exit line.
  fn refused_log(&self, name: &str) {
    self.server_log(
      name,
      "2026-01-02 00:00:01.123Z [error    ] server/main.rs:317             server_startup_refused_home_writer_fence home=/home/u/.charliebot error=\"server startup refused for home /home/u/.charliebot: home writer fence held by pid 99 (started 2026-01-01T00:00:00Z, purpose 'server startup', argv: /srv/charliebot-prod)\"\n2026-01-02 00:00:02.000 launcher: server exited rc=3\n",
    );
  }

  fn run(&self) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(self.clone.join("scripts/server-down-alert.sh")).arg(OPERATOR);
    harness::run(&mut command)
  }

  fn run_ok(&self) {
    let run = self.run();
    assert_eq!(run.code, 0, "{}", run.describe());
    assert_eq!((run.stdout.as_str(), run.stderr.as_str()), ("", ""), "{}", run.describe());
  }

  fn writer_lock(&self) -> PathBuf {
    self.home.join("state/home_writer.lock")
  }

  /// A process holding an flock on the home's writer lock, as a live server does.
  fn hold_writer_lock(&self) -> Group {
    fs::create_dir_all(self.home.join("state")).expect("the state directory");
    let lock = self.writer_lock();
    let mut command = harness::command("flock", &self.env);
    command.arg(&lock).args(["sleep", "60"]);
    let holder = Group::start(command);
    wait_for(|| lock.exists() && !lock_is_free(&lock, &self.env));
    holder
  }

  /// A process holding the host release lock under a record that names `script`. It takes the lock itself and
  /// stays alive: in a PID namespace, as on a build host, /proc/locks drops a lock whose taker has exited.
  fn hold_release_lock(&self, script: &str) -> Group {
    let record = self.flag("release.lock.holder");
    let body = "printf 'script=%s commit=abc123 pid=%s started=now\\n' \"$1\" \"$$\" > \"$2\"; exec sleep 60";
    let mut command = harness::command("flock", &self.env);
    command.arg("--no-fork").arg(self.flag("release.lock")).args(["bash", "-c", body, "bash"]);
    command.arg(script).arg(&record);
    let holder = Group::start(command);
    wait_for(|| fs::read_to_string(&record).is_ok_and(|text| text.ends_with('\n')));
    holder
  }

  fn spawn_run(&self) -> Child {
    let mut command = harness::command("bash", &self.env);
    command.arg(self.clone.join("scripts/server-down-alert.sh")).arg(OPERATOR);
    harness::spawn(&mut command)
  }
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

/// `text`'s instant as a `SystemTime`, for a log's last write.
fn at(text: &str) -> SystemTime {
  let epoch = DateTime::parse_from_rfc3339(text).expect("the fixture instant").timestamp();
  SystemTime::UNIX_EPOCH + Duration::from_secs(epoch as u64)
}

fn lock_is_free(path: &Path, env: &Env) -> bool {
  let mut command = harness::command("flock", env);
  command.arg("-n").arg(path).arg("true");
  harness::run(&mut command).code == 0
}

fn wait_for(mut done: impl FnMut() -> bool) {
  let deadline = Instant::now() + Duration::from_secs(30);
  while !done() {
    assert!(Instant::now() < deadline, "the condition never held");
    thread::sleep(Duration::from_millis(50));
  }
}

/// The message one successful run leaves: the mention, the stop's time, the start command and the mark.
fn assert_one_message(world: &World, stop_time: &str) {
  let posts = world.posts();
  assert_eq!(posts.lines().count(), 1, "{posts}");
  for part in [
    format!("<@{OPERATOR}>"),
    "stopped unexpectedly".to_string(),
    "is not running".to_string(),
    "still down".to_string(),
    stop_time.to_string(),
    "tmux new-session".to_string(),
    "send-keys".to_string(),
    "start-server.sh".to_string(),
  ] {
    assert!(posts.contains(&part), "{part}: {posts}");
  }
  assert!(!posts.contains("does not start by itself"), "{posts}");
  let log =
    fs::read_to_string(world.logs.join("server_20260101_000000.log")).expect("the server log");
  assert!(log.contains("server-down-alert: sent"), "{log}");
  world.run_ok();
  world.run_ok();
  assert_eq!(world.posts().lines().count(), 1, "later runs send nothing");
}

#[test]
#[ignore = "integration"]
fn a_stop_with_an_exit_line_or_none_gives_one_message() {
  for rc in [143, 137] {
    let world = World::new();
    world.stopped_log(rc);
    world.run_ok();
    assert_one_message(&world, "2026-01-01 00:00:09");
  }

  // No exit line: the stop's time is the log's last write.
  let world = World::new();
  world.server_log("server_20260101_000000.log", "");
  let mtime = fs::metadata(world.logs.join("server_20260101_000000.log"))
    .and_then(|meta| meta.modified())
    .expect("the log's mtime")
    .duration_since(std::time::UNIX_EPOCH)
    .expect("mtime after the epoch")
    .as_secs();
  let stop = DateTime::from_timestamp(mtime as i64, 0)
    .expect("the mtime")
    .format("%Y-%m-%d %H:%M:%S")
    .to_string();
  world.run_ok();
  assert_one_message(&world, &stop);
}

#[test]
#[ignore = "integration"]
fn the_stop_time_is_the_true_instant_in_any_zone() {
  // The launcher's exit line carries no zone: the launcher wrote "2026-01-01 16:13:13" in its pane's
  // America/Los_Angeles, the true instant is 2026-01-02 00:13:13 UTC, and the log's last write names
  // it. The zone the script runs in chooses only how the message shows the instant.
  for (zone, shown) in
    [("UTC", "2026-01-02 00:13:13 UTC"), ("America/Los_Angeles", "2026-01-01 16:13:13 PST")]
  {
    let mut world = World::new();
    world.server_log_at(
      "server_20260101_000000.log",
      "2026-01-01 16:13:13.000 launcher: server exited rc=143\n",
      at("2026-01-02T00:13:13Z"),
    );
    world.env.insert("TZ".to_string(), zone.to_string());
    world.run_ok();
    assert_one_message(&world, shown);
  }
}

#[test]
#[ignore = "integration"]
fn the_reasons_to_stay_quiet_send_nothing() {
  // A deliberate stop: the launcher's rc=0 exit line.
  let world = World::new();
  world.stopped_log(0);
  world.run_ok();
  assert_eq!(world.posts(), "");

  // A stop this script already reported: the mark in the newest log.
  let world = World::new();
  world.server_log(
    "server_20260101_000000.log",
    "2026-01-01 00:00:05.000 launcher: server exited rc=143\n\
     2026-01-01 00:00:09.000 server-down-alert: sent\n",
  );
  world.run_ok();
  assert_eq!(world.posts(), "");

  // A live server holds the home's writer lock.
  let world = World::new();
  world.stopped_log(143);
  let _holder = world.hold_writer_lock();
  world.run_ok();
  assert_eq!(world.posts(), "");

  // A switch holds the host release lock while it stops the old server.
  let world = World::new();
  world.stopped_log(143);
  let _switch = world.hold_release_lock("switch-server.sh");
  world.run_ok();
  assert_eq!(world.posts(), "");

  // A host up for less than five minutes: a boot sends nothing.
  let world = World::new();
  world.stopped_log(143);
  fs::write(&world.uptime, "60.00 0.00\n").expect("a fresh boot's uptime");
  world.run_ok();
  assert_eq!(world.posts(), "");

  // No server log at all.
  let world = World::new();
  world.run_ok();
  assert_eq!(world.posts(), "");
}

#[test]
#[ignore = "integration"]
fn a_server_back_between_the_two_looks_sends_nothing() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SERVER_DOWN_ALERT_GAP_S".to_string(), "4".to_string());
  world.stopped_log(143);
  let mut child = world.spawn_run();
  thread::sleep(Duration::from_millis(1500));
  let _holder = world.hold_writer_lock();
  let status = child.wait().expect("the run ends");
  assert!(status.success());
  assert_eq!(world.posts(), "");
}

#[test]
#[ignore = "integration"]
fn a_stop_under_a_live_release_sh_still_sends() {
  let world = World::new();
  world.stopped_log(143);
  let _release = world.hold_release_lock("release.sh");
  world.run_ok();
  assert_eq!(world.posts().lines().count(), 1, "{}", world.posts());
}

#[test]
#[ignore = "integration"]
fn a_failed_post_leaves_no_mark_and_the_next_run_sends() {
  let world = World::new();
  world.stopped_log(143);
  world.set("slack-fails", "");
  let run = world.run();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!run.stderr.is_empty(), "the failure reaches stderr");
  let log = fs::read_to_string(world.logs.join("server_20260101_000000.log")).expect("the log");
  assert!(!log.contains("server-down-alert: sent"), "{log}");
  let alert = fs::read_to_string(world.logs.join("server-down-alert.log")).expect("the alert log");
  assert_eq!(alert.lines().count(), 1, "{alert}");

  // The same failure again logs no second line; the next run still tries the post.
  world.run();
  let alert = fs::read_to_string(world.logs.join("server-down-alert.log")).expect("the alert log");
  assert_eq!(alert.lines().count(), 1, "{alert}");
  assert_eq!(world.posts().lines().count(), 2, "each run tries the post");

  fs::remove_file(world.flag("slack-fails")).expect("the failure ends");
  world.run_ok();
  assert_eq!(world.posts().lines().count(), 3);
  world.run_ok();
  assert_eq!(world.posts().lines().count(), 3, "the mark stops the retries");
}

#[test]
#[ignore = "integration"]
fn a_new_log_and_a_second_stop_send_a_second_message() {
  let world = World::new();
  world.stopped_log(143);
  world.run_ok();
  assert_eq!(world.posts().lines().count(), 1);
  world.server_log(
    "server_20260102_000000.log",
    "2026-01-02 00:00:05.000 launcher: server exited rc=137\n",
  );
  world.run_ok();
  assert_eq!(world.posts().lines().count(), 2, "{}", world.posts());
}

#[test]
#[ignore = "integration"]
fn a_refused_launch_log_is_not_the_judged_log() {
  // A serving launch's rc=0 exit (a deliberate stop), then a refused launch's newer log: no message.
  let world = World::new();
  world.stopped_log(0);
  world.refused_log("server_20260102_000000.log");
  world.run_ok();
  assert_eq!(world.posts(), "");

  // A serving launch's rc=143 exit, then a refused launch's newer log: one message with the serving
  // launch's stop time; the next run sends nothing.
  let world = World::new();
  world.stopped_log(143);
  world.refused_log("server_20260102_000000.log");
  world.run_ok();
  assert_one_message(&world, "2026-01-01 00:00:09");
  assert!(!world.posts().contains("2026-01-02"), "{}", world.posts());

  // A newest log that ends rc=3 without the refusal line is no refused launch: one message.
  let world = World::new();
  world.server_log_at(
    "server_20260101_000000.log",
    "2026-01-01 00:00:05.000 launcher: server exited rc=3\n",
    at("2026-01-01T00:00:09Z"),
  );
  world.run_ok();
  assert_one_message(&world, "2026-01-01 00:00:09");
}

#[test]
#[ignore = "integration"]
fn a_held_writer_lock_reads_no_log() {
  let world = World::new();
  // A log whose read never ends: a run beside a serving server must not open it.
  std::os::unix::fs::symlink("/dev/zero", world.logs.join("server_20260101_000000.log"))
    .expect("the endless log");
  let _holder = world.hold_writer_lock();
  world.run_ok();
  assert_eq!(world.posts(), "");
}

#[test]
#[ignore = "integration"]
fn the_run_takes_neither_lock() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SERVER_DOWN_ALERT_GAP_S".to_string(), "4".to_string());
  world.stopped_log(143);
  let mut child = world.spawn_run();
  thread::sleep(Duration::from_millis(1500));
  for path in [world.writer_lock(), world.flag("release.lock")] {
    if let Some(parent) = path.parent() {
      fs::create_dir_all(parent).expect("the lock's directory");
    }
    assert!(lock_is_free(&path, &world.env), "{} is taken", path.display());
  }
  let status = child.wait().expect("the run ends");
  assert!(status.success());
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
fn a_home_whose_config_does_not_parse_still_gets_the_message() {
  let mut world = World::new();
  let requests = proxy(&mut world);
  world.stopped_log(143);
  fs::write(world.home.join("config.yaml"), "server:\n  port: 1\nsecret: [unclosed\n")
    .expect("a config that does not parse");
  fs::write(world.home.join("credentials.yaml"), "slack:\n  bot_token: synthetic-bot\n")
    .expect("the credentials");
  world.set("slack-real", "");
  let run = world.run();
  assert_eq!(run.code, 0, "{}", run.describe());

  // The real `slack request` passed every read of the home and reached the network.
  let seen = requests.lock().expect("the request list").clone();
  assert!(!seen.is_empty(), "no request reached the proxy");
  assert!(seen.iter().all(|line| line == "CONNECT slack.com:443 HTTP/1.1"), "{seen:?}");
  let posts = world.posts();
  assert!(posts.contains("chat.postMessage"), "{posts}");
  assert!(posts.contains(&format!("<@{OPERATOR}>")), "{posts}");
  // The post failed at the proxy, so no mark; the failure is logged once.
  let log = fs::read_to_string(world.logs.join("server_20260101_000000.log")).expect("the log");
  assert!(!log.contains("server-down-alert: sent"), "{log}");
  assert!(world.logs.join("server-down-alert.log").is_file());
}
