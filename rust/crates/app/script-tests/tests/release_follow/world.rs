//! The follower's test world: a throwaway runtime clone of a bare origin, a release root, a log root and stubs for gh,
//! curl and the live release's `charliebot`. The commits carry stub release.sh and switch-server.sh, which record
//! each call and write the logs the real ones write. Nothing reaches a live server.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_shell_harness::{self as harness, Env, Sandbox};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

use super::shared_world::{git, git_identity};

const WAIT: Duration = Duration::from_secs(30);

/// The release's `charliebot`: the two switch-helper reads the follower makes.
const HELPER: &str = r#"#!/usr/bin/env bash
[ "$1 $2" != "config get" ] || { echo '{"host":"127.0.0.1","port":4567}'; exit 0; }
case "$3" in
  config) echo 4567 ;;
  access-key) echo key > "$5" ;;
esac
exit 0
"#;

const RELEASE: &str = r#"#!/usr/bin/env bash
echo "release $*" >> "$STATE/calls"
echo "token ${CHARLIEBOT_RUN_TOKEN:-none}" >> "$STATE/calls"
[ ! -e "$STATE/locked" ] || { echo "host release lock /test is held"; exit 1; }
sleep "$(cat "$STATE/release_sleep" 2> /dev/null || echo 0)"
rc=$(cat "$STATE/release_rc" 2> /dev/null || echo 0)
[ "$rc" = 0 ] || { cat "$STATE/release_said" 2> /dev/null || echo "release refused"; exit "$rc"; }
mkdir -p "$CHARLIEBOT_RELEASES_DIR/$1"
cp "$STATE/helper" "$CHARLIEBOT_RELEASES_DIR/$1/charliebot"
touch "$CHARLIEBOT_RELEASES_DIR/$1/charliebot-server"
"#;

// Arguments are recorded whole, so a test sees any override flag. `$STATE/hold` keeps the switch running while it
// exists; `$STATE/locked` refuses it with the host release lock's text; `$STATE/server_lines` are appended to the
// new server's log. `$STATE/loop_status` and `loop_pid` rewrite the
// improve loops' state files as the new server's takeover would. `$STATE/refusal_log` is a switch that ends before the
// new server serves: its text is the switch log and it exits 1, after `$STATE/refusal_sleep` seconds.
// `$STATE/version_delay` arms `$STATE/version_delay_active` on each refusal: the old release's version answer then
// takes that many seconds, and a read whose -m is shorter fails as a timeout would.
const SWITCH: &str = r#"#!/usr/bin/env bash
echo "switch $*" >> "$STATE/calls"
echo "token ${CHARLIEBOT_RUN_TOKEN:-none}" >> "$STATE/calls"
[ ! -e "$STATE/locked" ] || { echo "host release lock /test is held"; exit 1; }
while [ -e "$STATE/hold" ]; do sleep 0.05; done
stamp=$(date +%Y%m%d_%H%M%S)
log="$CHARLIEBOT_LOG_DIR/switch_$stamp.log"
echo "switch log: $log"
if [ -e "$STATE/refusal_log" ] && cp "$STATE/refusal_log" "$log"; then
  sleep "$(cat "$STATE/refusal_sleep" 2> /dev/null || echo 0)"
  [ ! -e "$STATE/version_delay" ] || cp "$STATE/version_delay" "$STATE/version_delay_active"
  exit 1
fi
echo "$(date '+%Y-%m-%d %H:%M:%S.%3N') switch: stopping the old server, pid 1" > "$log"
[ ! -e "$STATE/settings_lines" ] || cat "$STATE/settings_lines" >> "$log"
echo "SWITCH COMPLETE" >> "$log"
rc=$(cat "$STATE/switch_rc" 2> /dev/null || echo 0)
if [ "$rc" = 2 ]; then
  previous=$(basename "$(readlink "$CHARLIEBOT_RELEASES_DIR/current")")
  echo "switch: switched back: rust $previous serves port 1" >> "$log"
fi
[ "$rc" = 0 ] || { echo "switch ended $rc"; exit "$rc"; }
away=$(cat "$STATE/away" 2> /dev/null || echo 1)
server="$CHARLIEBOT_LOG_DIR/server_$stamp.$RANDOM.log"
request() {
  echo "$(date -u -d "+$away seconds" '+%Y-%m-%d %H:%M:%S.%3N')Z [info] server/request_log.rs http_request $*"
}
{
  request "method=GET path=/api/internal/version status=200 duration_ms=1 forwarded_for=-"
  if [ -e "$STATE/first_list_status" ]; then
    request "method=GET path=/api/sessions/ status=$(cat "$STATE/first_list_status") duration_ms=5 x"
  fi
  request "method=GET path=/api/sessions/ status=200 duration_ms=$(cat "$STATE/list_ms" 2> /dev/null || echo 5) x"
  cat "$STATE/server_lines" 2> /dev/null
} > "$server"
ln -sfn "$server" "$CHARLIEBOT_LOG_DIR/server-latest.log"
ln -sfn "$CHARLIEBOT_RELEASES_DIR/$2" "$CHARLIEBOT_RELEASES_DIR/current"
if [ -e "$STATE/loop_status" ]; then
  lstatus=$(cat "$STATE/loop_status")
  lpid=$(cat "$STATE/loop_pid" 2> /dev/null || true)
  for s in "$CHARLIEBOT_HOME"/sessions/*/loops/*/state.json; do
    [ -e "$s" ] || continue
    sed -i -e "s/\"status\":\"[^\"]*\"/\"status\":\"$lstatus\"/" -e "s/\"server_pid\":[0-9]*/\"server_pid\":${lpid:-0}/" "$s"
  done
fi
exit "$rc"
"#;

/// The check names dev/required-checks.txt declares at every test commit, in the file's own order.
const REQUIRED_NAMES: [&str; 6] = [
  "frontend-test",
  "release-build",
  "rust-test",
  "rust-lint",
  "rust-integration",
  "node-integration",
];

/// dev/required-checks.txt as the test commits carry it.
const REQUIRED_CHECKS: &str = "\
# The required checks of the test repository.
frontend-test
release-build
rust-test
rust-lint
rust-integration release-only
node-integration release-only
";

/// The check-runs rows the stub's gh api answers: every required name green, or `fail` red.
fn check_runs_tsv(fail: Option<&str>) -> String {
  REQUIRED_NAMES
    .iter()
    .enumerate()
    .map(|(index, name)| {
      let conclusion = if Some(*name) == fail { "failure" } else { "success" };
      format!("{name}\tcompleted\t{conclusion}\thttp://checks/{name}\t{}\n", 300 + index)
    })
    .collect()
}

/// The workflow-run rows that close every check suite above: completed pushes, none cancelled.
fn workflow_runs_tsv() -> String {
  (0..REQUIRED_NAMES.len())
    .map(|index| format!("{}\tpush\tcompleted\tsuccess\n", 300 + index))
    .collect()
}

pub struct World {
  pub sandbox: Sandbox,
  pub state: PathBuf,
  pub releases: PathBuf,
  pub logs: PathBuf,
  pub origin: PathBuf,
  work: PathBuf,
  script: PathBuf,
  pub env: Env,
  runs: Vec<Value>,
}

/// A started follower and the file its output lands in.
pub struct Follower {
  child: Child,
  out: PathBuf,
}

impl World {
  pub fn new() -> Self {
    let sandbox = Sandbox::new();
    let state = sandbox.dir("state");
    let origin = sandbox.dir("origin.git");
    let work = sandbox.dir("work");
    let releases = sandbox.dir("releases");
    let logs = sandbox.dir("logs");
    let home = sandbox.dir("home");
    let follower = sandbox.dir("follower/scripts");
    sandbox.dir("follower/scripts/release");
    sandbox.dir("follower/scripts/switch");
    for name in [
      "release-follow.sh",
      "home-paths.sh",
      "release.sh",
      "release/executor.sh",
      "release/required-checks.sh",
      "release/ci-run.sh",
      "release/follow-reads.sh",
      "switch/talk-open.sh",
      "switch/backup-alive.sh",
    ] {
      harness::copy_file(&harness::repo_root().join("scripts").join(name), &follower.join(name));
    }
    let mut env = sandbox.env();
    env.extend(git_identity("release-follow"));
    for (key, value) in [
      ("STATE", state.display().to_string()),
      ("TMPDIR", sandbox.dir("tmp").display().to_string()),
      ("CHARLIEBOT_HOME", home.display().to_string()),
      ("CHARLIEBOT_RELEASES_DIR", releases.display().to_string()),
      ("CHARLIEBOT_LOG_DIR", logs.display().to_string()),
      ("CHARLIEBOT_RELEASE_LOG_DIR", sandbox.dir("release-logs").display().to_string()),
      ("CHARLIEBOT_RELEASE_FOLLOW_POLL_S", "0.1".to_string()),
      ("CHARLIEBOT_RELEASE_FOLLOW_RENDER_S", "0".to_string()),
      // The host's own load and the clock never hold a test.
      ("CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX", "100000".to_string()),
      ("CHARLIEBOT_RELEASE_FOLLOW_IO_MAX", "101".to_string()),
      ("CHARLIEBOT_RELEASE_FOLLOW_QUIET_START", "0".to_string()),
      ("CHARLIEBOT_RELEASE_FOLLOW_QUIET_END", "0".to_string()),
      // The host's free disk never holds a test.
      ("CHARLIEBOT_RELEASE_FOLLOW_DISK_MIN_GIB", "0".to_string()),
    ] {
      env.insert(key.to_string(), value);
    }
    env.remove("CHARLIEBOT_RUN_TOKEN");
    // gh answers the reads release-follow.sh makes: run lists from the run records, the check-run APIs
    // from $STATE TSV files, the repository slug as test/repo. GraphQL requests fail as on a used-up hourly limit.
    // $STATE/gh_down fails every read but the REST root and the start's repository read, so a follower starts and then
    // cannot read the check runs.
    sandbox.stub(
      "gh",
      r#"[ "$1 $2" = "api /" ] && exit 0
case "$1 $2" in
  "api repos/{owner}/{repo}") echo "test/repo"; exit 0 ;;
  "auth status"|"repo view"|"api graphql") echo "GraphQL: API rate limit already exceeded for user ID 1." >&2; exit 1 ;;
esac
[ ! -e "$STATE/gh_down" ] || exit 1
commit=""; prev=""
for a in "$@"; do
  case "$prev" in --commit) commit=$a ;; --limit) limit=$a ;; esac
  prev=$a
done
case "$1 $2" in
  "run list")
    head -n "$limit" "$STATE/ci_$commit.txt" 2> /dev/null
    exit 0 ;;
  "run view") echo true; exit 0 ;;
  "api "*)
    endpoint=""
    for a in "$@"; do case "$a" in repos/*) endpoint=$a ;; esac; done
    case "$endpoint" in
      */workflows/ci.yml/runs\?*)
        since=${endpoint#*created=%3E%3D}; since=${since%%&*}
        jq -r --arg since "$since" --argjson page "${endpoint##*&page=}" \
          '[reverse[] | select(.conclusion == "success" and .createdAt >= $since)]
            | .[($page - 1) * 100 : $page * 100][] | .headSha' "$STATE/ci.yml" ;;
      */jobs\?*)
        case "$endpoint" in
          *'&page=1') cat "$STATE/jobs_first" 2> /dev/null || printf 'release-build\tsuccess\n' ;;
          *'&page=2') printf 'release-build\tsuccess\n' ;;
        esac ;;
      *check-runs*)
        sha=${endpoint#*commits/}; sha=${sha%%/*}
        cat "$STATE/check_runs_$sha.tsv" 2> /dev/null || cat "$STATE/check_runs.tsv" ;;
      *actions/runs*)
        sha=${endpoint#*head_sha=}; sha=${sha%%&*}
        cat "$STATE/workflow_runs_$sha.tsv" 2> /dev/null || cat "$STATE/workflow_runs.tsv" ;;
    esac
    exit 0 ;;
esac
exit 1
"#,
    );
    sandbox.stub(
      "curl",
      r#"out=""; url=""; timeout=0
while [ $# -gt 0 ]; do
  case "$1" in -o) out=$2; shift ;; -m) timeout=$2; shift ;; http*) url=$1 ;; esac
  shift
done
[ ! -e "$STATE/down" ] || { printf 000; exit 7; }
case "$url" in
  */api/internal/version)
    if [ -e "$STATE/version_delay_active" ]; then
      delay=$(cat "$STATE/version_delay_active")
      [ "$delay" -le "$timeout" ] || { printf 000; exit 28; }
      touch "$STATE/version_reading"
      sleep "$delay"
      rm -f "$STATE/version_delay_active"
    fi ;;
  */runs?*) printf '{"items":[{"id":"r1","kind":"%s"}],"next_cursor":null}\n' "$(cat "$STATE/run_kind")" ;;
  */api/sessions/) echo '[{"id":"s1"}]' > "$out" ;;
esac
printf 200
"#,
    );
    // The listener on the server's port uses $STATE/listen_pid or 222 by default.
    sandbox.stub(
      "ss",
      r#"case "$*" in
  *"sport = :"*) pid=$(cat "$STATE/listen_pid" 2> /dev/null || echo 222)
    echo "tcp LISTEN 0 4096 127.0.0.1:4567 0.0.0.0:* users:((\"charliebot-server\",pid=$pid,fd=3))" ;;
esac
exit 0
"#,
    );
    harness::write_executable(&state.join("helper"), HELPER);

    git(&env, &origin, &["init", "-q", "--bare", "-b", "main"]);
    git(&env, &work, &["init", "-q", "-b", "main"]);
    git(&env, &work, &["remote", "add", "origin", &origin.display().to_string()]);
    fs::create_dir_all(work.join("scripts")).expect("the scripts directory");
    fs::create_dir_all(work.join("dev")).expect("the dev directory");
    harness::write_executable(&work.join("scripts/release.sh"), RELEASE);
    harness::write_executable(&work.join("scripts/switch-server.sh"), SWITCH);
    fs::write(work.join("dev/required-checks.txt"), REQUIRED_CHECKS).expect("the required checks");
    git(&env, &work, &["add", "-A"]);
    git(&env, &work, &["commit", "-qm", "chore: base"]);
    git(&env, &work, &["push", "-q", "origin", "main"]);
    let base = git(&env, &work, &["rev-parse", "HEAD"]);
    let runtime = sandbox.root().join("runtime");
    git(
      &env,
      sandbox.root(),
      &["clone", "-q", &origin.display().to_string(), &runtime.display().to_string()],
    );
    env.insert("CHARLIEBOT_REPO_ROOT".to_string(), runtime.display().to_string());
    fs::create_dir(releases.join(&base)).expect("the live release");
    harness::copy_file(&state.join("helper"), &releases.join(&base).join("charliebot"));
    symlink(releases.join(&base), releases.join("current")).expect("the current link");
    let script = follower.join("release-follow.sh");
    let world =
      Self { sandbox, state, releases, logs, origin, work, script, env, runs: Vec::new() };
    world.write_runs();
    world
  }

  /// Lands one commit on main that writes `path`, and returns it. Its checks have not run.
  pub fn land(&mut self, subject: &str, path: &str) -> String {
    let file = self.work.join(path);
    fs::create_dir_all(file.parent().expect("a parent")).expect("the directory");
    fs::write(&file, subject).expect("the changed file");
    git(&self.env, &self.work, &["add", "-A"]);
    git(&self.env, &self.work, &["commit", "-qm", subject]);
    git(&self.env, &self.work, &["push", "-q", "origin", "main"]);
    git(&self.env, &self.work, &["rev-parse", "HEAD"])
  }

  /// Records a finished ci.yml run on `commit`.
  pub fn checks(&mut self, commit: &str, conclusion: &str) {
    let number = self.runs.len();
    self.runs.push(json!({"databaseId": 1000 + number, "headSha": commit, "status": "completed",
      "conclusion": conclusion, "event": "push",
      "createdAt": format!("2099-01-01T00:{:02}:{:02}Z", number / 60, number % 60)}));
    self.write_runs();
  }

  /// `land` followed by green checks.
  pub fn land_green(&mut self, subject: &str, path: &str) -> String {
    let commit = self.land(subject, path);
    self.checks(&commit, "success");
    commit
  }

  /// The required check runs of `commit` answer with `fail` red, or all green when None.
  pub fn set_check_runs(&self, commit: &str, fail: Option<&str>) {
    self.set(&format!("check_runs_{commit}.tsv"), &check_runs_tsv(fail));
  }

  fn write_runs(&self) {
    self.set("ci.yml", &Value::from(self.runs.clone()).to_string());
    // gh run list --commit answers the commit's newest-first push and manual runs as id, status, conclusion.
    let mut by_commit: BTreeMap<String, Vec<String>> = Default::default();
    for run in self.runs.iter().rev() {
      let event = run["event"].as_str().unwrap_or_default();
      if event != "push" && event != "workflow_dispatch" {
        continue;
      }
      let sha = run["headSha"].as_str().unwrap_or_default().to_string();
      let row = format!(
        "{}\t{}\t{}\n",
        run["databaseId"],
        run["status"].as_str().unwrap_or_default(),
        run["conclusion"].as_str().unwrap_or_default()
      );
      by_commit.entry(sha).or_default().push(row);
    }
    for (sha, rows) in by_commit {
      self.set(&format!("ci_{sha}.txt"), &rows.concat());
    }
    self.set("check_runs.tsv", &check_runs_tsv(None));
    self.set("workflow_runs.tsv", &workflow_runs_tsv());
  }

  /// Writes a stub's control file.
  pub fn set(&self, name: &str, text: &str) {
    // A rename, so a running stub never reads a half-written file.
    let staged = self.state.join(format!("{name}.staged"));
    fs::write(&staged, text).expect("the control file");
    fs::rename(staged, self.state.join(name)).expect("the control file");
  }

  /// The calls the stubs recorded that start with `verb`, without it.
  pub fn calls(&self, verb: &str) -> Vec<String> {
    let text = fs::read_to_string(self.state.join("calls")).unwrap_or_default();
    let prefix = format!("{verb} ");
    text.lines().filter_map(|line| line.strip_prefix(&prefix)).map(String::from).collect()
  }

  pub fn switches(&self) -> Vec<String> {
    self.calls("switch")
  }

  pub fn start(&self, name: &str, args: &[&str]) -> Follower {
    let out = self.sandbox.root().join(format!("{name}.out"));
    let file = File::create(&out).expect("the output file");
    let mut command = harness::command("bash", &self.env);
    command.arg(&self.script).args(args).stdin(Stdio::null());
    command.stdout(file.try_clone().expect("the output file")).stderr(file);
    Follower { child: harness::spawn(&mut command), out }
  }
}

/// Waits until `done` holds.
pub fn until(what: &str, done: impl Fn() -> bool) {
  let end = Instant::now() + WAIT;
  while !done() {
    assert!(Instant::now() < end, "timed out waiting for {what}");
    thread::sleep(Duration::from_millis(50));
  }
}

impl Follower {
  pub fn output(&self) -> String {
    fs::read_to_string(&self.out).unwrap_or_default()
  }

  pub fn says(&self, text: &str) {
    self.says_within(text, WAIT.as_secs());
  }

  /// Waits up to `secs` for the output to contain `text`.
  pub fn says_within(&self, text: &str, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !self.output().contains(text) {
      assert!(Instant::now() < end, "the follower never said {text:?}:\n{}", self.output());
      thread::sleep(Duration::from_millis(50));
    }
  }

  pub fn terminate(&self) {
    // The pid is this test's own child, not yet reaped.
    kill(Pid::from_raw(self.child.id().cast_signed()), Signal::SIGTERM).expect("signal the child");
  }

  pub fn terminate_both(&self) {
    let id = self.child.id();
    let children =
      fs::read_to_string(format!("/proc/{id}/task/{id}/children")).expect("the children");
    let worker = children
      .split_whitespace()
      .find(|pid| {
        fs::read_to_string(format!("/proc/{pid}/cmdline"))
          .is_ok_and(|line| line.contains("release-follow.sh"))
      })
      .expect("the worker");
    kill(Pid::from_raw(worker.parse().expect("a pid")), Signal::SIGTERM)
      .expect("signal the worker");
    self.terminate();
  }

  /// Kills the first process alone and reaps it: the script reads a zombie as alive.
  pub fn kill(&mut self) {
    self.child.kill().expect("kill the child");
    self.child.wait().expect("reap the child");
  }

  /// Waits for a zero exit and returns the whole output.
  pub fn output_at_end(self) -> String {
    let out = self.out.clone();
    let (code, last) = self.end();
    assert_eq!(code, 0, "{last}");
    fs::read_to_string(out).unwrap_or_default()
  }

  /// Waits for the exit and returns its code and last output line.
  pub fn end(mut self) -> (i32, String) {
    let end = Instant::now() + WAIT;
    let status = loop {
      if let Some(status) = self.child.try_wait().expect("wait for the follower") {
        break status;
      }
      assert!(Instant::now() < end, "the follower did not end:\n{}", self.output());
      thread::sleep(Duration::from_millis(50));
    };
    let last = self.output().lines().last().unwrap_or_default().to_string();
    (status.code().expect("an exit code"), last)
  }
}
