//! One improve run: `dev/improve/remote-launch.sh` on this host. A round then runs
//! `dev/improve/remote-runner.sh` on the remote host. A fake `ssh` records its arguments and runs the remote side
//! locally. Fake `claude`, `codex`, `systemd-run`, `systemctl` and `cargo` record what they receive, so each test checks
//! the run's contract without a network, a server or a real remote host.
//!
//! The tests that assert a bound on time measure it: the approval preflight must finish inside five seconds.

mod boundary_refused;
mod evidence_age;
mod load_gate;
mod memory_gate;
mod oom_score;
#[path = "../common/world.rs"]
mod shared_world;
mod side_binary;
mod trim;
mod world;

use std::fs::{self, File, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use charliebot_agents::runner::{AgentRunner, RunRequest};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use charliebot_backends::drivers::claude_code::test_support::default_backend;
use charliebot_core::proc_identity::{is_process_gone, parse_stat_fields};
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{BackendLifecycle, LaunchArgs, RemoteLaunch};
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec};
use charliebot_store::run_records::RunKind;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use world::{
  CODEX_REFRESH_TOKEN, DIRECTION, GATEWAY_TOKEN, INSTRUCTIONS, LOCAL_CLAUDE_VERSION,
  LOGIN_REFRESH_TOKEN, LOGIN_TOKEN, NEWER_RULE, PARENT_ID, PINNED_RULE, REMOTE_HOST,
  REVIEW_CREDENTIAL, REVIEW_KEY, REVIEW_LOGIN_TOKEN, SESSION_ID, SUBSCRIPTION_REVIEW_TYPE,
  SYNTHETIC_PROBE_ANSWER, TRIM_SYSTEMCTL_STUB, World,
};

/// The prompt the server writes to the launcher's standard input for a plain-text run.
const PROMPT: &str = "Improve one topic in the performance direction.\nReply with the word OK.\n";

fn stderr(run: &Run) -> String {
  run.stderr.clone()
}

/// Whether the list names `path`, bare or with the branch that carries it.
fn lists_path(list: &str, path: &str) -> bool {
  list.lines().any(|line| line == path || line.starts_with(&format!("{path}\t")))
}

/// The list's line of a committed local-only claim: the claimant's commit, `commit`, is the fourth field.
fn local_only_line(path: &str, branch: &str, commit: &str) -> String {
  format!("{path}\t{branch}\tlocal-only\t{commit}")
}

/// The list's line of a committed claim on a path that origin/main lacks, on a branch that origin lacks: the
/// absent and local-only fields are both set, and the claimant's commit is the fourth field.
fn absent_local_only_line(path: &str, branch: &str, commit: &str) -> String {
  format!("{path}\t{branch}\tabsent-on-origin-main,local-only\t{commit}")
}

/// The commit that `branch` holds in `repo`, which shares its refs with every checkout of it.
fn branch_tip(world: &World, repo: &Path, branch: &str) -> String {
  world.git(repo, &["rev-parse", &format!("refs/heads/{branch}")])
}

/// A process that works in `clone`, as a round's worker does, so the clone's checked-out branch is live.
fn clone_process(clone: &Path) -> Child {
  let process = Command::new("bash")
    .arg("-c")
    .arg("exec sleep 30")
    .current_dir(clone)
    .spawn()
    .expect("the clone process");
  let cwd = format!("/proc/{}/cwd", process.id());
  assert!(
    wait_until(Duration::from_secs(5), || fs::read_link(&cwd).is_ok_and(|target| target == clone)),
    "the clone process did not enter the clone"
  );
  process
}

/// A clone of another direction on its own topic branch, one commit ahead of origin/main, which origin does not have.
/// It returns the clone and the in-flight line that the scan names for the topic's change.
fn topic_clone(world: &World, name: &str) -> (PathBuf, String) {
  let clone = world.other_direction_clone(name);
  let branch = format!("improve/{name}/topic");
  world.git(&clone, &["switch", "-q", "-c", &branch]);
  fs::write(clone.join(MAIN_FILE), "changed\n").expect("the topic's change");
  world.git(&clone, &["add", "-A"]);
  world.git(&clone, &["commit", "-q", "-m", "synthetic topic"]);
  let tip = world.git(&clone, &["rev-parse", "HEAD"]);
  let line = local_only_line(MAIN_FILE, &branch, &tip);
  (clone, line)
}

/// Whether `condition` holds within `limit`, polled until it does.
fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
  let start = Instant::now();
  while start.elapsed() < limit {
    if condition() {
      return true;
    }
    std::thread::sleep(Duration::from_millis(20));
  }
  condition()
}

/// Removes the evidence directory of the newest round that `world` launched for DIRECTION. Two launches in one UTC minute
/// name one evidence directory, which the runner refuses to reuse, so a test that launches again calls this between the
/// launches, as a round started in a later minute would find no directory of its stamp.
fn remove_newest_round_evidence(world: &World) {
  let root = world.remote_home.join("improve").join(DIRECTION).join("evidence");
  // A round's directory is named by its start stamp, which begins with the date; other entries are not rounds.
  let newest = fs::read_dir(&root)
    .expect("the round's evidence root")
    .map(|entry| entry.expect("an evidence entry").path())
    .filter(|path| {
      path.is_dir() && path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("2"))
    })
    .max()
    .expect("the first round left an evidence directory");
  fs::remove_dir_all(&newest).expect("the first round's evidence directory");
}

/// Removes every round directory of DIRECTION's remote evidence root that is not named in `keep`, so a test keeps the
/// rounds it fixed and sheds the rounds that its launches made, as `remove_newest_round_evidence` does for the newest.
fn remove_launch_rounds(world: &World, keep: &[&str]) {
  let root = world.remote_home.join("improve").join(DIRECTION).join("evidence");
  for entry in fs::read_dir(&root).expect("the round's evidence root") {
    let path = entry.expect("an evidence entry").path();
    let name = path.file_name().expect("an evidence name").to_string_lossy().into_owned();
    if path.is_dir() && name.starts_with('2') && !keep.contains(&name.as_str()) {
      fs::remove_dir_all(&path).expect("a launch's round evidence directory");
    }
  }
}

/// A round that names stream-json input is refused at once. The launcher copies its whole stdin before it starts the
/// round, and the server holds that stdin open, so the refusal has to come before the first read.
#[test]
#[ignore = "integration"]
fn a_round_that_names_stream_json_input_is_refused_before_stdin_is_read() {
  let world = World::new();
  let mut arguments = world.agent_arguments();
  arguments.extend(["--input-format".to_string(), "stream-json".to_string()]);
  let mut child = world
    .launcher_command_for(&world.env(), &arguments)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  // The write end stays open, as the server holds it.
  let _held_stdin = child.stdin.take();
  let started = Instant::now();
  let status = loop {
    if let Some(status) = child.try_wait().unwrap() {
      break status;
    }
    if started.elapsed() > Duration::from_secs(1) {
      child.kill().unwrap();
      panic!("the launcher waited on its stdin for more than one second");
    }
    std::thread::sleep(Duration::from_millis(10));
  };
  let output = child.wait_with_output().unwrap();
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(status.code(), Some(1), "{stderr}");
  assert!(stderr.contains("plain prompt on a closed stdin"), "{stderr}");
}

/// The record that the launch copied back for the newest round: `round-continuations.txt`, when the round's evidence
/// holds one.
fn local_round_record(world: &World) -> Option<String> {
  let newest = fs::read_dir(world.local_evidence())
    .expect("the local evidence root")
    .map(|entry| entry.expect("an evidence entry").path())
    .filter(|path| {
      path.is_dir() && path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('2'))
    })
    .max()
    .expect("the round left an evidence directory");
  fs::read_to_string(newest.join("round-continuations.txt")).ok()
}

/// A claude round whose turns end before the final report: the first turn names its session and writes no report.
fn round_with_reportless_claude(world: &World, report: &str) -> Run {
  let prompt = world.sandbox.root().join("prompt.txt");
  fs::write(&prompt, PROMPT).expect("the prompt");
  let mut env = world.env();
  env.insert("FAKE_CLAUDE_STDIN".to_string(), world.claude_stdin.display().to_string());
  env.insert("FAKE_CLAUDE_REPORT".to_string(), report.to_string());
  env.insert("FAKE_CLAUDE_SESSION".to_string(), "synthetic-claude-session".to_string());
  let mut arguments = world.agent_arguments();
  arguments.extend(["--session-id".to_string(), "synthetic-claude-session".to_string()]);
  let stdin = File::open(&prompt).expect("open the prompt");
  harness::run_with_stdin(&mut world.launcher_command_for(&env, &arguments), Stdio::from(stdin))
}

/// A round prompt whose dispatch note holds the settled items section: the goal holds the note under `## Session note`,
/// and the worker prompt's next section follows it.
const PROMPT_WITH_SETTLED_ITEMS: &str = concat!(
  "Improve one topic in the performance direction.\n\n",
  "## Session note\n\n",
  "The ux line settled one item.\n\n",
  "### Settled items\n\n",
  "- The transient toast overlap ruled acceptable for #5750, #5754 and #5766.\n\n",
  "## Iteration Reports\n",
);
/// The section of `PROMPT_WITH_SETTLED_ITEMS`, as the launch carries it.
const SETTLED_ITEMS_SECTION: &str = "### Settled items\n\n- The transient toast overlap ruled acceptable for #5750, #5754 and #5766.\n";

/// Launches one round with `prompt` on its standard input and returns the run and the settled.md that claude saw in
/// the round's launch directory, when there was one. The prompt that claude received is at `world.claude_stdin`.
fn launch_with_prompt(world: &World, prompt: &str) -> (Run, Option<String>) {
  let prompt_file = world.sandbox.root().join("prompt.txt");
  fs::write(&prompt_file, prompt).expect("the prompt");
  let settled = world.sandbox.root().join("claude-settled.md");
  let mut env = world.env();
  env.insert("FAKE_CLAUDE_STDIN".to_string(), world.claude_stdin.display().to_string());
  env.insert("FAKE_CLAUDE_SETTLED".to_string(), settled.display().to_string());
  let stdin = File::open(&prompt_file).expect("open the prompt");
  let mut command = world.launcher_command(&env);
  let run = harness::run_with_stdin(&mut command, Stdio::from(stdin));
  let received =
    settled.exists().then(|| fs::read_to_string(&settled).expect("the settled.md that claude saw"));
  (run, received)
}

#[test]
#[ignore = "integration"]
fn a_prompt_with_two_settled_items_sections_stops_the_launch_before_any_send() {
  let world = World::new();
  let doubled = format!("{PROMPT_WITH_SETTLED_ITEMS}{PROMPT_WITH_SETTLED_ITEMS}");
  let (run, settled) = launch_with_prompt(&world, &doubled);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(stderr(&run).contains("holds 2"), "the refusal names no count:\n{}", run.describe());
  assert!(
    !world.claude_ran(),
    "the launch sent the round after a refused note:\n{}",
    run.describe()
  );
  assert_eq!(settled, None, "{}", run.describe());
}

/// The skills bullet of the instructions a round receives (prompts/task_base.md renders it).
const SKILLS_DISCOVERY: &str = "- Before you act, read the skills that match the repository or the task \
  (`~/.claude/skills/<name>/SKILL.md`, `~/.agents/skills/<name>/SKILL.md`).\n";
/// A direction's prompt on standard input: its skill path is relative, and a git ref names a commit's tree.
const TASK_BODY: &str =
  "Take one rule from `skills/writing-style/genres/code.md`, and read origin/main:skills/x too.\n";

/// Launches one round with `instructions` as its instructions file and `prompt` on its standard input, and returns the
/// instructions and the prompt that the round's claude received.
fn launch_with_skill_roots(world: &World, instructions: &str, prompt: &str) -> (String, String) {
  fs::write(&world.instructions, instructions).expect("the instructions file");
  let prompt_file = world.sandbox.root().join("prompt.txt");
  fs::write(&prompt_file, prompt).expect("the prompt");
  let recorded = world.sandbox.root().join("claude-instructions.md");
  let mut env = world.env();
  env.insert("FAKE_CLAUDE_INSTRUCTIONS".to_string(), recorded.display().to_string());
  env.insert("FAKE_CLAUDE_STDIN".to_string(), world.claude_stdin.display().to_string());
  let stdin = File::open(&prompt_file).expect("open the prompt");
  let mut command = world.launcher_command(&env);
  let run = harness::run_with_stdin(&mut command, Stdio::from(stdin));
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.claude_ran(), "the fake claude did not run:\n{}", run.describe());
  let received_instructions =
    fs::read_to_string(&recorded).expect("the instructions that claude received");
  let received_prompt =
    fs::read_to_string(&world.claude_stdin).expect("the prompt that claude received");
  (received_instructions, received_prompt)
}

/// Host skill roots that a round's instructions must not leave in their text.
const STALE_ROOTS: [&str; 3] = ["~/.claude/skills", "~/.agents/skills", "$CHARLIEBOT_HOME/skills"];

#[test]
#[ignore = "integration"]
fn a_round_worker_whose_parent_is_a_cron_session_still_runs_over_ssh() {
  let world = World::new();
  // The worker's metadata names PARENT_ID as its task_parent_id, and the cron task file binds
  // PARENT_ID. This run is therefore a round even though a cron session is one link away.
  let approval = world.sandbox.root().join("approval-needed");
  fs::write(&approval, "1\n").expect("the approval marker");
  let mut env = world.env();
  env.insert("SSH_APPROVAL_FILE".to_string(), approval.display().to_string());

  let run = world.run(&env);

  assert_eq!(run.code, 3, "{}", run.describe());
  assert!(
    world.ssh_arguments().contains("\ntrue\n"),
    "the preflight did not reach ssh:\n{}",
    world.ssh_arguments()
  );
  assert!(!world.claude_ran(), "the round ran before its preflight passed");
}

/// The in-flight list's run from `cwd`.
fn run_inflight_list_from(world: &World, env: &Env, cwd: &Path) -> Run {
  let mut command = harness::command("bash", env);
  command
    .arg(world.repo.join("dev/improve/inflight-files.sh"))
    .arg(format!("improve/{DIRECTION}/"))
    .current_dir(cwd);
  harness::run(&mut command)
}

fn run_launcher_from(world: &World, env: &Env, cwd: &Path, arguments: &[String]) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(world.launcher()).args(arguments).current_dir(cwd);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn the_inflight_list_names_its_origin_repository_outside_a_git_checkout() {
  let world = World::new();
  let cwd = world.sandbox.root();
  assert!(!cwd.join(".git").exists(), "the test working directory is a git checkout");

  let pull_requests = world.sandbox.root().join("open-pull-requests.tsv");
  fs::write(&pull_requests, "12\tcharliebot/task-open\tpr-only.md\n")
    .expect("the open pull requests");

  let mut env = world.env();
  env.remove("GH_REPO");
  env.insert("FAKE_GH_PRS".to_string(), pull_requests.display().to_string());
  env.insert("FAKE_GH_REPO".to_string(), world::GITHUB_REPOSITORY.to_string());
  env.insert("FAKE_GH_HOST".to_string(), "github.com".to_string());

  let run = run_inflight_list_from(&world, &env, cwd);

  assert_eq!(run.code, 0, "{}", run.describe());
  // The fixture's main has no pr-only.md, so the open pull request's claim on it carries the absent field.
  assert_eq!(
    run.stdout,
    "pr-only.md\tcharliebot/task-open\tabsent-on-origin-main\n",
    "{}",
    run.describe()
  );

  // An origin that names no GitHub repository stops the list with an error naming the condition.
  world.git(&world.repo, &["remote", "set-url", "origin", "not-a-github-origin"]);
  let run = run_inflight_list_from(&world, &env, cwd);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("cannot parse the origin"), "{}", run.describe());

  // So does a checkout whose origin cannot be read at all.
  world.git(&world.repo, &["remote", "remove", "origin"]);
  let run = run_inflight_list_from(&world, &env, cwd);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("cannot read the origin"), "{}", run.describe());

  let mut relative_profile_home = env;
  relative_profile_home.insert("CHARLIEBOT_HOME".to_string(), "profile".to_string());
  let run = run_inflight_list_from(&world, &relative_profile_home, cwd);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("CHARLIEBOT_HOME must be an absolute path"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_remote_launcher_rejects_relative_input_and_temp_paths() {
  let world = World::new();
  let cwd = world.sandbox.root();

  let mut arguments = world.agent_arguments();
  let instructions = arguments
    .iter()
    .position(|argument| argument == "--append-system-prompt-file")
    .expect("the launcher arguments name the instructions file");
  arguments[instructions + 1] = "harness_instructions.md".to_string();
  let env = world.env();
  let run = run_launcher_from(&world, &env, cwd, &arguments);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("the instructions file path must be absolute"), "{}", run.describe());

  let mut env = world.env();
  env.insert("TMPDIR".to_string(), "relative-temp".to_string());
  let arguments = world.agent_arguments();
  let run = run_launcher_from(&world, &env, cwd, &arguments);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("TMPDIR must be an absolute path"), "{}", run.describe());

  for (name, path) in [("HOME", "relative-home"), ("CHARLIEBOT_HOME", "relative-profile")] {
    let mut env = world.env();
    env.insert(name.to_string(), path.to_string());
    let run = run_launcher_from(&world, &env, cwd, &arguments);
    assert_ne!(run.code, 0, "{}", run.describe());
    assert!(run.stderr.contains(&format!("{name} must be an absolute path")), "{}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn the_remote_runner_rejects_a_relative_home() {
  let world = World::new();
  let mut env = world.env();
  env.insert("HOME".to_string(), "relative-home".to_string());
  let mut command = harness::command("bash", &env);
  command.arg(world.repo.join("dev/improve/remote-runner.sh")).args(["--prepare", "launch-id"]);

  let run = harness::run(&mut command);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("HOME must be an absolute path"), "{}", run.describe());
}

/// The SHA-256 of a key, in the form the fake agents record it.
fn digest(value: &str) -> String {
  format!("{:x}", Sha256::digest(value))
}

/// The files under `root` whose text contains `needle`, relative to `root`.
fn files_holding(world: &World, root: &Path, needle: &str) -> Vec<String> {
  world
    .tree(root)
    .into_iter()
    .filter(|path| {
      let file = root.join(path);
      file.is_file() && fs::read_to_string(&file).is_ok_and(|text| text.contains(needle))
    })
    .collect()
}

/// The host's steps of a launch, in the order the runner stamps them: from its receipt through the mock home to the
/// scope's start, whose line runs to the `started` marker.
const HOST_STEPS: [&str; 13] = [
  "runner-received",
  "runner-preflight",
  "other-inflight-files",
  "clone-sync",
  "launch-values",
  "ensure-cli",
  "member-cli",
  "scope-setup",
  "browser-env",
  "stale-scope",
  "sweep-launch-files",
  "mock-home",
  "scope-start",
];

/// One stamp line of a steps log: the step's name and its UTC start and end, which compare as text.
struct StampLine {
  step: String,
  start: String,
  end: String,
}

/// The stamp lines of a steps log in file order. The comment lines of its header are skipped.
fn stamp_lines(log: &str) -> Vec<StampLine> {
  log.lines().filter(|line| !line.starts_with('#')).map(stamp_line).collect()
}

/// Parse one stamp line. A stamp line holds the step, the start, the end, the seconds and the load5, and a live
/// sessions line adds its walks count after them. Any other text in it fails here.
fn stamp_line(line: &str) -> StampLine {
  let fields: Vec<&str> = line.split('\t').collect();
  let (step, start, end, seconds, load5) = match fields.as_slice() {
    [step, start, end, seconds, load5] | [step, start, end, seconds, load5, _] => {
      (*step, *start, *end, *seconds, *load5)
    }
    _ => panic!("a stamp line holds five or six tab-separated fields: {line:?}"),
  };
  if let Some(walks) = fields.get(5) {
    let count = walks.strip_prefix("walks=").unwrap_or_default();
    assert!(
      !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()),
      "the walks field is not walks=<count>: {line:?}"
    );
  }
  let value = |field: &str, name: &str| {
    field
      .strip_prefix(name)
      .unwrap_or_else(|| panic!("the {name} field is missing from the stamp line {line:?}"))
      .to_string()
  };
  let seconds = value(seconds, "seconds=");
  let (whole, fraction) = seconds.split_once('.').expect("the seconds hold a decimal point");
  assert!(
    !whole.is_empty()
      && whole.bytes().all(|byte| byte.is_ascii_digit())
      && fraction.len() == 3
      && fraction.bytes().all(|byte| byte.is_ascii_digit()),
    "the seconds are not a d.mmm time: {line:?}"
  );
  assert!(!value(load5, "load5=").is_empty(), "the load5 field is empty: {line:?}");
  StampLine { step: step.to_string(), start: value(start, "start="), end: value(end, "end=") }
}

/// The steps log that the round kept in its evidence directory on the improve host, and the copy the launcher brought
/// back. The two must match, and the host's copy is returned.
fn kept_steps_log(world: &World, stamp: &str) -> String {
  let remote = world
    .remote_home
    .join("improve")
    .join(DIRECTION)
    .join("evidence")
    .join(stamp)
    .join("launch-steps.log");
  let local = world.local_evidence().join(stamp).join("launch-steps.log");
  let log = fs::read_to_string(&remote)
    .unwrap_or_else(|error| panic!("{} is not kept: {error}", remote.display()));
  let copy = fs::read_to_string(&local)
    .unwrap_or_else(|error| panic!("{} is not kept: {error}", local.display()));
  assert_eq!(copy, log, "the launcher's copy of the steps log differs from the host's");
  log
}

/// A round with a subscription review, held before the review starts until [`RenewalRound::finish`].
struct RenewalRound {
  world: World,
  launcher: std::thread::JoinHandle<Run>,
  /// The host's `review/login` of the launch.
  login: PathBuf,
}

impl RenewalRound {
  fn start(fail_first_delivery: bool) -> Self {
    let world = World::new();
    world.write_review_answer(SUBSCRIPTION_REVIEW_TYPE, expiry_ms(10));
    let task = world.sandbox.root().join("review-task.md");
    fs::write(&task, "Review the diff.\nPR: 1 https://example.invalid/pull/1\n")
      .expect("the review task file");
    let scratch = world.sandbox.dir("review-scratch");
    let mut env = world.env();
    for (name, value) in [
      ("FAKE_CLAUDE_REVIEW_TASK", &task),
      ("FAKE_CLAUDE_REVIEW_DIR", &scratch),
      ("FAKE_CLAUDE_WAIT_FOR", &world.round_release),
      ("FAKE_REVIEW_LOGIN", &world.sandbox.root().join("review-login.txt")),
    ] {
      env.insert(name.to_string(), value.display().to_string());
    }
    if fail_first_delivery {
      let marker = world.sandbox.root().join("login-delivery-failed");
      env.insert("SSH_LOGIN_DELIVERY_FAILED".to_string(), marker.display().to_string());
    }
    let mut command = world.launcher_command(&env);
    command.stdin(Stdio::null());
    let launcher = std::thread::spawn(move || harness::run(&mut command));
    let written = wait_until(Duration::from_secs(30), || {
      world.launch_directory().is_some_and(|launch| launch.join("review/login").is_file())
    });
    assert!(written, "the round wrote no review login:\n{}", world.ssh_arguments());
    let login = world.launch_directory().expect("the launch directory").join("review/login");
    Self { world, launcher, login }
  }

  /// Replace the review account's credentials file, as a renewal on the launching host does.
  fn write_credentials(&self, text: &str) {
    let file = self.world.sandbox.root().join("login/review-account/.credentials.json");
    fs::write(file, text).expect("the review account's credentials");
  }

  fn write_token(&self, token: &str, expires_at_ms: i64) {
    let login = json!({"claudeAiOauth": {"accessToken": token, "expiresAt": expires_at_ms}});
    self.write_credentials(&login.to_string());
  }

  /// Wait until the host's login holds `token`, within the minute the launcher has for it.
  fn assert_delivered(&self, token: &str) {
    let expected = format!("CLAUDE_CODE_OAUTH_TOKEN={token}\n");
    let delivered = wait_until(Duration::from_secs(50), || {
      fs::read_to_string(&self.login).is_ok_and(|text| text == expected)
    });
    assert!(
      delivered,
      "the renewed login did not reach review/login:\n{}",
      self.world.ssh_arguments()
    );
    let mode = fs::metadata(&self.login).expect("the review login").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
  }

  /// Let the review run and the round end, and check that the review ran with `token` and that nothing is left.
  fn finish(self, token: &str) -> (World, Run) {
    fs::write(&self.world.round_release, "").expect("release the round");
    let run = self.launcher.join().expect("the launcher's thread");
    assert_eq!(run.code, 0, "{}", run.describe());
    let record = fs::read_to_string(self.world.sandbox.root().join("review-login.txt"))
      .expect("the review's login record");
    assert!(
      record.contains(&format!("CLAUDE_CODE_OAUTH_TOKEN={}\n", digest(token))),
      "the review ran with another token:\n{record}"
    );
    assert!(!run.stderr.contains(token), "stderr names the token: {}", run.describe());
    assert!(!self.world.ssh_arguments().contains(token), "an ssh argument names the token");
    assert_eq!(self.world.launch_directory(), None, "the launch directory stayed");
    // Every process of the launch inherits this variable, the watch and its pauses included.
    let marker = format!("SSH_ARG_LOG={}", self.world.ssh_args.display());
    let left: Vec<String> = fs::read_dir("/proc")
      .expect("the process table")
      .flatten()
      .filter(|entry| {
        fs::read(entry.path().join("environ")).is_ok_and(|environ| {
          environ.split(|byte| *byte == 0).any(|item| item == marker.as_bytes())
        })
      })
      .map(|entry| fs::read_to_string(entry.path().join("cmdline")).unwrap_or_default())
      .collect();
    assert!(left.is_empty(), "processes of the launch are left: {left:?}");
    (self.world, run)
  }
}

#[test]
#[ignore = "integration"]
fn an_unset_improve_review_exits_7_before_ssh_and_names_the_key() {
  let world = World::new();
  fs::remove_file(&world.resolve_answer).expect("the unset call class has no answer");
  let run = world.run(&world.env());
  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(
    stderr(&run).contains("backends.calls.improve_review"),
    "the refusal does not name the unset key: {}",
    run.describe()
  );
  assert!(
    world.ssh_arguments().is_empty(),
    "the launcher reached ssh before it refused:\n{}",
    run.describe()
  );
}

/// The expiry, in milliseconds since the epoch, of a login whose access token lasts `hours` more hours.
fn expiry_ms(hours: i64) -> i64 {
  (world::now_seconds() + hours * 3600) * 1000
}

/// Write a launch's member-credential file as `--prepare` writes it: each record as `NAME=value` and a NUL. The launcher
/// always sends a review record with the member's, so the gateway review's record is added unless `records` names one.
fn write_member_credential(launch: &Path, records: &[(&str, &str)]) {
  let mut records = records.to_vec();
  if !records.iter().any(|(name, _)| name.starts_with("REVIEW_")) {
    records.push(("REVIEW_ANTHROPIC_AUTH_TOKEN", REVIEW_KEY));
  }
  let mut bytes = Vec::new();
  for (name, value) in &records {
    bytes.extend_from_slice(format!("{name}={value}").as_bytes());
    bytes.push(0);
  }
  fs::write(launch.join("member-credential"), bytes).expect("the launch's member credential");
}

/// A codex review option that names an account reads that login, not ~/.codex: a short-lived second login stops the
/// launch with its file, although the default login has plenty of life.
#[test]
#[ignore = "integration"]
fn a_codex_review_on_a_second_login_reads_that_login() {
  let world = World::new();
  world.write_codex_login(world::now_seconds() + 200 * 3600);
  let second = world.local_home.join(".codex-second");
  fs::create_dir_all(&second).expect("the second Codex home");
  fs::write(second.join("auth.json"), world::codex_login_json(world::now_seconds() + 60))
    .expect("the second login");
  world.write_codex_review_on_account("second", &second);
  let run = harness::run(&mut world.launcher_command_for(&world.env(), &world.agent_arguments()));
  assert_eq!(run.code, 7, "{}", run.describe());
  let file = second.join("auth.json").display().to_string();
  assert!(run.describe().contains(&file), "{}", run.describe());
}

/// The stub improve-sandbox of the focused export checks: it records the digest of the member's gateway token and the
/// digest of every variable the scope holds, so the assertion holds no value. It also records the CODEX_HOME it runs
/// with, the login file under it with that file's mode, and the TMPDIR the scope exports. It runs the browser check's
/// command so the round can test the check inside its claimed scope.
const SCOPE_ENV_STUB: &str = r#"# Fake improve-sandbox: record the digest of the gateway token, the digest of every variable of the scope, the CODEX_HOME
# it runs with and the login file under it with that file's mode, then exit.
command=()
after_separator=0
for argument in "$@"; do
  if (( after_separator )); then
    command+=("$argument")
  elif [[ $argument == -- ]]; then
    after_separator=1
  fi
done
if [[ ${command[0]##*/} == chrome ]]; then
  "${command[@]}"
  exit $?
fi
{
  printf 'ANTHROPIC_AUTH_TOKEN_SHA256=%s\n' "$(printf '%s' "${ANTHROPIC_AUTH_TOKEN-}" | sha256sum | cut -d' ' -f1)"
  while IFS= read -r name; do
    printf '%s=%s\n' "$name" "$(printf '%s' "${!name}" | sha256sum | cut -d' ' -f1)"
  done < <(compgen -e)
  printf 'CODEX_HOME=%s\n' "${CODEX_HOME-unset}"
  printf 'SCOPE_TMPDIR=%s\n' "${TMPDIR-unset}"
  printf 'SESSION_TMPDIR_ENTRIES=%s\n' "$(ls -A -- "$(dirname -- "$TMPDIR")" | paste -sd ' ')"
  printf 'SCOPE_TMPDIR_ENTRIES=%s\n' "$(ls -A -- "$TMPDIR" | paste -sd ' ')"
} >"$FAKE_SCOPE_ENV"
# A file that the agent leaves in the session TMPDIR by its path, as an agent can: FAKE_SCOPE_LEFTOVER names it.
if [[ -n ${FAKE_SCOPE_LEFTOVER:-} && ${command[0]##*/} != chrome ]]; then
  printf 'left by an earlier round\n' >"$FAKE_SCOPE_LEFTOVER"
fi
if [[ -n ${CODEX_HOME-} && -f $CODEX_HOME/auth.json ]]; then
  cp -- "$CODEX_HOME/auth.json" "$FAKE_SCOPE_AUTH"
  printf 'CODEX_AUTH_MODE=%s\n' "$(stat -c %a -- "$CODEX_HOME/auth.json")" >>"$FAKE_SCOPE_ENV"
fi
# A review that the agent left running: a `charliebot backend run` starts in the background and outlives this scope's agent.
# When FAKE_ROUND_JOB names round-job.sh, the review starts through it, as the launcher starts a review.
if [[ -n ${FAKE_SCOPE_LEFT_REVIEW:-} ]]; then
  review_start=()
  if [[ -n ${FAKE_ROUND_JOB:-} ]]; then
    review_start=("$FAKE_ROUND_JOB")
  fi
  "${review_start[@]}" bash "$FAKE_REVIEW_CHARLIEBOT" backend run --launch "$IMPROVE_LAUNCH_DIR/review" \
    --task-file /dev/null >/dev/null 2>&1 </dev/null &
  for _ in $(seq 1 600); do
    [[ -e $FAKE_REVIEW_STARTED ]] && break
    sleep 0.1
  done
fi
# The agent's stream, when a test names one: the runner tees it into the round's event log.
if [[ -n ${FAKE_SCOPE_STREAM:-} ]]; then
  cat -- "$FAKE_SCOPE_STREAM"
fi
# This stub stands for the agent, which ends a round with its final report (round-agent.sh): it writes the report into the
# round's evidence directory, as an agent does.
if [[ -d $HOME/improve/$1/evidence/$IMPROVE_ROUND_START ]]; then
  printf 'the final report\n' >"$HOME/improve/$1/evidence/$IMPROVE_ROUND_START/report.md"
fi
# The round's OOM priority, when a test asks for it: FAKE_OOM_SCORE_LOG names a file that records this process's
# /proc/self/oom_score_adj and the score of a process in a nested scope the stub starts, as `self` and `nested`.
if [[ -n ${FAKE_OOM_SCORE_LOG:-} ]]; then
  printf 'self %s\n' "$(cat "/proc/$$/oom_score_adj")" >>"$FAKE_OOM_SCORE_LOG"
  /usr/bin/systemd-run --user --scope --quiet --collect -- \
    bash -c 'printf "nested %s\n" "$(cat "/proc/$$/oom_score_adj")" >>"$1"' _ "$FAKE_OOM_SCORE_LOG"
fi
exit 0
"#;

/// The direction of the focused export checks.
const FOCUS_DIRECTION: &str = "focused";
const SYMLINK_DIRECTION: &str = "symlink_review";
/// The directions of the session TMPDIR tests. `TMPDIR_DIRECTION` is the round that starts after an earlier one,
/// `LIVE_DIRECTION` the one a live round holds, and `REFUSAL_DIRECTION` the one whose session TMPDIR a failed removal
/// or a symlink refuses.
const TMPDIR_DIRECTION: &str = "tmpdir_round";
const LIVE_DIRECTION: &str = "tmpdir_live";
const REFUSAL_DIRECTION: &str = "tmpdir_refusal";
const OTHER_DIRECTION: &str = "test_ux";
/// A file that the launcher's commit carries on origin/main, which the other directions' clone tests change.
const MAIN_FILE: &str = "dev/leak-patterns.sh";

/// The run of the runner's `--in-scope` form alone, with the stub improve-sandbox that records the scope's variables and
/// the Codex home. The scope writes the review's login into the launch's review directory, and the round's credentials
/// file under `CHARLIEBOT_HOME`, which the run exports as the round's profile home.
fn run_in_scope(world: &World, launch_id: &str, kind: &str) -> Run {
  run_in_scope_with(world, launch_id, kind, &[])
}

/// [`run_in_scope`] with `extra` variables set over its environment, such as a `PATH` that names a stub.
fn run_in_scope_with(world: &World, launch_id: &str, kind: &str, extra: &[(&str, String)]) -> Run {
  run_in_scope_for(world, launch_id, FOCUS_DIRECTION, kind, extra)
}

/// [`run_in_scope_with`] for an explicit direction.
fn run_in_scope_for(
  world: &World,
  launch_id: &str,
  direction: &str,
  kind: &str,
  extra: &[(&str, String)],
) -> Run {
  harness::run(&mut in_scope_command(world, launch_id, direction, kind, extra))
}

/// The command of [`run_in_scope_for`], so a test can start it on a thread and read its trim while another trim runs.
fn in_scope_command(
  world: &World,
  launch_id: &str,
  direction: &str,
  kind: &str,
  extra: &[(&str, String)],
) -> Command {
  let env = in_scope_env(world, launch_id, direction, extra);
  // The start runs in a scope of its own: the leftover-review check reads the cgroup of its own process, and a review's
  // move into the round cgroup needs the user manager's cgroup tree.
  let mut command = world::scoped_command(&env);
  command.arg("bash").arg(harness::repo_root().join("dev/improve/remote-runner.sh")).args([
    "--in-scope",
    launch_id,
    direction,
    kind,
  ]);
  command
}

/// The hand-over that a launch gives its scope: the chain's last mark, `<UTC> <nanoseconds> <load5>`, in the form that
/// launch-steps.sh prints. A run that starts the scope without the launcher passes it, as the launcher's systemd call does.
const SCOPE_HANDOVER: &str = "2026-12-18T07:12:56.000Z 1797575576000000000 0.42";

/// The environment of the in-scope run of `direction` for `launch_id`. `extra` overrides any of it.
fn in_scope_env(world: &World, launch_id: &str, direction: &str, extra: &[(&str, String)]) -> Env {
  let launch = world.stage_launch(launch_id);
  // The launcher always sends a review record with the member's, so a launch with no records gets the gateway
  // member's and the gateway review's. A test that stages other records keeps them.
  if !launch.join("member-credential").exists() {
    write_member_credential(&launch, &[("ANTHROPIC_AUTH_TOKEN", FOCUSED_MEMBER_TOKEN)]);
  }
  fs::write(launch.join("args"), "").expect("the launch arguments file");
  fs::create_dir_all(world.round_tmpdir(direction)).expect("the round's TMPDIR");
  fs::create_dir_all(world.remote_home.join("improve").join(direction).join("evidence"))
    .expect("the round's evidence root");
  let bin = world.remote_home.join("improve/runner/bin");
  fs::create_dir_all(&bin).expect("the runner bin directory");
  harness::write_executable(
    &bin.join("improve-sandbox"),
    format!("#!/usr/bin/env bash\n{SCOPE_ENV_STUB}"),
  );
  let mut env = Env::new();
  env.insert("HOME".to_string(), world.remote_home.display().to_string());
  env.insert("IMPROVE_DIRECTION".to_string(), direction.to_string());
  env.insert("IMPROVE_SCRATCH_ROOT".to_string(), world.scratch_root.display().to_string());
  env.insert("IMPROVE_BROWSER".to_string(), world.browser_path().display().to_string());
  env.insert("IMPROVE_SCOPE_STAMP".to_string(), SCOPE_HANDOVER.to_string());
  env.insert("IMPROVE_SKILLS_DIR".to_string(), round_skills_dir(world).display().to_string());
  env.insert("IMPROVE_KIT_DIR".to_string(), world.repo.display().to_string());
  env.insert("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".to_string());
  env.insert(
    "FAKE_SCOPE_ENV".to_string(),
    world.sandbox.root().join("scope-env.txt").display().to_string(),
  );
  env.insert(
    "FAKE_SCOPE_AUTH".to_string(),
    world.sandbox.root().join("scope-auth.json").display().to_string(),
  );
  env.insert(
    "CHARLIEBOT_HOME".to_string(),
    world.remote_home.join("improve/home").display().to_string(),
  );
  // The start stamp names the round's evidence directory, so each start in one world names its own by its launch id.
  env.insert("IMPROVE_ROUND_START".to_string(), launch_id.to_string());
  // The runner's cache trim reads through the `du` and `df` stubs of the world. They log to this launch's trim directory,
  // and they come first on PATH, ahead of whatever PATH a test sets, so the test keeps its own stubs.
  let trim_dir = world.sandbox.dir(&format!("trim/{launch_id}"));
  env.insert("FAKE_DU_CALLS".to_string(), trim_dir.join("du-calls").display().to_string());
  env.insert("FAKE_DF_CALLS".to_string(), trim_dir.join("df-calls").display().to_string());
  env.insert("FAKE_TRIM_LOG".to_string(), trim_dir.join("log").display().to_string());
  env.insert("FAKE_STARTED_MARKER".to_string(), launch.join("started").display().to_string());
  // The scope's round cgroup holds no process unless a test names a real one in `extra`, so the review check reads an
  // empty cgroup.procs here.
  let round = world.sandbox.dir(&format!("round-cgroup/{launch_id}"));
  fs::write(round.join("cgroup.procs"), "").expect("the scope's round cgroup");
  env.insert("CHARLIEBOT_SESSION_CGROUP".to_string(), round.display().to_string());
  for (name, value) in extra {
    env.insert((*name).to_string(), value.clone());
  }
  // The trim reads the scopes of the other directions through the stub `systemctl`, which stands first on the PATH, so
  // the host's own scopes never answer a trim test.
  let systemctl = world.sandbox.dir(&format!("trim-systemctl/{launch_id}"));
  harness::write_executable(
    &systemctl.join("systemctl"),
    format!("#!/usr/bin/env bash\n{TRIM_SYSTEMCTL_STUB}"),
  );
  let path = env.get("PATH").expect("the in-scope PATH").clone();
  env.insert(
    "PATH".to_string(),
    format!("{}:{}:{path}", systemctl.display(), world.trim_bin().display()),
  );
  env
}

/// The skills directory that the round's runner exports as `IMPROVE_SKILLS_DIR`.
fn round_skills_dir(world: &World) -> PathBuf {
  world.remote_home.join("improve/runner/bin").join(&world.commit).join("skills")
}

/// One stream-json line of a tool call, as the round's agent writes it.
fn tool_call(name: &str, input: Value) -> String {
  json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "toolu_1", "name": name, "input": input}
  ]}})
  .to_string()
}

/// One stream-json line of a tool call whose id is `id`, so its outcome can pair with it.
fn tool_call_with_id(id: &str, name: &str, input: Value) -> String {
  json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": id, "name": name, "input": input}
  ]}})
  .to_string()
}

/// One stream-json line of the outcome of the call whose id is `id`. A failed outcome carries is_error true; a
/// successful one carries no is_error, as the round's agent writes it.
fn tool_result(id: &str, failed: bool) -> String {
  let mut outcome = json!({"type": "user", "message": {"content": [
    {"type": "tool_result", "tool_use_id": id}
  ]}});
  if failed {
    outcome["message"]["content"][0]["is_error"] = json!(true);
  }
  outcome.to_string()
}

/// Writes `lines` as one event log in the sandbox and returns its path.
fn write_event_log(world: &World, name: &str, lines: &[String]) -> PathBuf {
  let path = world.sandbox.root().join(name);
  fs::write(&path, lines.join("\n") + "\n").expect("the event log");
  path
}

/// Runs the skill check of `dev/improve/skill-reads.sh` over each of `events`, against the round's `skills` directory.
fn skill_check(skills: &Path, events: &[&Path]) -> Run {
  let mut env = Env::new();
  env.insert("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".to_string());
  let mut command = harness::command("bash", &env);
  command.arg(harness::repo_root().join("dev/improve/skill-reads.sh")).arg(skills).args(events);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn the_skill_check_names_each_skill_read_outside_the_skills_dir_and_passes_the_kit_reads() {
  let world = World::new();
  let skills = round_skills_dir(&world);
  let kit_rule = skills.join("writing-style/genres/code.md").display().to_string();
  // Two skill reads from host copies, as a round's event log holds them.
  let improve_worker = "/synthetic/checkout/skills/improve-worker/SKILL.md";
  let commits = "/synthetic/home/.claude/skills/writing-style/genres/commits-and-prs.md";
  let listing = "ls -la ~/.claude/skills/ ~/.agents/skills/ 2>/dev/null || true";
  let stale = write_event_log(
    &world,
    "stale-round.ndjson",
    &[
      tool_call("Bash", json!({"command": listing})),
      tool_call("Read", json!({"file_path": improve_worker})),
      tool_call("Read", json!({"file_path": commits})),
      tool_call("Read", json!({"file_path": kit_rule})),
    ],
  );

  let run = skill_check(&skills, &[&stale]);

  assert_eq!(run.code, 1, "{}", run.describe());
  let stderr = stderr(&run);
  assert!(
    stderr.contains(&format!("skill read outside {}: {improve_worker}", skills.display())),
    "{}",
    run.describe()
  );
  assert!(
    stderr.contains(&format!("skill read outside {}: {commits}", skills.display())),
    "{}",
    run.describe()
  );
  assert!(!stderr.contains(&kit_rule), "the kit's own read is refused:\n{}", run.describe());

  let clean = write_event_log(
    &world,
    "clean-round.ndjson",
    &[
      tool_call("Read", json!({"file_path": kit_rule})),
      tool_call("Bash", json!({"command": listing})),
    ],
  );
  let run = skill_check(&skills, &[&clean]);
  assert_eq!(run.code, 0, "a round that reads only its skills dir is refused:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_skill_check_passes_a_relative_citation_and_names_each_rooted_command_read() {
  let world = World::new();
  let skills = round_skills_dir(&world);
  // A commit message and a heredoc body cite skills by their relative paths: they read nothing.
  let commit = "git commit -m \"docs: cite skills/writing-style/genres/code.md\n\n\
    See skills/writing-style/genres/commits-and-prs.md\"";
  let heredoc = "cat > notes.md <<'EOF'\nRead skills/writing-style/genres/code.md first.\nEOF";
  let citing = write_event_log(
    &world,
    "citing-round.ndjson",
    &[
      tool_call("Bash", json!({"command": commit})),
      tool_call("Bash", json!({"command": heredoc})),
    ],
  );
  let run = skill_check(&skills, &[&citing]);
  assert_eq!(run.code, 0, "a citation was refused:\n{}", run.describe());

  // Each of these reads a skill file from a copy other than the round's: git's ref form, a variable's path, a home
  // path behind a flag.
  let rooted = [
    "git show origin/main:skills/writing-style/genres/code.md",
    "cat $CHARLIEBOT_HOME/skills/llm-context-guideline/SKILL.md",
    "tool --file=~/.claude/skills/writing-style/genres/code.md",
  ];
  let lines: Vec<String> =
    rooted.iter().map(|command| tool_call("Bash", json!({"command": command}))).collect();
  let reads = write_event_log(&world, "rooted-round.ndjson", &lines);
  let run = skill_check(&skills, &[&reads]);
  assert_eq!(run.code, 1, "{}", run.describe());
  for token in [
    "origin/main:skills/writing-style/genres/code.md",
    "$CHARLIEBOT_HOME/skills/llm-context-guideline/SKILL.md",
    "~/.claude/skills/writing-style/genres/code.md",
  ] {
    assert!(
      stderr(&run).contains(&format!("skill read outside {}: {token}", skills.display())),
      "{}",
      run.describe()
    );
  }
}

/// A Read whose tool_result carries is_error true read nothing: only a failed result clears its own read target, so a
/// call with no result, a result without is_error, and a failed Bash command's tokens still count.
#[test]
#[ignore = "integration"]
fn the_skill_check_passes_a_failed_read_and_counts_every_other_call() {
  let world = World::new();
  let skills = round_skills_dir(&world);
  let kit_rule = skills.join("writing-style/genres/code.md").display().to_string();
  let outside = "/synthetic/checkout/skills/improve-worker/SKILL.md";
  let failed_then_clean = write_event_log(
    &world,
    "failed-read.ndjson",
    &[
      tool_call_with_id("toolu_failed", "Read", json!({"file_path": outside})),
      tool_result("toolu_failed", true),
      tool_call_with_id("toolu_kit", "Read", json!({"file_path": kit_rule})),
      tool_result("toolu_kit", false),
    ],
  );

  let run = skill_check(&skills, &[&failed_then_clean]);

  assert_eq!(run.code, 0, "a failed read outside the skills dir was refused:\n{}", run.describe());

  // The same outside read with a result that carries no is_error is a hit, and so is an unpaired call.
  let successful = write_event_log(
    &world,
    "successful-read.ndjson",
    &[
      tool_call_with_id("toolu_read", "Read", json!({"file_path": outside})),
      tool_result("toolu_read", false),
    ],
  );
  let run = skill_check(&skills, &[&successful]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(&format!("skill read outside {}: {outside}", skills.display())),
    "{}",
    run.describe()
  );

  let unpaired = write_event_log(
    &world,
    "unpaired-call.ndjson",
    &[tool_call_with_id("toolu_unpaired", "Read", json!({"file_path": outside}))],
  );
  let run = skill_check(&skills, &[&unpaired]);
  assert_eq!(run.code, 1, "an unpaired call passed:\n{}", run.describe());
  assert!(stderr(&run).contains(outside), "{}", run.describe());

  // Only a failed Read clears its target: a failed Bash command still names its rooted skill token.
  let failed_bash = write_event_log(
    &world,
    "failed-bash.ndjson",
    &[
      tool_call_with_id("toolu_bash", "Bash", json!({"command": format!("cat {outside}")})),
      tool_result("toolu_bash", true),
    ],
  );
  let run = skill_check(&skills, &[&failed_bash]);
  assert_eq!(run.code, 1, "a failed Bash command's skill token passed:\n{}", run.describe());
  assert!(stderr(&run).contains(outside), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_scope_keeps_the_agent_stream_as_the_round_event_log() {
  let world = World::new();
  let launch_id = "20261124T080000Z-1-302";
  let stream_file = write_event_log(
    &world,
    "stream.ndjson",
    &[tool_call("Read", json!({"file_path": "/synthetic/evidence/shot.png"}))],
  );

  let run = run_in_scope_with(
    &world,
    launch_id,
    "claude",
    &[("FAKE_SCOPE_STREAM", stream_file.display().to_string())],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  let logged = fs::read_to_string(
    world.remote_home.join("improve/launch").join(launch_id).join("round-events.ndjson"),
  )
  .expect("the round's event log");
  assert_eq!(logged, fs::read_to_string(&stream_file).expect("the stream"));
  assert_eq!(run.stdout, logged, "the agent's stream did not reach the runner's standard output");
}

#[test]
#[ignore = "integration"]
fn the_in_scope_runner_exports_the_member_token_and_no_review_key() {
  use std::os::unix::fs::PermissionsExt;

  let world = World::new();
  let launch_id = "20261101T090000Z-1-300";
  let launch = world.stage_launch(launch_id);
  write_member_credential(
    &launch,
    &[
      ("ANTHROPIC_AUTH_TOKEN", FOCUSED_MEMBER_TOKEN),
      ("REVIEW_ANTHROPIC_AUTH_TOKEN", FOCUSED_REVIEW_KEY),
    ],
  );

  let run = run_in_scope(&world, launch_id, "claude");

  assert_eq!(run.code, 0, "{}", run.describe());
  let text = fs::read_to_string(world.sandbox.root().join("scope-env.txt"))
    .expect("the stub improve-sandbox recorded its environment");
  assert!(
    text.contains(&format!("ANTHROPIC_AUTH_TOKEN_SHA256={}\n", digest(FOCUSED_MEMBER_TOKEN))),
    "{text}"
  );
  assert!(
    !text.contains(&digest(FOCUSED_REVIEW_KEY)),
    "the round's environment holds the review key:\n{text}"
  );
  // The gateway review reads its key from the round's credentials file, and its login file stays empty at mode 600.
  let credentials = fs::read_to_string(world.remote_home.join("improve/home/credentials.yaml"))
    .expect("the round's credentials file");
  assert_eq!(
    credentials,
    format!("{REVIEW_CREDENTIAL}:\n  api_key: {FOCUSED_REVIEW_KEY}\n"),
    "{}",
    run.describe()
  );
  let login = launch.join("review/login");
  assert_eq!(fs::read(&login).expect("the review's login file"), b"", "{}", run.describe());
  assert_eq!(
    fs::metadata(&login).expect("the review's login file").permissions().mode() & 0o777,
    0o600
  );
}

/// The value of the `KEY=` line that the stub improve-sandbox of the last [`run_in_scope`] call recorded.
fn scope_record(world: &World, key: &str) -> String {
  let text = fs::read_to_string(world.sandbox.root().join("scope-env.txt"))
    .expect("the stub recorded its environment");
  let prefix = format!("{key}=");
  let value = text.lines().find_map(|line| line.strip_prefix(prefix.as_str()));
  value.unwrap_or_else(|| panic!("the stub recorded no {key}")).to_string()
}

/// The TMPDIR that the stub improve-sandbox of the last [`run_in_scope`] call recorded. The record is
/// `SCOPE_TMPDIR=` because the stub's digest dump already holds a `TMPDIR=` line for the variable's digest.
fn scope_tmpdir(world: &World) -> PathBuf {
  PathBuf::from(scope_record(world, "SCOPE_TMPDIR"))
}

#[test]
#[ignore = "integration"]
fn a_round_starts_with_an_empty_session_tmpdir_so_an_earlier_round_leaves_it_no_file() {
  let world = World::new();
  let session_tmpdir = world.round_tmpdir(TMPDIR_DIRECTION);
  let leftover = session_tmpdir.join("commit-msg.txt");

  // The earlier round's agent writes a file into the session TMPDIR by its path, which the agent can name.
  let extra = [("FAKE_SCOPE_LEFTOVER", leftover.display().to_string())];
  let first =
    run_in_scope_for(&world, "20261202T090000Z-1-320", TMPDIR_DIRECTION, "claude", &extra);
  assert_eq!(first.code, 0, "{}", first.describe());
  let first_tmpdir = scope_tmpdir(&world);
  assert!(
    leftover.is_file(),
    "the earlier round's file is not in the session TMPDIR: {}",
    leftover.display()
  );

  let second = run_in_scope_for(&world, "20261202T090000Z-1-321", TMPDIR_DIRECTION, "claude", &[]);
  let second_tmpdir = scope_tmpdir(&world);
  let session_entries = scope_record(&world, "SESSION_TMPDIR_ENTRIES");
  let scope_entries = scope_record(&world, "SCOPE_TMPDIR_ENTRIES");
  let leftover_exists = leftover.exists();
  let first_exists = first_tmpdir.exists();

  assert_eq!(second.code, 0, "{}", second.describe());
  assert!(
    !leftover_exists,
    "the earlier round's file reached the next round: {}",
    leftover.display()
  );
  assert!(
    !first_exists,
    "the earlier round's scope directory survived: {}",
    first_tmpdir.display()
  );
  let second_name =
    second_tmpdir.file_name().expect("the scope directory's name").to_string_lossy().into_owned();
  assert_eq!(
    session_entries, second_name,
    "the session TMPDIR held more than this round's scope when its agent started"
  );
  assert_eq!(scope_entries, "", "the round's TMPDIR was not empty when its agent started");
  assert_eq!(second_tmpdir.parent(), Some(session_tmpdir.as_path()), "{}", second_tmpdir.display());
}

#[test]
#[ignore = "integration"]
fn a_concurrent_launch_leaves_a_live_rounds_tmpdir_alone() {
  let world = World::new_with_direction(LIVE_DIRECTION);
  let session_tmpdir = world.round_tmpdir(LIVE_DIRECTION);
  // The live round's TMPDIR, with the file its agent is writing.
  let live_tmpdir = session_tmpdir.join("scope.live-round");
  fs::create_dir_all(&live_tmpdir).expect("the live round's TMPDIR");
  fs::write(live_tmpdir.join("working.txt"), "live round data").expect("the live round's file");

  let mut leader = spawn_live_round(&world, LIVE_DIRECTION);
  let cgroup = world.scope_cgroup("live-round");
  fs::create_dir_all(&cgroup).expect("the stand-in cgroup's directory");
  fs::write(cgroup.join("cgroup.procs"), format!("{}\n", leader.id()))
    .expect("the stand-in cgroup's process list");
  let mut env = world.env();
  env.insert("FAKE_SCOPE_CGROUP".to_string(), cgroup.display().to_string());
  let run = world.run(&env);
  stop_live_round(&mut leader);
  let data = fs::read_to_string(live_tmpdir.join("working.txt"));

  assert_eq!(run.code, 5, "{}", run.describe());
  assert!(stderr(&run).contains("previous round"), "{}", run.describe());
  assert_eq!(data.expect("the concurrent launch removed the live round's file"), "live round data");
}

#[test]
#[ignore = "integration"]
fn a_failed_removal_of_an_earlier_round_entry_stops_the_round_with_its_path() {
  let world = World::new();
  let session_tmpdir = world.round_tmpdir(REFUSAL_DIRECTION);
  let locked = session_tmpdir.join("locked");
  // A directory without write permission keeps its file: no removal can unlink it, so the earlier round's entry stays.
  fs::create_dir_all(&locked).expect("an earlier round's directory");
  fs::write(locked.join("held.txt"), "held").expect("an earlier round's file");
  fs::set_permissions(&locked, Permissions::from_mode(0o500))
    .expect("the directory's write permission goes");

  let run = run_in_scope_for(&world, "20261202T090000Z-1-330", REFUSAL_DIRECTION, "claude", &[]);
  let agent_ran = world.sandbox.root().join("scope-env.txt").exists();
  // The sandbox removes its directories when the test ends, and a directory left without write permission would stay.
  let _ = fs::set_permissions(&locked, Permissions::from_mode(0o700));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(&locked.display().to_string()),
    "the failure does not name the entry:\n{}",
    run.describe()
  );
  assert!(!agent_ran, "the round's agent started after a failed removal:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_session_tmpdir_that_is_a_symlink_stops_the_round_and_keeps_what_it_points_to() {
  let world = World::new();
  let session_tmpdir = world.round_tmpdir(REFUSAL_DIRECTION);
  // The runner empties the session TMPDIR, so a link in its place must not send the removal to the directory it names.
  let target = world.sandbox.dir("session-target");
  fs::write(target.join("precious.txt"), "precious").expect("a file outside the session TMPDIR");
  std::os::unix::fs::symlink(&target, &session_tmpdir)
    .expect("the session TMPDIR as a symbolic link");

  let run = run_in_scope_for(&world, "20261202T090000Z-1-340", REFUSAL_DIRECTION, "claude", &[]);
  let agent_ran = world.sandbox.root().join("scope-env.txt").exists();
  let precious = fs::read_to_string(target.join("precious.txt"));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(stderr(&run).contains("is not a plain directory"), "{}", run.describe());
  assert_eq!(precious.expect("the file the link names was removed"), "precious");
  assert!(!agent_ran, "the round's agent started over a symbolic link:\n{}", run.describe());
}

/// The names in a directory, sorted.
fn directory_entries(path: &Path) -> Vec<String> {
  let mut names: Vec<String> = fs::read_dir(path)
    .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
    .map(|entry| entry.expect("a directory entry").file_name().to_string_lossy().into_owned())
    .collect();
  names.sort();
  names
}

/// The state that the user manager reports for `unit`, such as `active` or `inactive`, read with the bus of the world's
/// scoped commands. A query that fails names its reason instead, so a bus error never reads as an inactive unit.
fn user_unit_state(unit: &str) -> String {
  let runtime =
    std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", world::own_uid()));
  let output = Command::new("systemctl")
    .args(["--user", "is-active", unit])
    .env("XDG_RUNTIME_DIR", &runtime)
    .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={runtime}/bus"))
    .output()
    .expect("systemctl --user");
  let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
  assert!(
    !state.is_empty(),
    "the user manager gave no state for {unit}: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  state
}

/// A serve trial that a round ends mid-trial. It leaves a tree under its TMPDIR and a serve scope named by its pid, and
/// it runs no cleanup, so the round's end is what removes both, as it does for a trial that a SIGKILL ended.
const KILLED_TRIAL_STUB: &str = r#"#!/usr/bin/env bash
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
tree="$TMPDIR/charliebot-release-trial-stub-$$"
unit="charliebot-release-trial-serve-stub-$$"
mkdir -p -- "$tree"
systemd-run --user --scope --quiet --unit="$unit" sleep 600 >/dev/null 2>&1 </dev/null &
for _ in $(seq 1 100); do
  systemctl --user is-active --quiet "$unit.scope" && break
  sleep 0.1
done
printf '%s\n' "$$" >"$FAKE_TRIAL_PID"
: >"$FAKE_TRIAL_STARTED"
sleep 600
"#;

/// Whether process `pid` has ended: its entry is gone, or its state is ended.
fn process_ended(pid: u32) -> bool {
  match fs::read_to_string(format!("/proc/{pid}/stat")) {
    Ok(stat) => parse_stat_fields(&stat).is_ok_and(|fields| fields.has_ended()),
    Err(error) if is_process_gone(&error) => true,
    Err(error) => panic!("cannot read the stat of process {pid}: {error}"),
  }
}

/// How the agent starts the review that it leaves running.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewStart {
  /// A background child of the agent, in the scope's own cgroup.
  InScope,
  /// Through round-job.sh, which moves the review into the round cgroup. The move needs a real scope, which the agent
  /// runs in.
  RoundJob,
}

/// Runs an agent that leaves a review running, and checks that the runner fails the round by naming that review.
fn outlived_review_fails_the_round(world: &World, launch_id: &str, start: ReviewStart) {
  let launch = world.remote_home.join("improve/launch").join(launch_id);
  fs::create_dir_all(&launch).expect("the launch directory");
  write_member_credential(&launch, &[("ANTHROPIC_AUTH_TOKEN", FOCUSED_MEMBER_TOKEN)]);
  // The review is a `charliebot backend run` of the improve host. The leftover check matches a program whose basename is
  // `charliebot`, as the commit's `charliebot` link is in use, so the review runs a copy of the fake under that name.
  let review_dir = world.sandbox.dir(&format!("review-bin-{launch_id}"));
  let review_charliebot = review_dir.join("charliebot");
  charliebot_shell_harness::copy_file(
    &world.remote_home.join("improve/runner/bin").join(format!("charliebot-{}", world.commit)),
    &review_charliebot,
  );
  let file = |name: &str| world.sandbox.root().join(format!("{name}-{launch_id}"));
  let pid_file = file("review-pid");
  let release = file("review-release");
  let mut extra = vec![
    ("FAKE_SCOPE_LEFT_REVIEW", "1".to_string()),
    ("FAKE_REVIEW_CHARLIEBOT", review_charliebot.display().to_string()),
    ("FAKE_REVIEW_ARGV", file("review-argv").display().to_string()),
    ("FAKE_REVIEW_CWD", file("review-cwd").display().to_string()),
    ("FAKE_REVIEW_ENV", file("review-env").display().to_string()),
    ("FAKE_REVIEW_PID", pid_file.display().to_string()),
    ("FAKE_REVIEW_STARTED", file("review-started").display().to_string()),
    ("FAKE_REVIEW_RELEASE", release.display().to_string()),
  ];
  let (run, round_cgroup) = match start {
    ReviewStart::InScope => (run_in_scope_with(world, launch_id, "claude", &extra), None),
    ReviewStart::RoundJob => {
      let cgroup = make_round_cgroup(launch_id);
      extra.push(("CHARLIEBOT_SESSION_CGROUP", cgroup.display().to_string()));
      extra.push((
        "FAKE_ROUND_JOB",
        harness::repo_root().join("dev/improve/round-job.sh").display().to_string(),
      ));
      (run_in_scope_for(world, launch_id, FOCUS_DIRECTION, "claude", &extra), Some(cgroup))
    }
  };

  // The stub ends before this test does, so no later test's scope holds it.
  fs::write(&release, "").expect("the release file");
  let pid: u32 = fs::read_to_string(&pid_file)
    .unwrap_or_else(|error| {
      panic!("the stub review wrote no process id ({error}): {}", run.describe())
    })
    .trim()
    .parse()
    .expect("a process id");
  let ended = wait_until(Duration::from_secs(10), || process_ended(pid));
  if let Some(cgroup) = &round_cgroup {
    remove_round_cgroup(cgroup);
  }
  assert!(ended, "{}: the stub review {pid} did not end", start_name(start));
  assert_eq!(run.code, 1, "{}: the round did not fail\n{}", start_name(start), run.describe());
  assert!(
    stderr(&run).contains("charliebot backend run"),
    "the failure does not name the review: {}",
    run.describe()
  );
  assert!(
    stderr(&run).contains(&format!("pid {pid}")),
    "the failure does not name pid {pid}: {}",
    run.describe()
  );
}

fn start_name(start: ReviewStart) -> &'static str {
  match start {
    ReviewStart::InScope => "a review in the scope's cgroup",
    ReviewStart::RoundJob => "a review started through round-job.sh",
  }
}

/// A round cgroup under this user's manager, made as the runner makes one for a round. The name carries this test
/// process's id, so no earlier run's directory is in the way.
fn make_round_cgroup(launch_id: &str) -> PathBuf {
  let path = PathBuf::from(format!(
    "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/charliebot-test-{pid}-{launch_id}",
    uid = world::own_uid(),
    pid = std::process::id(),
  ));
  fs::create_dir(&path)
    .expect("a round cgroup under the user manager, which needs a systemd user session");
  path
}

/// Ends what the round cgroup still holds and removes it, as the runner does when a round ends.
fn remove_round_cgroup(path: &Path) {
  fs::write(path.join("cgroup.kill"), "1").expect("the round cgroup's cgroup.kill");
  let emptied = wait_until(Duration::from_secs(10), || {
    fs::read_to_string(path.join("cgroup.events"))
      .is_ok_and(|events| events.contains("populated 0"))
  });
  assert!(emptied, "the round cgroup {} still holds processes", path.display());
  fs::remove_dir(path).expect("the round cgroup removed");
}

#[test]
#[ignore = "integration"]
fn an_unsupported_member_kind_exits_7_before_any_input_is_sent() {
  let world = World::new();
  let mut arguments = world.agent_arguments();
  arguments[0] = "/opt/agents/gemini".to_string();
  let run = harness::run(&mut world.launcher_command_for(&world.env(), &arguments));
  assert_refused_before_input(&world, &run, "the member kind 'gemini' is not supported");
}

#[test]
#[ignore = "integration"]
fn a_gateway_member_without_its_token_exits_7_before_any_input_is_sent() {
  let world = World::new();
  let mut env = world.env();
  env.remove("ANTHROPIC_AUTH_TOKEN");
  let run = world.run(&env);
  assert_refused_before_input(&world, &run, "ANTHROPIC_AUTH_TOKEN");
}

#[test]
#[ignore = "integration"]
fn a_missing_review_key_exits_7_before_any_input_is_sent() {
  let world = World::new();
  fs::write(
    world.profile_home.join("credentials.yaml"),
    "synthetic-decoy:\n  api_key: decoy-value\n",
  )
  .expect("the profile home's credentials without the review section");
  let run = world.run(&world.env());
  assert_refused_before_input(&world, &run, REVIEW_CREDENTIAL);
}

#[test]
#[ignore = "integration"]
fn a_referenced_review_key_is_not_copied_to_the_round_host() {
  let world = World::new();
  fs::write(
    world.profile_home.join("credentials.yaml"),
    format!("{REVIEW_CREDENTIAL}:\n  api_key: \"op://Vault/Item/key\"\n"),
  )
  .expect("the profile home's credentials with a referenced review key");
  let run = world.run(&world.env());
  assert_refused_before_input(&world, &run, "is a 1Password reference");
}

#[test]
#[ignore = "integration"]
fn a_round_without_its_review_login_exits_7_before_inventory_or_scope() {
  let world = World::new();
  let launch_id = "20261101T090200Z-1-302";
  let launch = world.stage_launch(launch_id);
  fs::write(launch.join("env"), "").expect("the launch environment");
  // The launch carries the member's record and no review record.
  fs::write(launch.join("member-credential"), "ANTHROPIC_AUTH_TOKEN=synthetic-member-token\0")
    .expect("the launch's login records");

  let cargo_log = world.sandbox.root().join("preflight-cargo-builds.log");
  let mut env = world.env();
  env.insert("HOME".to_string(), world.remote_home.display().to_string());
  env.insert("FAKE_CARGO_LOG".to_string(), cargo_log.display().to_string());
  let mut command = world::scoped_command(&env);
  command.arg("bash").arg(harness::repo_root().join("dev/improve/remote-runner.sh")).args([
    launch_id,
    DIRECTION,
    &world.commit,
    "claude",
    world::LOCAL_CLAUDE_VERSION,
    "claude",
    world::LOCAL_CLAUDE_VERSION,
  ]);
  let run = harness::run(&mut command);

  assert_refused_before_start(&world, &run, "the round has no review login");
  assert!(
    !launch.join("inflight-files.txt").exists(),
    "the runner listed in-flight files before preflight"
  );
  assert!(!cargo_log.exists(), "the runner built the CLI before preflight");
}

#[test]
#[ignore = "integration"]
fn a_subscription_claude_without_its_login_exits_7_before_any_input_is_sent() {
  let world = World::new();
  let run = world.run(&world.host_login_env());
  assert_refused_before_input(&world, &run, &world.claude_login_file().display().to_string());
}

#[test]
#[ignore = "integration"]
fn a_codex_member_without_its_login_exits_7_before_any_input_is_sent() {
  let world = World::new();
  let run = harness::run(
    &mut world.launcher_command_for(&world.host_login_env(), &world.codex_arguments()),
  );
  assert_refused_before_input(
    &world,
    &run,
    &world.local_home.join(".codex/auth.json").display().to_string(),
  );
}

/// A process of this user that runs with CHARLIEBOT_HOME set to a host profile home, as a CharlieBot server on the host
/// would. It ends when the value drops.
struct ProfileHomeUser(Child);

impl ProfileHomeUser {
  fn start(profile_home: &Path) -> Self {
    let child = Command::new("sleep")
      .arg("600")
      .env("CHARLIEBOT_HOME", profile_home)
      .spawn()
      .expect("a process that uses the host profile home");
    Self(child)
  }
}

impl Drop for ProfileHomeUser {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

#[test]
#[ignore = "integration"]
fn a_live_profile_home_on_the_host_exits_7_and_starts_no_scope() {
  let world = World::new();
  let host_profile_home = world.remote_home.join(".charliebot");
  fs::create_dir_all(&host_profile_home).expect("a profile home on the host");
  let _user = ProfileHomeUser::start(&host_profile_home);
  let run = world.run(&world.env());
  assert_refused_before_start(&world, &run, &host_profile_home.display().to_string());
  let round_home = world.remote_home.join("improve/home").display().to_string();
  assert!(
    stderr(&run).contains(&format!("{round_home} needs no change")),
    "the refusal does not say the round home needs no change: {}",
    run.describe()
  );
}

/// The assertion that the launcher refused a launch with exit 7 before it sent any input, and that stderr
/// names `needle`.
fn assert_refused_before_input(world: &World, run: &Run, needle: &str) {
  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(stderr(run).contains(needle), "the refusal does not name {needle}: {}", run.describe());
  assert!(
    world.ssh_arguments().is_empty(),
    "the refused launch sent input:\n{}",
    world.ssh_arguments()
  );
}

/// The assertion that the runner refused a round with exit 7, that stderr names `needle`, and that the round
/// started no scope and no agent.
fn assert_refused_before_start(world: &World, run: &Run, needle: &str) {
  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(stderr(run).contains(needle), "the refusal does not name {needle}: {}", run.describe());
  assert!(
    !world.scope_started(),
    "the refused round started a scope:\n{}",
    world.systemctl_calls()
  );
  assert!(!world.claude_ran(), "the refused round started claude");
  assert!(!world.codex_ran(), "the refused round started codex");
}

/// The round cgroup that the round's boundary named: every start named the same charliebot-round directory under the
/// user's cgroup base, one start found it present, and the round has removed it. Returns its path.
fn assert_round_cgroup_removed(world: &World) -> String {
  let starts = world.boundary_cgroups();
  let (cgroup, _) = starts.first().expect("the round never started the boundary");
  assert!(
    starts.iter().all(|(path, _)| path == cgroup),
    "the round named more than one cgroup: {starts:?}"
  );
  assert!(
    starts.iter().any(|(_, state)| state == "present"),
    "the boundary never found its round cgroup: {starts:?}"
  );
  assert!(
    Path::new(cgroup)
      .file_name()
      .is_some_and(|name| name.to_string_lossy().starts_with("charliebot-round-")),
    "the round named no charliebot-round directory: {cgroup}"
  );
  assert!(!Path::new(cgroup).exists(), "the round cgroup survived the round: {cgroup}");
  cgroup.clone()
}

const FOCUSED_REVIEW_KEY: &str = "focused-review-key";
const FOCUSED_MEMBER_TOKEN: &str = "focused-member-token";

/// The evidence listings that the launcher's ssh calls made, read from the fake ssh's argument log: the root's listing
/// and each round's listing both print kind, size and a field after them, and nothing else of the launcher prints that.
fn evidence_listing_calls(world: &World) -> usize {
  world.ssh_arguments().matches("-printf \"%y\\0%s").count()
}

/// The evidence transfers that the launcher's ssh calls made: each one runs rsync's sending server, which takes
/// `--sender`.
fn evidence_transfer_calls(world: &World) -> usize {
  world.ssh_arguments().lines().filter(|line| *line == "--sender").count()
}

/// The time a file's status last changed, as `(seconds, nanoseconds)`.
fn status_change_time(path: &Path) -> (i64, i64) {
  let metadata = fs::metadata(path).expect("the local evidence's metadata");
  (metadata.ctime(), metadata.ctime_nsec())
}

/// The evidence root of the launch's direction, as a disk sweep class lists it.
fn evidence_root() -> String {
  format!("~/improve/{DIRECTION}/evidence")
}

/// The section that `charliebot config get disk_sweep` prints once a class lists the evidence root, with its age line
/// at 168 hours.
fn improve_evidence_section() -> String {
  json!({"classes": {"improve_evidence": {
    "roots": [evidence_root()],
    "unchanged_hours": 168,
  }}})
  .to_string()
}

/// Set the modification time of every entry under `root`, and of `root` itself, to `when`.
fn age_tree(root: &Path, when: SystemTime) {
  if root.is_dir() {
    for entry in fs::read_dir(root).expect("the tree to age") {
      age_tree(&entry.expect("a tree entry").path(), when);
    }
  }
  File::open(root)
    .expect("the entry to age")
    .set_modified(when)
    .expect("the aged modification time");
}

/// The remote evidence directory of round `stamp`.
fn remote_round(world: &World, stamp: &str) -> PathBuf {
  world.remote_home.join("improve").join(DIRECTION).join("evidence").join(stamp)
}

/// Write a remote round of ten days ago, with one file: the age line of 168 hours covers it.
fn write_old_round(world: &World) {
  let round = remote_round(world, "20261101T090000Z");
  fs::create_dir_all(&round).expect("the old round's evidence directory");
  fs::write(round.join("measure.txt"), "measurement\n").expect("the old round's evidence");
  age_tree(&round, days_ago(10));
}

#[test]
#[ignore = "integration"]
fn a_failing_disk_sweep_read_stops_the_launch_before_any_copy() {
  let world = World::new();
  fs::remove_file(&world.disk_sweep_answer).expect("the disk_sweep section to remove");

  let run = world.run(&world.env());

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains("disk_sweep"),
    "the failure does not name the read:\n{}",
    run.describe()
  );
  assert_eq!(
    evidence_listing_calls(&world),
    0,
    "the launch listed evidence:\n{}",
    world.ssh_arguments()
  );
  assert!(!world.local_evidence().exists(), "the launch copied evidence:\n{}", run.describe());
  assert!(!world.claude_ran(), "the launch started the round:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_unparsable_disk_sweep_section_stops_the_launch_before_any_copy() {
  let sections = [
    "not json at all".to_string(),
    json!({"classes": {"improve_evidence": {
      "roots": [evidence_root()],
      "unchanged_hours": "a week",
    }}})
    .to_string(),
  ];
  for section in sections {
    let world = World::new();
    world.write_disk_sweep_answer(&section);

    let run = world.run(&world.env());

    assert_eq!(run.code, 1, "{section}:\n{}", run.describe());
    assert!(
      stderr(&run).contains("disk_sweep"),
      "{section}: the failure does not name the section:\n{}",
      run.describe()
    );
    assert_eq!(
      evidence_listing_calls(&world),
      0,
      "{section}: the launch listed evidence:\n{}",
      world.ssh_arguments()
    );
    assert!(
      !world.local_evidence().exists(),
      "{section}: the launch copied evidence:\n{}",
      run.describe()
    );
  }
}

/// Launch over an old round and a fresh one with `section` as the disk sweep section, and assert that the fresh round
/// arrives and that the old round arrives exactly when `old_arrives`.
fn assert_old_round_copy(section: &serde_json::Value, old_arrives: bool) {
  let world = World::new();
  world.write_disk_sweep_answer(&section.to_string());
  write_old_round(&world);
  let fresh = remote_round(&world, "20261102T090000Z");
  fs::create_dir_all(&fresh).expect("the fresh round's evidence directory");
  fs::write(fresh.join("measure.txt"), "fresh\n").expect("the fresh round's evidence");

  let run = world.run(&world.env());

  assert_eq!(run.code, 0, "{section}:\n{}", run.describe());
  assert_eq!(
    fs::read_to_string(world.local_evidence().join("20261102T090000Z/measure.txt"))
      .unwrap_or_else(|error| panic!("{section}: the fresh round: {error}\n{}", run.describe())),
    "fresh\n"
  );
  assert_eq!(
    world.local_evidence().join("20261101T090000Z/measure.txt").is_file(),
    old_arrives,
    "{section}:\n{}",
    run.describe()
  );
}

/// The assertion that the launcher refused a launch with exit 8 before it sent any input: the login's token has less
/// life than a round needs, and stderr names the login and says no round started.
fn assert_short_before_input(world: &World, run: &Run, login: &Path) {
  assert_eq!(run.code, 8, "{}", run.describe());
  let message = stderr(run);
  assert!(
    message.contains(&login.display().to_string())
      && message.contains("min of access-token life left"),
    "the refusal does not name the login and its life: {message}"
  );
  // The login's path names the runner's TMPDIR under /dev/shm, which carries the runner's process id, so a substring
  // match fails whenever that id holds 401 or 403. The status codes are matched as whole words instead.
  let words: Vec<&str> = message.split(|c: char| !c.is_ascii_alphanumeric()).collect();
  assert!(
    !words.contains(&"401") && !words.contains(&"403"),
    "the refusal names an auth status: {message}"
  );
  assert!(
    world.ssh_arguments().is_empty(),
    "the short login sent input:\n{}",
    world.ssh_arguments()
  );
}

#[test]
#[ignore = "integration"]
fn a_subscription_login_that_does_not_parse_exits_7_naming_the_file_before_any_input() {
  let world = World::new();
  fs::create_dir_all(&world.claude_login_dir).expect("the Claude login directory");
  fs::write(world.claude_login_file(), "{\"claudeAiOauth\":").expect("the truncated login");
  let run = world.run(&world.host_login_env());
  assert_refused_before_input(&world, &run, &world.claude_login_file().display().to_string());
}

#[test]
#[ignore = "integration"]
fn a_subscription_login_without_a_numeric_expiry_exits_7_naming_the_file_before_any_input() {
  let world = World::new();
  fs::create_dir_all(&world.claude_login_dir).expect("the Claude login directory");
  fs::write(
    world.claude_login_file(),
    r#"{"claudeAiOauth":{"accessToken":"synthetic","expiresAt":"soon"}}"#,
  )
  .expect("the login without a numeric expiry");
  let run = world.run(&world.host_login_env());
  assert_refused_before_input(&world, &run, &world.claude_login_file().display().to_string());
}

#[test]
#[ignore = "integration"]
fn a_subscription_login_with_less_than_four_hours_of_token_life_exits_8_before_any_input() {
  let world = World::new();
  world.write_claude_login(expiry_ms(3));
  let run = world.run(&world.host_login_env());
  assert_short_before_input(&world, &run, &world.claude_login_file());
  assert!(!world.claude_ran(), "a short login started claude:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_codex_login_with_less_than_four_hours_of_token_life_exits_8_before_any_input() {
  let world = World::new();
  world.write_codex_login(world::now_seconds() + 2 * 3600);
  let run = harness::run(
    &mut world.launcher_command_for(&world.host_login_env(), &world.codex_arguments()),
  );
  assert_short_before_input(&world, &run, &world.local_home.join(".codex/auth.json"));
  assert!(!world.codex_ran(), "a short login started codex:\n{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_missing_token_life_threshold_exits_7_before_any_input() {
  let world = World::new();
  let mut env = world.env();
  env.remove("IMPROVE_TOKEN_MIN_SECONDS");

  let run = world.run(&env);

  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(stderr(&run).contains("IMPROVE_TOKEN_MIN_SECONDS is not set"), "{}", run.describe());
  assert!(world.ssh_arguments().is_empty(), "a missing threshold contacted the host");
}

/// The forwarded form of a codex login whose access token expires at `exp`: the refresh token is the empty string,
/// as the launch sends it.
fn forwarded_codex_login(exp: i64) -> String {
  let mut login: Value =
    serde_json::from_str(&world::codex_login_json(exp)).expect("the fixture login is JSON");
  login["tokens"]["refresh_token"] = json!("");
  login.to_string()
}

/// Make a codex launch's directory with its member credential holding `forwarded`, the login the launch carries.
fn codex_in_scope_fixture(world: &World, launch_id: &str, forwarded: &str) {
  let launch = world.stage_launch(launch_id);
  write_member_credential(&launch, &[("IMPROVE_CODEX_AUTH", forwarded)]);
}

#[test]
#[ignore = "integration"]
fn the_in_scope_codex_round_runs_under_a_codex_home_holding_its_login_at_mode_600() {
  let world = World::new();
  let round_tmp = world.round_tmp(FOCUS_DIRECTION);
  let launch_id = "20261101T090300Z-1-303";
  let forwarded = forwarded_codex_login(world::now_seconds() + 200 * 3600);
  codex_in_scope_fixture(&world, launch_id, &forwarded);
  fs::create_dir(&round_tmp).expect("the round's directory");
  // The round's start asks the codex on PATH which skills it lists: this stub lists none, with the section marker.
  let discovery = world.sandbox.dir("codex-discovery");
  let answer = format!(
    "#!/usr/bin/env bash\nif [[ ${{1-}} == debug ]]; then\n  printf '%s\\n' '{}'\nfi\n",
    world::NO_SKILLS_DISCOVERY
  );
  harness::write_executable(&discovery.join("codex"), answer);
  let path = format!("{}:/usr/local/bin:/usr/bin:/bin", discovery.display());

  let run = run_in_scope_with(&world, launch_id, "codex", &[("PATH", path)]);

  let scope_env =
    fs::read_to_string(world.sandbox.root().join("scope-env.txt")).unwrap_or_default();
  let found = fs::read_to_string(world.sandbox.root().join("scope-auth.json")).ok();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    scope_env.contains(&format!("CODEX_HOME={}\n", round_tmp.join("codex-home").display())),
    "{scope_env}"
  );
  assert!(scope_env.contains("CODEX_AUTH_MODE=600\n"), "the login is not mode 600:\n{scope_env}");
  let found = found.expect("the stub improve-sandbox copied the login");
  assert_eq!(
    serde_json::from_str::<Value>(&found).expect("the round's login is JSON"),
    serde_json::from_str::<Value>(&forwarded).expect("the forwarded login is JSON"),
    "the round's login is not the forwarded one"
  );
}

#[test]
#[ignore = "integration"]
fn a_codex_round_refuses_a_round_directory_that_is_a_symbolic_link() {
  let world = World::new();
  let round_tmp = world.round_tmp(FOCUS_DIRECTION);
  let target = world.sandbox.dir("elsewhere");
  std::os::unix::fs::symlink(&target, &round_tmp).expect("the symbolic link");
  let launch_id = "20261101T090400Z-1-304";
  codex_in_scope_fixture(
    &world,
    launch_id,
    &forwarded_codex_login(world::now_seconds() + 200 * 3600),
  );

  let run = run_in_scope(&world, launch_id, "codex");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(&format!("{} is a symbolic link", round_tmp.display())),
    "{}",
    run.describe()
  );
  assert!(!target.join("codex-home").exists(), "a Codex home was made through the link");
}

#[test]
#[ignore = "integration"]
fn a_codex_round_refuses_a_codex_home_that_is_a_symbolic_link() {
  let world = World::new();
  let round_tmp = world.round_tmp(FOCUS_DIRECTION);
  fs::create_dir(&round_tmp).expect("the round's directory");
  let target = world.sandbox.dir("elsewhere");
  let codex_home = round_tmp.join("codex-home");
  std::os::unix::fs::symlink(&target, &codex_home).expect("the symbolic link");
  let launch_id = "20261101T090500Z-1-305";
  codex_in_scope_fixture(
    &world,
    launch_id,
    &forwarded_codex_login(world::now_seconds() + 200 * 3600),
  );

  let run = run_in_scope(&world, launch_id, "codex");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(&format!("{} is a symbolic link", codex_home.display())),
    "{}",
    run.describe()
  );
  assert!(!target.join("auth.json").exists(), "a login was written through the link");
}

#[test]
#[ignore = "integration"]
fn a_codex_round_refuses_a_codex_home_another_user_owns() {
  let world = World::new();
  let round_tmp = world.round_tmp(FOCUS_DIRECTION);
  fs::create_dir_all(round_tmp.join("codex-home")).expect("the Codex home");
  // A stat that reports another owner for the Codex home only; the round's own directory keeps its real owner.
  let stub = world.sandbox.dir("owner-stub");
  harness::write_executable(
    &stub.join("stat"),
    r#"#!/usr/bin/env bash
# Reports uid 0 for the Codex home, and the real owner for every other path.
if [[ $* == *codex-home* ]]; then
  printf '0\n'
else
  command -p stat "$@"
fi
"#,
  );
  let launch_id = "20261101T090600Z-1-306";
  codex_in_scope_fixture(
    &world,
    launch_id,
    &forwarded_codex_login(world::now_seconds() + 200 * 3600),
  );
  let path = format!("{}:/usr/local/bin:/usr/bin:/bin", stub.display());

  let run = run_in_scope_with(&world, launch_id, "codex", &[("PATH", path)]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains("codex-home is not owned by the runner's user"),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_codex_round_refuses_a_parent_directory_another_user_owns() {
  let world = World::new();
  let round_tmp = world.round_tmp(FOCUS_DIRECTION);
  fs::create_dir(&round_tmp).expect("the round's directory");
  let stub = world.sandbox.dir("owner-stub");
  harness::write_executable(
    &stub.join("stat"),
    format!(
      r#"#!/usr/bin/env bash
# Reports uid 0 for the round directory, and the real owner for every other path.
if [[ $* == *"{}"* ]]; then
  printf '0\n'
else
  command -p stat "$@"
fi
"#,
      round_tmp.display()
    ),
  );
  let launch_id = "20261101T090700Z-1-307";
  codex_in_scope_fixture(
    &world,
    launch_id,
    &forwarded_codex_login(world::now_seconds() + 200 * 3600),
  );
  let path = format!("{}:/usr/local/bin:/usr/bin:/bin", stub.display());

  let run = run_in_scope_with(&world, launch_id, "codex", &[("PATH", path)]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(stderr(&run).contains("is not owned by the runner's user"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_start_refuses_a_codex_parent_symlink_before_removing_its_target_login() {
  let world = World::new_with_direction(SYMLINK_DIRECTION);
  let round_tmp = world.round_tmp(SYMLINK_DIRECTION);
  let target = world.sandbox.dir("elsewhere");
  let auth = target.join("codex-home/auth.json");
  fs::create_dir_all(auth.parent().expect("the target Codex home")).expect("the target Codex home");
  fs::write(&auth, "synthetic-codex-auth").expect("the target login");
  std::os::unix::fs::symlink(&target, &round_tmp).expect("the round directory symlink");

  let run = world.run(&world.env());

  let login_kept = fs::read_to_string(&auth).expect("the target login remains readable");
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(stderr(&run).contains("is a symbolic link"), "{}", run.describe());
  assert!(login_kept == "synthetic-codex-auth", "the start sweep changed the target login");
}

#[test]
#[ignore = "integration"]
fn a_start_refuses_a_codex_home_symlink_before_removing_its_target_login() {
  let world = World::new_with_direction(SYMLINK_DIRECTION);
  let round_tmp = world.round_tmp(SYMLINK_DIRECTION);
  fs::create_dir(&round_tmp).expect("the round directory");
  let target = world.sandbox.dir("elsewhere");
  let auth = target.join("auth.json");
  fs::write(&auth, "synthetic-codex-auth").expect("the target login");
  let codex_home = round_tmp.join("codex-home");
  std::os::unix::fs::symlink(&target, &codex_home).expect("the Codex home symlink");

  let run = world.run(&world.env());

  let login_kept = fs::read_to_string(&auth).expect("the target login remains readable");
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(stderr(&run).contains("is a symbolic link"), "{}", run.describe());
  assert!(login_kept == "synthetic-codex-auth", "the start sweep changed the target login");
}

#[test]
#[ignore = "integration"]
fn a_duplicate_codex_fire_leaves_the_live_login_and_removes_its_own_launch_directory() {
  let world = World::new();
  world.write_codex_login(world::now_seconds() + 200 * 3600);
  let mut leader = spawn_live_round(&world, DIRECTION);
  let live_login = world.codex_home_directory().join("auth.json");
  fs::create_dir_all(live_login.parent().expect("the Codex home"))
    .expect("the live round's Codex home");
  fs::write(&live_login, "LIVE-CODEX-LOGIN").expect("the live round's login");
  let mut env = world.host_login_env();
  env.insert("FAKE_SCOPE_STATE".to_string(), "active".to_string());

  let run = harness::run(&mut world.launcher_command_for(&env, &world.codex_arguments()));

  stop_live_round(&mut leader);
  let kept = fs::read_to_string(&live_login);
  let _ = fs::remove_file(&live_login);
  assert_eq!(run.code, 5, "{}", run.describe());
  assert!(
    kept.as_ref().is_ok_and(|login| login == "LIVE-CODEX-LOGIN"),
    "the duplicate fire changed the live login"
  );
  assert!(!world.codex_ran(), "the duplicate fire started codex:\n{}", run.describe());
  let launches: Vec<String> = fs::read_dir(world.remote_home.join("improve/launch"))
    .expect("the launch directories")
    .map(|entry| {
      entry.expect("a launch directory entry").file_name().to_string_lossy().into_owned()
    })
    .collect();
  assert_eq!(launches, ["20261103T120000Z-9-900"], "the duplicate fire left its launch directory");
}

#[test]
#[ignore = "integration"]
fn a_wrapper_of_another_launch_of_the_direction_refuses_the_start() {
  let world = World::new();
  let launch_id = "20261103T120000Z-9-900";
  let launch = world.remote_home.join("improve/launch").join(launch_id);
  fs::create_dir_all(&launch).expect("the live wrapper's launch directory");
  fs::write(launch.join("remote-runner.sh"), "#!/usr/bin/env bash\nsleep 30\n")
    .expect("the wrapper script");
  let mut env = Env::new();
  env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
  let mut command = harness::command("bash", &env);
  command.arg(launch.join("remote-runner.sh")).args([launch_id, DIRECTION, "commit", "claude"]);
  let mut wrapper = harness::spawn(&mut command);

  let run = world.run(&world.env());

  stop_live_round(&mut wrapper);
  assert_eq!(run.code, 5, "{}", run.describe());
  assert!(
    stderr(&run).contains("so the direction clone keeps its checkout"),
    "the clone sync did not refuse the wrapper:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn two_launches_prepared_at_once_keep_their_own_member_records_and_the_review_key() {
  let world = World::new();
  let first = "20261101T100000Z-1-400";
  let second = "20261101T100000Z-2-401";
  let launches = world.remote_home.join("improve/launch");
  fs::create_dir_all(launches.join(first)).expect("the first launch directory");
  fs::create_dir_all(launches.join(second)).expect("the second launch directory");
  let review = ("REVIEW_ANTHROPIC_AUTH_TOKEN", REVIEW_KEY);
  let first_member = ("ANTHROPIC_AUTH_TOKEN", "synthetic-first-gateway-token");
  let second_member = ("IMPROVE_CODEX_AUTH", "{\"synthetic\":\"second-launch\"}");
  let children: Vec<_> = [(first, first_member), (second, second_member)]
    .into_iter()
    .map(|(launch_id, member)| prepare_in_background(&world, launch_id, &[member, review]))
    .collect();
  for child in children {
    let output = child.wait_with_output().expect("the prepare call finished");
    assert!(output.status.success(), "prepare failed: {}", String::from_utf8_lossy(&output.stderr));
  }

  assert!(
    member_records(&launches.join(first).join("member-credential"))
      == [
        "ANTHROPIC_AUTH_TOKEN=synthetic-first-gateway-token",
        "REVIEW_ANTHROPIC_AUTH_TOKEN=synthetic-review-key"
      ],
    "the first launch's records changed"
  );
  assert!(
    member_records(&launches.join(second).join("member-credential"))
      == [
        "IMPROVE_CODEX_AUTH={\"synthetic\":\"second-launch\"}",
        "REVIEW_ANTHROPIC_AUTH_TOKEN=synthetic-review-key"
      ],
    "the second launch's records changed"
  );
  // Prepare writes the launches' records only: the round's credentials file is the scope's to write.
  assert!(
    !world.remote_home.join("improve/home/credentials.yaml").exists(),
    "prepare wrote the round's credentials file"
  );
  for launch_id in [first, second] {
    let mode = fs::metadata(launches.join(launch_id).join("member-credential"))
      .expect("the member credential")
      .permissions()
      .mode();
    assert_eq!(mode & 0o777, 0o600, "the member credential of {launch_id} has mode {mode:o}");
  }
}

/// Start `--prepare` for one launch with its records on standard input, and return the running child.
fn prepare_in_background(world: &World, launch_id: &str, records: &[(&str, &str)]) -> Child {
  let mut env = Env::new();
  env.insert("HOME".to_string(), world.remote_home.display().to_string());
  env.insert("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".to_string());
  let mut command = harness::command("bash", &env);
  command
    .arg(harness::repo_root().join("dev/improve/remote-runner.sh"))
    .args(["--prepare", launch_id])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
  let mut child = command.spawn().expect("the prepare call starts");
  let mut bytes = Vec::new();
  for (name, value) in records {
    bytes.extend_from_slice(format!("{name}={value}").as_bytes());
    bytes.push(0);
  }
  if let Some(mut stdin) = child.stdin.take() {
    stdin.write_all(&bytes).expect("the records reach the prepare call");
  }
  child
}

/// The records of a member-credential file, each as its `NAME=value` text.
fn member_records(path: &Path) -> Vec<String> {
  let bytes = fs::read(path).expect("the member credential file");
  bytes
    .split(|byte| *byte == 0)
    .filter(|record| !record.is_empty())
    .map(|record| String::from_utf8_lossy(record).into_owned())
    .collect()
}

#[test]
#[ignore = "integration"]
fn an_approval_prompt_exits_3_inside_five_seconds() {
  let world = World::new();
  let approval = world.sandbox.root().join("approval-needed");
  fs::write(&approval, "1\n").expect("the approval marker");
  let mut env = world.env();
  env.insert("SSH_APPROVAL_FILE".to_string(), approval.display().to_string());
  let start = Instant::now();
  let run = world.run(&env);
  let elapsed = start.elapsed();
  assert_eq!(run.code, 3, "{}", run.describe());
  assert!(elapsed < Duration::from_secs(5), "the launcher waited {elapsed:?} for the approval");
  let text = stderr(&run);
  assert!(text.contains("asks for a login approval"), "the message names no approval: {text}");
  assert!(text.contains("/host-auth"), "the message names no approval page: {}", run.describe());
  assert!(
    text.contains("https://login.tailscale.com/a/synthetic-approval"),
    "the message does not quote the login link ssh printed: {text}"
  );
  assert!(!text.contains("did not answer"), "an approval was reported as an absent host: {text}");
  assert!(!world.claude_ran(), "the round started although the connection needed an approval");
  assert!(
    !world.ssh_arguments().contains("remote-runner.sh"),
    "the launcher started the runner before the preflight passed:\n{}",
    world.ssh_arguments()
  );
}

/// A host that does not answer names the ssh error and sends the line manager to no approval page. An approval page
/// for a host that cannot answer sends the line manager to check a login instead of the host, so the preflight must
/// not print one.
#[test]
#[ignore = "integration"]
fn an_unreachable_host_names_the_ssh_error_and_no_approval_page() {
  let world = World::new();
  let error = world.sandbox.root().join("unreachable.txt");
  fs::write(&error, "ssh: connect to host synthetic-improve-host port 22: Connection timed out\n")
    .expect("the unreachable host's error");
  let mut env = world.env();
  env.insert("SSH_UNREACHABLE_FILE".to_string(), error.display().to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 3, "{}", run.describe());
  let text = stderr(&run);
  assert!(
    text.contains("failed at the preflight"),
    "the message does not name the failed ssh call:\n{text}"
  );
  assert!(
    text.contains("ssh: connect to host synthetic-improve-host port 22: Connection timed out"),
    "the message does not quote the ssh error:\n{text}"
  );
  assert!(
    !text.contains("did not answer"),
    "the message claims a cause beyond ssh's error:\n{text}"
  );
  assert!(
    !text.contains("/host-auth"),
    "an unreachable host sent the line manager to the approval page:\n{text}"
  );
  assert!(!world.claude_ran(), "the round started although the host did not answer");
}

/// A host that answers but refuses the login names the ssh error and no approval page. The evidence shows a host that
/// answered, so the message claims no absent host: the defect was the blanket cause, not the approval alone.
#[test]
#[ignore = "integration"]
fn a_publickey_denial_names_the_ssh_error_and_no_approval_page() {
  let world = World::new();
  let mut env = world.env();
  env.insert("SSH_DENY_PUBLICKEY".to_string(), "1".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 3, "{}", run.describe());
  let text = stderr(&run);
  assert!(
    text.contains("synthetic-user@improve.example.ts.net: Permission denied (publickey)."),
    "the message does not quote the ssh error:\n{text}"
  );
  assert!(
    !text.contains("did not answer"),
    "the message claims an absent host although the host answered:\n{text}"
  );
  assert!(
    !text.contains("/host-auth"),
    "a publickey denial sent the line manager to the approval page:\n{text}"
  );
  assert!(!world.claude_ran(), "the round started although the login was denied");
}

/// A host that stops answering after the preflight gives the input send the same treatment: the ssh error, and no
/// approval page.
#[test]
#[ignore = "integration"]
fn a_failed_input_send_names_the_ssh_error_and_no_approval_page() {
  let world = World::new();
  let mut env = world.env();
  env.insert("SSH_FAIL_SEND".to_string(), "1".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 3, "{}", run.describe());
  let text = stderr(&run);
  assert!(
    text.contains("failed at the input send"),
    "the message does not name the failed ssh call:\n{text}"
  );
  assert!(
    text.contains("Connection timed out"),
    "the message does not quote the ssh error:\n{text}"
  );
  assert!(
    !text.contains("did not answer"),
    "the message claims a cause beyond ssh's error:\n{text}"
  );
  assert!(
    !text.contains("/host-auth"),
    "a failed send sent the line manager to the approval page:\n{text}"
  );
  assert!(!world.claude_ran(), "the round started although the input send failed");
}

#[test]
#[ignore = "integration"]
fn a_round_without_a_direction_exits_6() {
  let world = World::new();
  fs::remove_file(
    world.profile_home.join("config.d/cron.d").join(format!("improve-{DIRECTION}.yaml")),
  )
  .expect("remove the task file");
  let run = world.run(&world.env());
  assert_eq!(run.code, 6, "{}", run.describe());
  assert!(!world.claude_ran(), "the round started without a direction");
  assert!(!world.ssh_arguments().contains("remote-runner.sh"), "{}", world.ssh_arguments());
}

#[test]
#[ignore = "integration"]
fn a_scan_task_alone_exits_6_and_names_it() {
  let world = World::new();
  let cron_dir = world.profile_home.join("config.d/cron.d");
  fs::remove_file(cron_dir.join(format!("improve-{DIRECTION}.yaml")))
    .expect("remove the direction task file");
  let scan_task = format!("improve-{DIRECTION}-rewrite-scan.yaml");
  fs::write(
    cron_dir.join(&scan_task),
    format!("prompt_file: dev/improve/rewrite-scan-{DIRECTION}.md\nsession_id: {PARENT_ID}\n"),
  )
  .expect("the scan task file");
  let run = world.run(&world.env());
  assert_eq!(run.code, 6, "{}", run.describe());
  assert!(
    stderr(&run).contains(&scan_task),
    "the error did not name the scan task:\n{}",
    run.describe()
  );
  assert!(!world.claude_ran(), "the round started without a direction");
  assert!(!world.ssh_arguments().contains("remote-runner.sh"), "{}", world.ssh_arguments());
}

#[test]
#[ignore = "integration"]
fn two_direction_tasks_exit_6_and_name_both() {
  let world = World::new();
  let second_task = format!("improve-{OTHER_DIRECTION}.yaml");
  fs::write(
    world.profile_home.join("config.d/cron.d").join(&second_task),
    format!("prompt_file: dev/improve/{OTHER_DIRECTION}.md\nsession_id: {PARENT_ID}\n"),
  )
  .expect("the second direction task");
  let run = world.run(&world.env());
  assert_eq!(run.code, 6, "{}", run.describe());
  let text = stderr(&run);
  assert!(
    text.contains(&format!("improve-{DIRECTION}.yaml")) && text.contains(&second_task),
    "the error did not name both direction tasks:\n{text}"
  );
  assert!(!world.claude_ran(), "the round started with two directions");
  assert!(!world.ssh_arguments().contains("remote-runner.sh"), "{}", world.ssh_arguments());
}

#[test]
#[ignore = "integration"]
fn a_worker_session_without_a_parent_exits_6() {
  let world = World::new();
  let metadata = world.profile_home.join("sessions").join(world::SESSION_ID).join("metadata.json");
  fs::write(&metadata, "{\n  \"id\": \"synthetic\"\n}\n").expect("the metadata without a parent");
  let run = world.run(&world.env());
  assert_eq!(run.code, 6, "{}", run.describe());
  assert!(!world.claude_ran());
  assert!(!world.ssh_arguments().contains("remote-runner.sh"), "{}", world.ssh_arguments());
}

#[test]
#[ignore = "integration"]
fn a_missing_direction_clone_exits_4_and_starts_no_claude() {
  let world = World::new();
  fs::remove_dir_all(world.remote_home.join("improve").join(DIRECTION).join("charlie-bot"))
    .expect("remove the clone");
  let run = world.run(&world.env());
  assert_eq!(run.code, 4, "{}", run.describe());
  assert!(!world.claude_ran(), "the round started without its clone");
  assert!(stderr(&run).contains("clone"), "{}", run.describe());
  assert!(!world.systemd_run_log.exists(), "a scope started without the clone");
}

#[test]
#[ignore = "integration"]
fn a_failed_in_flight_list_names_its_step_and_exit_status() {
  let world = World::new();
  // The launcher's in-flight list fetches origin/main through the insteadOf rule, which names a bare copy. Removing the
  // copy makes that fetch fail before any call reaches the host.
  fs::remove_dir_all(world.sandbox.root().join("remotes/runtime.git"))
    .expect("remove the bare copy of origin");
  let run = world.run(&world.env());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains("cannot list the in-flight files on this host: inflight-files exited 1"),
    "the failed list does not name its exit status:\n{}",
    run.describe()
  );
  assert!(
    stderr(&run).contains("cannot fetch origin/main"),
    "the failed fetch is not named:\n{}",
    run.describe()
  );
  assert!(
    !world.scope_started(),
    "a round started after its in-flight list failed:\n{}",
    run.describe()
  );
}

/// The round's record directories under the remote home, named by launch id.
fn round_records(world: &World) -> Vec<PathBuf> {
  let Ok(entries) = fs::read_dir(world.remote_home.join("improve/results")) else {
    return Vec::new();
  };
  entries.map(|entry| entry.expect("a round record entry").path()).collect()
}

#[test]
#[ignore = "integration"]
fn a_dropped_connection_whose_round_left_no_status_exits_9_and_names_the_launch() {
  let world = World::new();
  let mut env = world.env();
  // The connection drops before the host runs the start: no runner, no status.
  env.insert("SSH_DROP_BEFORE_START".to_string(), "1".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 9, "{}", run.describe());
  assert!(stderr(&run).contains("left no result"), "{}", run.describe());
  assert!(stderr(&run).contains("improve-test_perf.scope"), "{}", run.describe());
  assert!(!world.claude_ran(), "the round started after its start had dropped");
}

/// A fake live round of `direction`: a leader whose command line the runner's round state reads, beside the
/// launch directory that command line names. The caller stops the leader after the run.
fn spawn_live_round(world: &World, direction: &str) -> Child {
  let launch_id = "20261103T120000Z-9-900";
  let launch = world.remote_home.join("improve/launch").join(launch_id);
  fs::create_dir_all(&launch).expect("the live round's launch directory");
  fs::write(launch.join("remote-runner.sh"), "#!/usr/bin/env bash\nsleep 30\n")
    .expect("the leader script");
  let mut env = Env::new();
  env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
  let mut command = harness::command("bash", &env);
  command.arg(launch.join("remote-runner.sh")).args(["--in-scope", launch_id, direction]);
  harness::spawn(&mut command)
}

/// The stop of a leader that [`spawn_live_round`] started: the children first, since a lone kill of the
/// bash that started them leaves them running.
fn stop_live_round(leader: &mut Child) {
  let _ = Command::new("pkill").args(["-KILL", "-P", &leader.id().to_string()]).status();
  leader.kill().expect("stop the fake round's leader");
  let _ = leader.wait();
}

#[test]
#[ignore = "integration"]
fn a_failing_pull_request_files_api_call_stops_the_list_with_an_error() {
  let world = World::new();
  let pull_requests = world.sandbox.root().join("open-pull-requests.tsv");
  fs::write(&pull_requests, "12\tcharliebot/task-open\tpr-only.md\n")
    .expect("the open pull requests");
  let mut env = world.env();
  env.insert("FAKE_GH_PRS".to_string(), pull_requests.display().to_string());
  env.insert("FAKE_GH_FAIL_FILES".to_string(), "1".to_string());

  let run = run_inflight_list_with_env(&world, &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("cannot read the open pull request condition for PR 12"),
    "the error does not name the PR condition:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_branch_does_not_claim_a_path_it_restores_to_its_merge_base() {
  let world = World::new();
  fs::write(world.repo.join("restored.md"), "base\n").expect("the base file");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "add the base file"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  let checkout = world.sandbox.root().join("restored-checkout");
  world.git(
    &world.repo,
    &["worktree", "add", "-q", &checkout.display().to_string(), "-b", "charliebot/restored"],
  );

  fs::write(checkout.join("restored.md"), "temporary change\n").expect("the temporary change");
  world.git(&checkout, &["commit", "-q", "-am", "change the file"]);
  fs::write(checkout.join("restored.md"), "base\n").expect("restore the base contents");
  world.git(&checkout, &["commit", "-q", "-am", "restore the file"]);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    !lists_path(&run.stdout, "restored.md"),
    "the branch claims a path that its final tree restores to the merge base:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn an_other_directions_clone_that_refuses_the_transfer_stops_the_round_with_exit_1() {
  let world = World::new();
  let clone = world.other_direction_clone(OTHER_DIRECTION);
  // The clone's inflight ref is locked, so the local transfer of the round's origin/main into it fails. The round must
  // stop and name that clone rather than build its in-flight list without the ux clone's files.
  let lock = clone.join(".git/refs/improve/inflight").join(format!("{DIRECTION}.lock"));
  fs::create_dir_all(lock.parent().expect("the ref directory")).expect("the ref directory");
  fs::write(&lock, "").expect("the ref lock");

  let run = world.run(&world.env());

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(&format!("cannot fetch origin/main in {}", clone.display())),
    "the round did not name the clone it could not update:\n{}",
    run.describe()
  );
  assert!(!world.claude_ran(), "the round started without the ux clone's in-flight files");
}

/// Runs the round's wrapper, `remote-runner.sh`, on a launch staged under `launch_id`, with the arguments the start sends.
fn run_round_wrapper(world: &World, launch_id: &str) -> Run {
  let mut env = world.env();
  env.insert("HOME".to_string(), world.remote_home.display().to_string());
  let mut command = world::scoped_command(&env);
  command.arg("bash").arg(world.repo.join("dev/improve/remote-runner.sh")).args([
    launch_id,
    DIRECTION,
    world.commit.as_str(),
    "claude",
    LOCAL_CLAUDE_VERSION,
    "claude",
    LOCAL_CLAUDE_VERSION,
  ]);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn a_launch_whose_skills_name_another_revision_than_its_charliebot_stops_before_any_side_effect() {
  let world = World::new();
  let launch = world.stage_launch("skills-mismatch");
  let skills_revision = "2".repeat(40);
  fs::write(launch.join("skills-revision"), format!("{skills_revision}\n"))
    .expect("the launch's skills revision");

  let run = run_round_wrapper(&world, "skills-mismatch");

  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(
    stderr(&run).contains(&skills_revision) && stderr(&run).contains(&world.commit),
    "the refusal does not name both revisions: {}",
    run.describe()
  );
  assert!(
    !world.scope_started(),
    "the refused round started a scope:\n{}",
    world.systemctl_calls()
  );
  assert!(!world.claude_ran(), "the refused round started claude");
}

#[test]
#[ignore = "integration"]
fn a_launch_whose_kit_names_another_revision_than_its_charliebot_stops_before_any_side_effect() {
  let world = World::new();
  let launch = world.stage_launch("kit-mismatch");
  let kit_revision = "1".repeat(40);
  fs::write(launch.join("kit-revision"), format!("{kit_revision}\n"))
    .expect("the launch's kit revision");

  let run = run_round_wrapper(&world, "kit-mismatch");

  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(
    stderr(&run).contains(&kit_revision) && stderr(&run).contains(&world.commit),
    "the refusal does not name both revisions: {}",
    run.describe()
  );
  assert!(
    !world.scope_started(),
    "the refused round started a scope:\n{}",
    world.systemctl_calls()
  );
  assert!(!world.claude_ran(), "the refused round started claude");
}

#[test]
#[ignore = "integration"]
fn a_launcher_checkout_whose_dev_improve_differs_from_head_exits_7_before_any_input_is_sent() {
  let world = World::new();
  let script = world.repo.join("dev/improve/clone-check.sh");
  let edited = format!(
    "{}# An edit that HEAD does not hold.\n",
    fs::read_to_string(&script).expect("the clone check")
  );
  fs::write(&script, edited).expect("the edited clone check");

  let run = world.run(&world.env());

  assert_refused_before_input(&world, &run, "differs from HEAD");
}

#[test]
#[ignore = "integration"]
fn a_locked_origin_main_ref_does_not_stop_the_launchers_in_flight_list() {
  let world = World::new();
  // The origin's main moves ahead of the checkout's tracking ref, so the script's fetch has a ref
  // to write, as a live host's does.
  fs::write(world.repo.join("advanced.md"), "later\n").expect("the main commit's file");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "advance main"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  world.git(&world.repo, &["update-ref", "refs/remotes/origin/main", &world.commit]);
  world.git(&world.repo, &["reset", "-q", "--hard", &world.commit]);
  // A worktree branch whose work origin/main does not hold, as a live line's checkout is.
  let checkout = world.sandbox.root().join("locked-checkout");
  world.git(&world.repo, &["branch", "charliebot/locked"]);
  world.git(
    &world.repo,
    &["worktree", "add", "-q", &checkout.display().to_string(), "charliebot/locked"],
  );
  fs::write(checkout.join("locked.md"), "topic\n").expect("the topic's file");
  world.git(&checkout, &["add", "-A"]);
  world.git(&checkout, &["commit", "-q", "-m", "synthetic locked topic"]);
  fs::write(checkout.join("dirty.md"), "uncommitted\n").expect("the uncommitted change");
  // The lock a concurrent fetch of this checkout holds while it writes the shared tracking ref.
  fs::create_dir_all(world.repo.join(".git/refs/remotes/origin")).expect("the ref directory");
  fs::write(world.repo.join(".git/refs/remotes/origin/main.lock"), "").expect("the ref lock");
  let fetch_head = world.repo.join(".git/FETCH_HEAD");
  fs::remove_file(&fetch_head).expect("remove the setup fetch's FETCH_HEAD");

  let mut command = harness::command("bash", &world.env());
  // The launcher runs the script out of its checkout, so this run does too.
  command
    .arg(world.repo.join("dev/improve/inflight-files.sh"))
    .arg(format!("improve/{DIRECTION}/"));
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  let locked_tip = branch_tip(&world, &world.repo, "charliebot/locked");
  for listed in [
    absent_local_only_line("locked.md", "charliebot/locked", &locked_tip),
    "dirty.md\tcharliebot/locked\tabsent-on-origin-main,local-only".to_string(),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list misses {listed}:\n{}",
      run.describe()
    );
  }
  assert!(!fetch_head.exists(), "the launcher's in-flight list wrote the shared FETCH_HEAD");
}

#[test]
#[ignore = "integration"]
fn an_unowned_worktree_keeps_a_path_that_main_deleted() {
  let world = World::new();
  // Two tracked files on main, as a live repository's paths are.
  fs::write(world.repo.join("old.md"), "old\n").expect("the old path's file");
  fs::write(world.repo.join("live.md"), "live\n").expect("the live path's file");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "add the fixture files"]);
  // A worktree branch that changes both paths, as a live line's checkout is.
  let checkout = world.sandbox.root().join("renamed-checkout");
  world.git(
    &world.repo,
    &["worktree", "add", "-q", &checkout.display().to_string(), "-b", "charliebot/renamed"],
  );
  fs::write(checkout.join("old.md"), "topic\n").expect("the old path's topic change");
  fs::write(checkout.join("live.md"), "topic\n").expect("the live path's topic change");
  world.git(&checkout, &["add", "-A"]);
  world.git(&checkout, &["commit", "-q", "-m", "synthetic rename topic"]);
  // main deletes the old path after the branch's base, as a rename's landing does.
  world.git(&world.repo, &["rm", "-q", "old.md"]);
  world.git(&world.repo, &["commit", "-q", "-m", "drop the old name"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  // The worktree directory still carries the old path's uncommitted change, beside a live one and
  // an untracked file. An open pull request holds its own path.
  fs::write(checkout.join("old.md"), "uncommitted\n").expect("the old path's uncommitted change");
  fs::write(checkout.join("live.md"), "uncommitted\n").expect("the live path's uncommitted change");
  fs::write(checkout.join("fresh.md"), "untracked\n").expect("the untracked file");
  let pull_requests = world.sandbox.root().join("open-pull-requests.tsv");
  fs::write(&pull_requests, "13\tcharliebot/task-open\tpr-only.md\n")
    .expect("the open pull requests");
  let mut env = world.env();
  env.insert("FAKE_GH_PRS".to_string(), pull_requests.display().to_string());

  let mut command = harness::command("bash", &env);
  command
    .arg(world.repo.join("dev/improve/inflight-files.sh"))
    .arg(format!("improve/{DIRECTION}/"));
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  // No task names this worktree, so its committed and dirty paths stay alongside the open pull request's file.
  // Each path prints with the branch that carries it. An unmerged commit's branch carries its file, and origin lacks
  // that branch, so the file is local-only with that commit. The dirty worktree's uncommitted live.md is local-only
  // too, with no commit, so live.md's two claims print as two lines. An open pull request's head branch carries its
  // file.
  // main deleted old.md, so its committed claim carries the absent field with the tip, and its uncommitted claim
  // carries the absent field with the local-only field and no tip. fresh.md is untracked work that main lacks, so
  // it carries both fields. pr-only.md is an open pull request's file, which its head branch carries, so it
  // carries the absent field alone.
  let renamed = branch_tip(&world, &world.repo, "charliebot/renamed");
  let mut listed: Vec<String> = run.stdout.lines().map(String::from).collect();
  listed.sort_unstable();
  let mut expected = [
    "fresh.md\tcharliebot/renamed\tabsent-on-origin-main,local-only".to_string(),
    absent_local_only_line("old.md", "charliebot/renamed", &renamed),
    "old.md\tcharliebot/renamed\tabsent-on-origin-main,local-only".to_string(),
    local_only_line("live.md", "charliebot/renamed", &renamed),
    "live.md\tcharliebot/renamed\tlocal-only".to_string(),
    "pr-only.md\tcharliebot/task-open\tabsent-on-origin-main".to_string(),
  ];
  expected.sort_unstable();
  assert_eq!(
    listed,
    expected,
    "the in-flight list drops a path from an unowned worktree:\n{}",
    run.describe()
  );
}

/// One task lifecycle state written to the profile home's task store, and the task's row in the live server's tree. The
/// owner lookup reads the tree for the open tasks, so the row carries the state the store gives the task.
fn write_task_state(world: &World, task_id: &str, open: bool) -> PathBuf {
  let session_dir = world.profile_home.join(format!("sessions/{task_id}"));
  fs::create_dir_all(session_dir.join("data")).expect("the task session directory");
  let metadata = serde_json::json!({"id": task_id});
  fs::write(session_dir.join("metadata.json"), format!("{metadata:#}\n"))
    .expect("the task metadata");
  let event = if open {
    serde_json::json!({"id": format!("{task_id}-state"), "type": "task_reopened"})
  } else {
    serde_json::json!({"id": format!("{task_id}-state"), "type": "task_closed", "outcome": "completed"})
  };
  let events = session_dir.join("data/chat_events.jsonl");
  fs::write(&events, format!("{event}\n")).expect("the task lifecycle event");
  publish_tree_row(world, task_id, open);
  events
}

/// Adds the task's row to the root page that the fake server answers `session tree` with (world.rs). The row lists no
/// children, so the owner lookup reads the task as a root that is open or closed.
fn publish_tree_row(world: &World, task_id: &str, open: bool) {
  let roots = world.live_tree.join("roots.json");
  let page: Value = serde_json::from_str(&fs::read_to_string(&roots).expect("the live roots"))
    .expect("the live roots JSON");
  let mut items = page["items"].as_array().expect("the live roots list").clone();
  items.retain(|item| item["id"] != task_id);
  items.push(serde_json::json!({
    "id": task_id,
    "task_state": if open { "open" } else { "closed" },
    "child_count": 0,
    "open_descendant_count": 0,
  }));
  let page = serde_json::json!({"items": items, "next_cursor": null});
  fs::write(&roots, format!("{page:#}\n")).expect("the live roots");
}

/// A run record that links one task to its worktree. Its end time does not set the task state.
fn write_run_record(world: &World, task_id: &str, run_id: &str, worktree: &Path) {
  let run_dir = world.profile_home.join(format!("sessions/{task_id}/data/runs/{run_id}"));
  fs::create_dir_all(&run_dir).expect("the run record directory");
  let record = serde_json::json!({
    "id": run_id,
    "worktree_path": worktree.display().to_string(),
    "started_at": "2026-11-10T01:00:00.000000Z",
    "ended_at": "2026-11-10T02:00:00.000000Z",
  });
  fs::write(run_dir.join("metadata.json"), format!("{record:#}\n")).expect("the run record");
}

/// A task record that links one worktree to its owning session, as the store's `threads/` records do.
/// The session's run records may be gone with the session they belong to.
fn write_task_record(world: &World, owner_id: &str, thread_id: &str, worktree: &Path) {
  let record_dir = world.profile_home.join(format!("sessions/{owner_id}/threads/{thread_id}"));
  fs::create_dir_all(&record_dir).expect("the task record directory");
  let record = serde_json::json!({
    "id": thread_id,
    "session_id": owner_id,
    "status": "completed",
    "worktree_path": worktree.display().to_string(),
  });
  fs::write(record_dir.join("metadata.json"), format!("{record:#}\n")).expect("the task record");
}

#[test]
#[ignore = "integration"]
fn a_branch_whose_commit_origin_does_not_carry_names_its_claim_local_only() {
  let world = World::new();
  // shared.md is on origin/main, and each branch changes it. origin carries the pushed branch at its commit and lacks
  // the other branch, so only the other's claim is work that no merge on origin can test.
  fs::write(world.repo.join("shared.md"), "main\n").expect("the shared file on main");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "add the shared file on main"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  let pushed = world.sandbox.root().join("pushed");
  let unpushed = world.sandbox.root().join("unpushed");
  for (checkout, name) in [(&pushed, "pushed"), (&unpushed, "unpushed")] {
    world.git(
      &world.repo,
      &[
        "worktree",
        "add",
        "-q",
        &checkout.display().to_string(),
        "-b",
        &format!("charliebot/{name}"),
      ],
    );
    fs::write(checkout.join("shared.md"), format!("{name} edit\n")).expect("the branch's edit");
    world.git(checkout, &["add", "-A"]);
    world.git(checkout, &["commit", "-q", "-m", &format!("synthetic {name} edit")]);
  }
  world.git(&pushed, &["push", "-q", "origin", "charliebot/pushed"]);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  let unpushed_tip = branch_tip(&world, &world.repo, "charliebot/unpushed");
  let unpushed = local_only_line("shared.md", "charliebot/unpushed", &unpushed_tip);
  for listed in ["shared.md\tcharliebot/pushed".to_string(), unpushed] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list misses {listed}:\n{}",
      run.describe()
    );
  }
}

/// A branch whose commit origin does not carry lists that commit as its fourth field, and writes the objects that
/// origin lacks of the commit to the pack beside the list. The pack leaves out the commit origin does carry.
#[test]
#[ignore = "integration"]
fn a_local_only_commit_is_listed_with_its_id_and_its_pack_leaves_out_what_origin_carries() {
  let world = World::new();
  // pushed.md is on origin/main, so the list names its claim with the commit rather than the absent field.
  fs::write(world.repo.join("pushed.md"), "main\n").expect("the file on main");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "add the pushed file on main"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  let checkout = world.sandbox.root().join("partial-checkout");
  world.git(
    &world.repo,
    &["worktree", "add", "-q", &checkout.display().to_string(), "-b", "charliebot/partial-pack"],
  );
  fs::write(checkout.join("pushed.md"), "pushed\n").expect("the pushed commit's file");
  world.git(&checkout, &["add", "-A"]);
  world.git(&checkout, &["commit", "-q", "-m", "synthetic pushed commit"]);
  let pushed = branch_tip(&world, &world.repo, "charliebot/partial-pack");
  world.git(&checkout, &["push", "-q", "origin", "charliebot/partial-pack"]);
  // The second commit edits the same file and stays unpushed, so the list names it and the pack carries only it.
  fs::write(checkout.join("pushed.md"), "pushed and local\n").expect("the unpushed commit's edit");
  world.git(&checkout, &["commit", "-q", "-am", "synthetic unpushed commit"]);
  let unpushed = branch_tip(&world, &world.repo, "charliebot/partial-pack");

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  let line = local_only_line("pushed.md", "charliebot/partial-pack", &unpushed);
  assert!(
    run.stdout.lines().any(|listed| listed == line),
    "the in-flight list misses {line}:\n{}",
    run.describe()
  );
  let local_only = world.sandbox.root().join("local-only");
  let pack = local_only.join(format!("{unpushed}.pack"));
  let index = world.git(&local_only, &["index-pack", &pack.display().to_string()]);
  assert!(!index.is_empty(), "the pack of the unpushed commit did not index");
  let idx = local_only.join(format!("{unpushed}.idx"));
  let objects = world.git(&local_only, &["verify-pack", "-v", &idx.display().to_string()]);
  assert!(
    objects.lines().any(|object| object.starts_with(&unpushed)),
    "the pack misses the unpushed commit:\n{objects}"
  );
  assert!(
    !objects.lines().any(|object| object.starts_with(&pushed)),
    "the pack carries the commit origin holds:\n{objects}"
  );
}

#[test]
#[ignore = "integration"]
fn a_stale_worktree_branch_is_not_local_only_when_origin_contains_its_commit() {
  let world = World::new();
  fs::write(world.repo.join("shared.md"), "main\n").expect("the shared file on main");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "add the shared file on main"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);

  let stale = world.sandbox.root().join("stale");
  world.git(
    &world.repo,
    &["worktree", "add", "-q", &stale.display().to_string(), "-b", "charliebot/stale"],
  );
  fs::write(stale.join("shared.md"), "claim edit\n").expect("the claim's edit");
  world.git(&stale, &["add", "-A"]);
  world.git(&stale, &["commit", "-q", "-m", "synthetic claim edit"]);
  world.git(&stale, &["push", "-q", "origin", "charliebot/stale"]);

  let advanced = world.sandbox.root().join("advanced");
  world.git(
    &world.repo,
    &[
      "worktree",
      "add",
      "-q",
      &advanced.display().to_string(),
      "-b",
      "charliebot/stale-advanced",
      "charliebot/stale",
    ],
  );
  fs::write(advanced.join("advanced.md"), "origin advanced\n").expect("the origin-only change");
  world.git(&advanced, &["add", "-A"]);
  world.git(&advanced, &["commit", "-q", "-m", "advance the claimant branch"]);
  world.git(&advanced, &["push", "-q", "origin", "HEAD:refs/heads/charliebot/stale"]);
  world.git(&advanced, &["push", "-q", "origin", "charliebot/stale-advanced"]);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.lines().any(|line| line == "shared.md\tcharliebot/stale"),
    "origin contains the stale worktree's commit, so the claim must be merge-testable:\n{}",
    run.describe()
  );
}

/// One landed branch with dirty, staged and untracked paths, as a task worktree can hold after its commits land.
fn landed_worktree_with_uncommitted_state(world: &World, name: &str) -> PathBuf {
  let checkout = fixture_checkout(world, name);
  world.git(
    &world.repo,
    &[
      "worktree",
      "add",
      "-q",
      &checkout.display().to_string(),
      "-b",
      &format!("charliebot/{name}"),
    ],
  );
  fs::write(checkout.join("topic.md"), "topic\n").expect("the topic's file");
  world.git(&checkout, &["add", "-A"]);
  world.git(&checkout, &["commit", "-q", "-m", &format!("synthetic {name} topic")]);
  fs::write(world.repo.join("topic.md"), "topic\n").expect("the squash commit's content");
  world.git(&world.repo, &["add", "-A"]);
  world
    .git(&world.repo, &["commit", "-q", "-m", &format!("synthetic {name} topic, retitled (#9)")]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  fs::write(checkout.join("topic.md"), "uncommitted\n").expect("the uncommitted change");
  fs::write(checkout.join("staged.md"), "staged\n").expect("the staged change");
  world.git(&checkout, &["add", "staged.md"]);
  fs::write(checkout.join("untracked.md"), "untracked\n").expect("the untracked file");
  checkout
}

/// The checkout of a fixture branch named `name`. The prefix makes the directory name the server gives a task's
/// worktree, so a `task-<seconds>-<tag>` name is a worktree that a run record with a `<tag>` run id can name.
fn fixture_checkout(world: &World, name: &str) -> PathBuf {
  world.sandbox.root().join(format!("charliebot-{name}"))
}

/// One unlanded branch with one committed path, committed at `when`, and nothing uncommitted.
fn committed_worktree_at(world: &World, name: &str, when: SystemTime) -> PathBuf {
  let checkout = fixture_checkout(world, name);
  world.git(
    &world.repo,
    &[
      "worktree",
      "add",
      "-q",
      &checkout.display().to_string(),
      "-b",
      &format!("charliebot/{name}"),
    ],
  );
  fs::write(checkout.join("topic.md"), "topic\n").expect("the topic's file");
  world.git(&checkout, &["add", "-A"]);
  world.git_dated(
    &checkout,
    &["commit", "-q", "-m", &format!("synthetic {name} topic")],
    &git_date(when),
  );
  checkout
}

/// One unlanded branch with both a committed path and a dirty path.
fn unlanded_worktree_with_uncommitted_state(world: &World, name: &str) -> PathBuf {
  let checkout = committed_worktree_at(world, name, days_ago(0));
  fs::write(checkout.join("dirty.md"), "uncommitted\n").expect("the uncommitted change");
  checkout
}

/// A git date for `when`, in the form `GIT_AUTHOR_DATE` takes.
fn git_date(when: SystemTime) -> String {
  let seconds =
    when.duration_since(std::time::UNIX_EPOCH).expect("a time after the epoch").as_secs();
  format!("@{seconds} +0000")
}

/// The in-flight list's run out of its checkout, as the launcher does.
fn run_inflight_list_with_env(world: &World, env: &Env) -> Run {
  let mut command = harness::command("bash", env);
  command
    .arg(world.repo.join("dev/improve/inflight-files.sh"))
    .arg(format!("improve/{DIRECTION}/"));
  harness::run(&mut command)
}

fn run_inflight_list(world: &World) -> Run {
  run_inflight_list_with_env(world, &world.env())
}

#[test]
#[ignore = "integration"]
fn an_open_task_keeps_an_unlanded_worktrees_paths_claimed_after_its_run_ends() {
  let world = World::new();
  let name = "task-1796000100-3a5f7e01";
  let branch = format!("charliebot/{name}");
  let checkout = unlanded_worktree_with_uncommitted_state(&world, name);
  write_task_state(&world, "task-open", true);
  write_run_record(&world, "task-open", "3a5f7e01-open-ended", &checkout);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, &branch);
  for listed in [
    absent_local_only_line("topic.md", &branch, &tip),
    format!("dirty.md\t{branch}\tabsent-on-origin-main,local-only"),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list drops the open task's path {listed} after its run ended:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn an_open_task_with_an_old_commit_keeps_its_committed_path_claimed() {
  let world = World::new();
  let name = "task-1796000100-a4c5e578";
  let branch = format!("charliebot/{name}");
  let checkout = committed_worktree_at(&world, name, days_ago(30));
  write_task_state(&world, "task-open-old", true);
  write_run_record(&world, "task-open-old", "a4c5e578-old-commit", &checkout);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, &branch);
  assert!(
    run.stdout.lines().any(|line| line == absent_local_only_line("topic.md", &branch, &tip)),
    "the in-flight list drops the open task's committed path although its commit is 30 days old:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_closed_task_without_other_claimants_drops_an_unlanded_worktrees_paths() {
  let world = World::new();
  let checkout = unlanded_worktree_with_uncommitted_state(&world, "task-1796000100-5c7f9023");
  write_task_state(&world, "task-closed", false);
  write_run_record(&world, "task-closed", "5c7f9023-closed", &checkout);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  for listed in ["topic.md", "dirty.md"] {
    assert!(
      !lists_path(&run.stdout, listed),
      "the in-flight list keeps the closed task's path {listed}:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_closed_task_drops_a_landed_worktrees_paths() {
  let world = World::new();
  let checkout = landed_worktree_with_uncommitted_state(&world, "task-1796000100-6d80a134");
  write_task_state(&world, "task-closed-landed", false);
  write_run_record(&world, "task-closed-landed", "6d80a134-closed-landed", &checkout);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  for listed in ["topic.md", "staged.md", "untracked.md"] {
    assert!(
      !lists_path(&run.stdout, listed),
      "the in-flight list keeps the closed landed task's path {listed}:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn an_open_pull_request_keeps_a_closed_tasks_worktree_paths_claimed() {
  let world = World::new();
  let name = "task-1796000100-7e91b245";
  let branch = format!("charliebot/{name}");
  let checkout = unlanded_worktree_with_uncommitted_state(&world, name);
  write_task_state(&world, "task-closed-pr", false);
  write_run_record(&world, "task-closed-pr", "7e91b245-closed-pr", &checkout);
  let pull_requests = world.sandbox.root().join("open-pull-requests.tsv");
  fs::write(&pull_requests, format!("17\t{branch}\tpr-only.md\n")).expect("the open pull request");
  let mut env = world.env();
  env.insert("FAKE_GH_PRS".to_string(), pull_requests.display().to_string());

  let run = run_inflight_list_with_env(&world, &env);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, &branch);
  for listed in [
    absent_local_only_line("topic.md", &branch, &tip),
    format!("dirty.md\t{branch}\tabsent-on-origin-main,local-only"),
    format!("pr-only.md\t{branch}\tabsent-on-origin-main"),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the open pull request does not keep its worktree path {listed}:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_worktree_without_a_task_name_keeps_its_uncommitted_paths_and_drops_its_landed_commit() {
  let world = World::new();
  landed_worktree_with_uncommitted_state(&world, "no-task");

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  // The topic commit is patch-equivalent on main, so its committed path names nothing. The same path's
  // uncommitted change, the staged path and the untracked path print with the branch that carries them. main has
  // topic.md, so its uncommitted change carries the local-only field. The staged and untracked paths are
  // uncommitted work that main lacks, so they carry both fields.
  for listed in [
    "topic.md\tcharliebot/no-task\tlocal-only",
    "staged.md\tcharliebot/no-task\tabsent-on-origin-main,local-only",
    "untracked.md\tcharliebot/no-task\tabsent-on-origin-main,local-only",
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list drops the unowned worktree path {listed}:\n{}",
      run.describe()
    );
  }
  assert!(
    !run.stdout.lines().any(|line| line == "topic.md"),
    "the in-flight list prints the landed committed path bare:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_process_in_a_closed_tasks_worktree_keeps_its_paths_claimed() {
  let world = World::new();
  let name = "task-1796000100-8fa2c356";
  let branch = format!("charliebot/{name}");
  let checkout = unlanded_worktree_with_uncommitted_state(&world, name);
  write_task_state(&world, "task-with-process", false);
  write_run_record(&world, "task-with-process", "8fa2c356-with-process", &checkout);
  let mut process = Command::new("bash")
    .arg("-c")
    .arg("exec sleep 30")
    .current_dir(&checkout)
    .spawn()
    .expect("the worktree process");
  let cwd = format!("/proc/{}/cwd", process.id());
  assert!(
    wait_until(Duration::from_secs(5), || {
      fs::read_link(&cwd).is_ok_and(|target| target == checkout)
    }),
    "the worktree process did not enter the worktree"
  );

  let run = run_inflight_list(&world);

  process.kill().expect("stop the worktree process");
  process.wait().expect("reap the worktree process");
  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, &branch);
  for listed in [
    absent_local_only_line("topic.md", &branch, &tip),
    format!("dirty.md\t{branch}\tabsent-on-origin-main,local-only"),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list drops the process-held worktree path {listed}:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn an_unreadable_task_state_stops_the_list_with_an_error() {
  use std::os::unix::fs::PermissionsExt;
  let world = World::new();
  let checkout = unlanded_worktree_with_uncommitted_state(&world, "task-1796000100-9ab3d467");
  // An open task is the one whose run record the owner lookup reads, so the unreadable state is the one it refuses.
  let events = write_task_state(&world, "task-unreadable", true);
  write_run_record(&world, "task-unreadable", "9ab3d467-unreadable", &checkout);
  fs::set_permissions(&events, Permissions::from_mode(0o000)).expect("the unreadable task state");
  assert!(File::open(&events).is_err(), "the test needs task state this user cannot read");

  let run = run_inflight_list(&world);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("cannot read the task-state condition")
      && run.stderr.contains(&events.display().to_string()),
    "the in-flight list does not name the unreadable task state:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_thread_record_does_not_resolve_its_worktree() {
  let world = World::new();
  let checkout = unlanded_worktree_with_uncommitted_state(&world, "thread-record");
  write_task_state(&world, "record-owner", false);
  write_task_record(&world, "record-owner", "thread-closed", &checkout);

  let run = run_inflight_list(&world);

  // The thread records are not read. The closed record names no owner, so the worktree claims by its window.
  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, "charliebot/thread-record");
  for listed in [
    absent_local_only_line("topic.md", "charliebot/thread-record", &tip),
    "dirty.md\tcharliebot/thread-record\tabsent-on-origin-main,local-only".to_string(),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list drops the path {listed} of a worktree that a thread record names:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_launch_record_naming_the_worktree_claims_nothing() {
  let world = World::new();
  let checkout = unlanded_worktree_with_uncommitted_state(&world, "launch-record");
  write_task_state(&world, "record-owner-launch", false);
  // A trigger launch record beside the task records names the worktree as its worktree_path. The store
  // writes no such field there, and only the run and task records own a worktree. The record therefore
  // names no owner, and the worktree stays unrecorded.
  let launch_dir =
    world.profile_home.join("sessions/record-owner-launch/launches/20261113T000000-abcdef");
  fs::create_dir_all(&launch_dir).expect("the launch record directory");
  let record = serde_json::json!({
    "launch_id": "20261113T000000-abcdef",
    "cmd": "cargo test",
    "worktree_path": checkout.display().to_string(),
  });
  fs::write(launch_dir.join("metadata.json"), format!("{record:#}\n")).expect("the launch record");

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, "charliebot/launch-record");
  for listed in [
    absent_local_only_line("topic.md", "charliebot/launch-record", &tip),
    "dirty.md\tcharliebot/launch-record\tabsent-on-origin-main,local-only".to_string(),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list dropped the launch-record worktree path {listed}:\n{}",
      run.describe()
    );
  }
}

/// A worktree on a branch at origin/main's tip, with one tracked edit and one untracked file and no commit of its own.
fn worktree_at_main_with_uncommitted_edits(world: &World, name: &str) -> PathBuf {
  fs::write(world.repo.join("tracked.md"), "base\n").expect("the tracked file");
  world.git(&world.repo, &["add", "-A"]);
  world.git(&world.repo, &["commit", "-q", "-m", "add the tracked fixture file"]);
  world.git(&world.repo, &["push", "-q", "origin", "main"]);
  let checkout = fixture_checkout(world, name);
  world.git(
    &world.repo,
    &[
      "worktree",
      "add",
      "-q",
      &checkout.display().to_string(),
      "-b",
      &format!("charliebot/{name}"),
    ],
  );
  fs::write(checkout.join("tracked.md"), "edited\n").expect("the uncommitted edit");
  fs::write(checkout.join("untracked.md"), "untracked\n").expect("the untracked file");
  checkout
}

#[test]
#[ignore = "integration"]
fn enable_live_sample_key_forward_failure_fails_closed_without_starting_round() {
  let world = World::new();
  let sample_key = "synthetic-live-sample-fail-token";
  let local_key = world.sandbox.root().join("local-sample-fail/access-key");
  let remote_key = world.sandbox.root().join("remote-sample-fail/access-key");
  let key_fixture = world.sandbox.root().join("sample-fail-key.fixture");
  fs::write(&key_fixture, format!("{sample_key}\n")).expect("key fixture");
  let mut env = world.env();
  env.insert("ENABLE_LIVE_SAMPLE".to_string(), "1".to_string());
  env.insert("LIVE_SAMPLE_KEY_FILE".to_string(), local_key.display().to_string());
  env.insert("FAKE_LIVE_SAMPLE_KEY_FILE".to_string(), key_fixture.display().to_string());
  env.insert("FAKE_LIVE_SAMPLE_LOCAL_KEY".to_string(), local_key.display().to_string());
  env.insert("FAKE_LIVE_SAMPLE_REMOTE_KEY".to_string(), remote_key.display().to_string());
  env.insert("SSH_FAIL_LIVE_SAMPLE_KEY".to_string(), "1".to_string());

  let run = world.run(&env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("cannot forward access key"),
    "stderr must state key-forward failure reason:\n{}",
    run.describe()
  );
  assert!(!local_key.exists(), "local access-key copy stayed behind after forward failure");
  assert!(!remote_key.exists(), "remote access-key exists after forward failure");
  assert!(world.cli_runs().is_empty(), "round started despite key forward failure");
  assert!(!run.stdout.contains(sample_key), "launch stdout leaked live sample key");
  assert!(!run.stderr.contains(sample_key), "launch stderr leaked live sample key");
}

/// The instant `days` days before now, for a change time that the in-flight list reads as old or recent.
fn days_ago(days: u64) -> SystemTime {
  SystemTime::now() - Duration::from_secs(days * 86_400)
}

/// Set a path's modification time, which the in-flight list reads as the path's change time.
fn set_change_time(path: &Path, when: SystemTime) {
  File::options()
    .write(true)
    .open(path)
    .expect("the path to age")
    .set_modified(when)
    .expect("the aged change time");
}

/// `when` in the UTC form that the in-flight list's notice prints, formatted by the same `date`.
fn utc_timestamp(when: SystemTime) -> String {
  let seconds =
    when.duration_since(std::time::UNIX_EPOCH).expect("a time after the epoch").as_secs();
  let output = Command::new("date")
    .args(["-u", "-d", &format!("@{seconds}"), "+%Y-%m-%dT%H:%M:%SZ"])
    .output()
    .expect("date");
  String::from_utf8(output.stdout).expect("the date output").trim().to_string()
}

#[test]
#[ignore = "integration"]
fn a_no_record_worktree_with_only_old_edits_and_no_commit_ahead_names_no_path_and_a_notice() {
  let world = World::new();
  let checkout = worktree_at_main_with_uncommitted_edits(&world, "old-edits");
  let when = days_ago(8);
  set_change_time(&checkout.join("tracked.md"), when);
  set_change_time(&checkout.join("untracked.md"), when);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  for listed in ["tracked.md", "untracked.md"] {
    assert!(
      !lists_path(&run.stdout, listed),
      "the in-flight list claims {listed} of a worktree whose changes are all 8 days old:\n{}",
      run.describe()
    );
  }
  assert!(
    run.stderr.contains(&checkout.display().to_string())
      && run.stderr.contains("charliebot/old-edits")
      && run.stderr.contains(&utc_timestamp(when)),
    "the in-flight list does not name the dropped worktree with its newest change time:\n{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_no_record_worktree_with_one_edit_from_the_last_day_claims_all_its_paths() {
  let world = World::new();
  let checkout = worktree_at_main_with_uncommitted_edits(&world, "recent-edit");
  set_change_time(&checkout.join("tracked.md"), days_ago(8));
  set_change_time(&checkout.join("untracked.md"), days_ago(1));

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  for listed in [
    "tracked.md\tcharliebot/recent-edit\tlocal-only",
    "untracked.md\tcharliebot/recent-edit\tabsent-on-origin-main,local-only",
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list drops {listed} although one of the worktree's changes is a day old:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_no_record_worktree_with_a_commit_ahead_claims_its_paths_whatever_their_age() {
  let world = World::new();
  let checkout = unlanded_worktree_with_uncommitted_state(&world, "ahead-old-edits");
  set_change_time(&checkout.join("dirty.md"), days_ago(8));

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tip = branch_tip(&world, &world.repo, "charliebot/ahead-old-edits");
  for listed in [
    absent_local_only_line("topic.md", "charliebot/ahead-old-edits", &tip),
    "dirty.md\tcharliebot/ahead-old-edits\tabsent-on-origin-main,local-only".to_string(),
  ] {
    assert!(
      run.stdout.lines().any(|line| line == listed),
      "the in-flight list drops {listed} from a worktree with an unmerged commit:\n{}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn an_unresolved_worktree_with_an_old_commit_ahead_claims_nothing() {
  let world = World::new();
  let when = days_ago(30);
  let checkout = committed_worktree_at(&world, "old-commit", when);

  let run = run_inflight_list(&world);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    !lists_path(&run.stdout, "topic.md"),
    "the in-flight list claims the committed path of a worktree whose commit is 30 days old:\n{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(&checkout.display().to_string())
      && run.stderr.contains("charliebot/old-commit")
      && run.stderr.contains(&utc_timestamp(when)),
    "the in-flight list does not name the dropped worktree with its newest time:\n{}",
    run.describe()
  );
}

/// The path that a fake member CLI records when the round or a probe runs the member's copy of `kind` at `version`.
fn member_path(world: &World, kind: &str, version: &str) -> String {
  world
    .remote_home
    .join(format!("improve/runner/members/{kind}-{version}/bin/{kind}"))
    .display()
    .to_string()
}

#[test]
#[ignore = "integration"]
fn a_codex_package_that_differs_from_its_published_digest_exits_7_and_installs_nothing() {
  let world = World::new();
  world.publish_member_cli("codex", "9.9.9", "codex-cli 9.9.9");
  // The package changes after the release listing names its digest, so the install must refuse what it fetched.
  let package = world.vendor_root.join(format!(
    "github.com/openai/codex/releases/download/rust-v9.9.9/codex-package-{}-unknown-linux-musl.tar.gz",
    std::env::consts::ARCH
  ));
  let mut bytes = fs::read(&package).expect("the fake package");
  bytes.push(b'x');
  fs::write(&package, bytes).expect("the altered package");
  let run = harness::run(&mut world.member_cli_command("codex", "9.9.9"));
  assert_eq!(run.code, 7, "{}", run.describe());
  assert!(stderr(&run).contains("the vendor publishes"), "{}", run.describe());
  assert!(stderr(&run).contains("improve host version none"), "{}", run.describe());
  let members = world.remote_home.join("improve/runner/members");
  assert!(!members.join("codex-9.9.9").exists(), "a package that failed its digest was installed");
  let stages: Vec<String> = fs::read_dir(&members)
    .map(|entries| {
      entries
        .map(|entry| entry.expect("a member entry").file_name().to_string_lossy().into_owned())
        .collect()
    })
    .unwrap_or_default();
  assert!(
    stages.iter().all(|name| !name.starts_with(".stage-")),
    "a failed install left a stage: {stages:?}"
  );
}

#[test]
#[ignore = "integration"]
fn a_member_cli_the_vendor_does_not_publish_exits_7_and_starts_no_round() {
  let world = World::new();
  world.write_codex_login(world::now_seconds() + 200 * 3600);
  let mut env = world.host_login_env();
  env.insert("FAKE_LOCAL_CODEX_LINE".to_string(), "codex-cli 9.9.8".to_string());
  let run = harness::run(&mut world.launcher_command_for(&env, &world.codex_arguments()));
  assert_refused_before_start(&world, &run, "9.9.8");
  assert!(stderr(&run).contains("improve host version none"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_member_cli_that_reports_another_version_exits_7_and_names_both() {
  let world = World::new();
  world.publish_member_cli("codex", "9.9.9", "codex-cli 9.9.8");
  world.write_codex_login(world::now_seconds() + 200 * 3600);
  let mut env = world.host_login_env();
  env.insert("FAKE_LOCAL_CODEX_LINE".to_string(), "codex-cli 9.9.9".to_string());
  let run = harness::run(&mut world.launcher_command_for(&env, &world.codex_arguments()));
  assert_refused_before_start(&world, &run, "9.9.9");
  assert!(stderr(&run).contains("improve host version codex-cli 9.9.8"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_unparseable_local_cli_version_exits_7_before_any_input_is_sent() {
  let world = World::new();
  world.write_codex_login(world::now_seconds() + 200 * 3600);
  let mut env = world.host_login_env();
  env.insert("FAKE_LOCAL_CODEX_LINE".to_string(), "codex-cli banana".to_string());
  let run = harness::run(&mut world.launcher_command_for(&env, &world.codex_arguments()));
  assert_refused_before_input(&world, &run, "codex-cli banana");
}

#[test]
#[ignore = "integration"]
fn concurrent_installs_of_one_member_cli_version_fetch_once_and_both_succeed() {
  let world = World::new();
  world.publish_member_cli("codex", "9.9.9", "codex-cli 9.9.9");
  let mut first = world.member_cli_command("codex", "9.9.9");
  first.env("FAKE_CURL_SLEEP", "1");
  let mut second = world.member_cli_command("codex", "9.9.9");
  second.env("FAKE_CURL_SLEEP", "1");
  let first =
    first.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("the first install starts");
  let second = second
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("the second install starts");
  let first = first.wait_with_output().expect("the first install ends");
  let second = second.wait_with_output().expect("the second install ends");
  assert!(first.status.success(), "the first install: {}", String::from_utf8_lossy(&first.stderr));
  assert!(
    second.status.success(),
    "the second install: {}",
    String::from_utf8_lossy(&second.stderr)
  );
  assert_eq!(
    world.curl_calls().len(),
    2,
    "two installs of one version fetched {:?}",
    world.curl_calls()
  );
  assert!(
    Path::new(&member_path(&world, "codex", "9.9.9")).is_file(),
    "the installed CLI is missing"
  );
}

#[test]
#[ignore = "integration"]
fn the_member_cache_keeps_the_live_and_last_used_versions_and_prunes_the_rest() {
  let world = World::new();
  let members = world.remote_home.join("improve/runner/members");
  for name in ["codex-0.100.0", "codex-0.101.0", "codex-0.102.0", ".stage-codex-0.90.0.abcdef"] {
    fs::create_dir_all(members.join(name).join("bin")).expect("a member directory");
  }
  std::os::unix::fs::symlink("codex-0.102.0", members.join(".current-codex"))
    .expect("the current pointer");
  let stop = world.sandbox.root().join("stop-live-round");
  let mut live =
    world.spawn_live_runner(&stop, &["launch", DIRECTION, "0123456789abcdef", "codex", "0.101.0"]);
  let run = harness::run(&mut world.member_cli_command("codex", world::LOCAL_CODEX_VERSION));
  fs::write(&stop, "").expect("the stop file");
  live.wait().expect("the live runner stand-in ends");
  assert_eq!(run.code, 0, "{}", run.describe());
  // The live round's version and the installed current version stay; the other two versions and the stage go.
  let mut kept: Vec<String> = fs::read_dir(&members)
    .expect("the member directory")
    .map(|entry| entry.expect("a member entry").file_name().to_string_lossy().into_owned())
    .filter(|name| !name.starts_with('.'))
    .collect();
  kept.sort();
  assert_eq!(kept, ["codex-0.101.0", "codex-0.167.0"], "{}", run.describe());
  assert!(!members.join(".stage-codex-0.90.0.abcdef").exists(), "a stage directory stayed");
}

// The production scan (dev/improve/rust-production-scan.mjs), which the rounds scan Rust production code with.

/// Writes each `(relative path, text)` fixture under the sandbox root, and tracks the tree in a git repository: the
/// scan reads only the `.rs` files that git tracks.
fn write_fixtures(sandbox: &Sandbox, files: &[(&str, &str)]) {
  for (relative, text) in files {
    let path = sandbox.root().join(relative);
    fs::create_dir_all(path.parent().expect("a fixture path has a parent"))
      .expect("the fixture directory");
    fs::write(&path, text).expect("the fixture file");
  }
  for args in [["init", "-q"], ["add", "--all"]] {
    let mut command = harness::command("git", &sandbox.env());
    command.current_dir(sandbox.root()).args(args);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "git {args:?}: {}", run.describe());
  }
}

/// Runs the production scan on `arguments`, from the fixture root.
fn production_scan(sandbox: &Sandbox, arguments: &[&str]) -> Run {
  let mut command = harness::command("node", &sandbox.env());
  command
    .current_dir(sandbox.root())
    .arg(harness::repo_root().join("dev/improve/rust-production-scan.mjs"))
    .args(arguments);
  harness::run(&mut command)
}

/// The line numbers that the scan printed for `file`, in order.
fn scanned_lines(stdout: &str, file: &str) -> Vec<usize> {
  stdout
    .lines()
    .filter_map(|line| line.strip_prefix(file)?.strip_prefix(':')?.split(':').next()?.parse().ok())
    .collect()
}

const PRODUCTION_AFTER_TEST_ELEMENTS: &str = "\
pub fn before() -> u8 {
  1
}

#[cfg(test)]
mod tests {
  use super::*;

  mod nested {
    fn deep() {
      let _ = \"}\";
    }
  }

  #[test]
  fn reads_home() {
    let _ = std::env::var(\"HOME\");
  }
}

#[tokio::test(flavor = \"multi_thread\")]
async fn outside_a_module() {
  let _ = std::env::var(\"HOME\");
}

pub struct Counter {
  #[cfg(test)]
  builds: HashMap<String, u8>,
  kept: u8,
}

pub fn choose(value: u8) -> u8 {
  #[cfg(test)]
  let _ = std::env::var(\"HOME\");
  match value {
    #[cfg(test)]
    0 => 9,
    _ => value,
  }
}

pub fn after() -> u8 {
  2
}
";

#[test]
#[ignore = "integration"]
fn production_scan_keeps_production_code_after_test_elements_and_names_its_revision() {
  let sandbox = Sandbox::new();
  write_fixtures(&sandbox, &[("src/lib.rs", PRODUCTION_AFTER_TEST_ELEMENTS)]);
  let run = production_scan(&sandbox, &["src/lib.rs"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    scanned_lines(&run.stdout, "src/lib.rs"),
    vec![1, 2, 3, 26, 29, 30, 32, 35, 38, 39, 40, 42, 43, 44],
    "{}",
    run.describe()
  );
  // The summary line names the tool's revision: twelve hex digits, then a colon.
  let revision = run.stderr.strip_prefix("rust-production-scan ").and_then(|rest| rest.get(..12));
  assert!(
    revision.is_some_and(|hex| hex.chars().all(|c| c.is_ascii_hexdigit())),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn production_scan_keeps_macro_tokens_and_hidden_rust_files() {
  const MACROS: &str = "\
macro_rules! emit_test_module {
  () => {
    #[cfg(test)]
    mod generated;
  };
}
pub fn production() {}
pub fn calls_macro() {
  token_tree! {
    #[cfg(test)]
    mod not_a_module;
  }
}
#[cfg(test)]
test_item!();
pub fn after() {}
";
  let sandbox = Sandbox::new();
  write_fixtures(
    &sandbox,
    &[("src/lib.rs", MACROS), (".private/private.rs", "pub fn hidden() {}\n")],
  );
  let run = production_scan(&sandbox, &["."]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    scanned_lines(&run.stdout, "src/lib.rs"),
    (1..=13).chain([16]).collect::<Vec<_>>(),
    "{}",
    run.describe()
  );
  assert_eq!(scanned_lines(&run.stdout, ".private/private.rs"), vec![1], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn production_scan_ignores_braces_inside_literals_and_comments_of_a_test_module() {
  const LITERALS: &str = r##"pub fn before() {}
#[cfg(test)]
mod literals {
  const A: &str = "}";
  const B: &str = r#"{ "}" }"#;
  const C: char = '}';
  const D: char = '\u{7B}';
  const E: u8 = b'{';
  // } an unbalanced brace in a comment
  /* outer /* nested } */ still { */
  fn lifetimes<'a>(x: &'a str) -> &'a str {
    x
  }
}
pub fn after() {}
"##;
  let sandbox = Sandbox::new();
  write_fixtures(&sandbox, &[("src/lib.rs", LITERALS)]);
  let run = production_scan(&sandbox, &["src/lib.rs"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(scanned_lines(&run.stdout, "src/lib.rs"), vec![1, 15], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn production_scan_leaves_out_external_test_modules_and_tests_directories() {
  let sandbox = Sandbox::new();
  write_fixtures(
    &sandbox,
    &[
      (
        "src/lib.rs",
        "#[cfg(test)]\nmod helpers;\n#[cfg(test)]\n#[path = \"elsewhere/by_path.rs\"]\nmod by_path;\nmod real;\n",
      ),
      ("src/helpers.rs", "pub fn helper() -> u8 {\n  1\n}\n\nmod deeper;\n"),
      ("src/helpers/deeper.rs", "pub fn deep() {}\n"),
      ("src/elsewhere/by_path.rs", "pub fn by_path() {}\n"),
      ("src/real.rs", "pub fn real() -> u8 {\n  3\n}\n"),
      ("tests/integration.rs", "pub fn it_works() {}\n"),
    ],
  );
  let run = production_scan(&sandbox, &["."]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(scanned_lines(&run.stdout, "src/lib.rs"), vec![6], "{}", run.describe());
  assert_eq!(scanned_lines(&run.stdout, "src/real.rs"), vec![1, 2, 3], "{}", run.describe());
  assert!(
    !run.stdout.contains("helper")
      && !run.stdout.contains("deep")
      && !run.stdout.contains("by_path")
  );

  // A scan with no production file fails: an empty result would read as "no finding".
  let tests_only = production_scan(&sandbox, &["tests/integration.rs"]);
  assert_eq!(tests_only.code, 1, "{}", tests_only.describe());
  assert!(tests_only.stdout.is_empty(), "{}", tests_only.describe());
}

#[test]
#[ignore = "integration"]
fn production_scan_fails_with_the_file_and_line_of_input_it_cannot_parse() {
  let cases: [(&str, &str, usize); 5] = [
    ("an unclosed brace", "pub fn f() {\n  1\n", 1),
    ("an unterminated string", "pub fn f() {}\nconst S: &str = \"abc;\n", 2),
    ("a closer that does not match", "pub fn f() {\n  (\n}\n", 3),
    ("a test attribute at the end of the file", "pub fn f() {}\n#[cfg(test)]\n", 2),
    ("a test module declaration with no file", "#[cfg(test)]\nmod missing;\n", 2),
  ];
  for (case, text, line) in cases {
    let sandbox = Sandbox::new();
    write_fixtures(&sandbox, &[("src/bad.rs", text)]);
    let run = production_scan(&sandbox, &["src/bad.rs"]);
    assert_eq!(run.code, 1, "{case}: {}", run.describe());
    assert!(run.stdout.is_empty(), "{case} printed production lines: {}", run.describe());
    assert!(
      run.stderr.contains(&format!("src/bad.rs:{line}:")),
      "{case} did not name its line: {}",
      run.describe()
    );
  }
}

#[test]
fn usage_read_check_config_passes_the_server_backend_check() {
  let script = fs::read_to_string(harness::repo_root().join("dev/improve/usage-read-check.sh"))
    .expect("read the usage check");
  let (_, body) = script.split_once("<<CONFIG\n").expect("config heredoc");
  let (yaml, _) = body.split_once("\nCONFIG\n").expect("end of config");
  let sandbox = Sandbox::new();
  let home = sandbox.dir("home");
  fs::write(home.join("config.yaml"), yaml.replace("$PORT", "18791")).unwrap();

  let registry = charliebot_wiring::hooks().unwrap();
  let cfg = registry.load_config(&home).unwrap();
  let (_, check) = registry.startup_checks().find(|(name, _)| *name == "backend_ids").unwrap();
  check(&registry, &cfg).unwrap();
}
