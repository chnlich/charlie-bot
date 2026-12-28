//! The switch's five ready actions (scripts/switch/ready-actions.sh), run for real against the stand-in release
//! server. Each test holds the switch to the user's decision: a release goes live only when all five pass, and an
//! action that fails twice switches back. The probe turn and the delegation check are stubs here, so a failure is the
//! action's; the probe and delegation tests live beside this file.

use std::fs;
use std::net::TcpListener;

use charliebot_shell_harness::{self as harness, Run};
use serde_json::{Value, json};

use super::drain_line;
use super::world::{ACCESS_KEY, World, repo_switch, step_target_sha, write_behavior};

/// The node stub that passes both page actions: the usage capture and the chat page.
pub(super) const NODE_PASSES: &str = r#"#!/usr/bin/env bash
case "$*" in
  *live-shot.mjs*) echo "live-shot: /token-usage at 1920x955: the input profile passed" ;;
  *chat-check.mjs*) echo "chat-check: the page shows the web reply: HELLO" ;;
esac
exit 0
"#;

/// The node stub that fails the usage capture. The common-page check opens /token-usage too, so only the call whose
/// output is the action's own `token-usage.png` fails; the page check's `token-usage-<size>.png` captures pass.
const NODE_FAILS_USAGE: &str = r#"#!/usr/bin/env bash
case "$*" in
  *live-shot.mjs*)
    case "${6:-}" in
      */token-usage.png)
        echo "live-shot: /token-usage at 1920x955: the page raised an uncaught script error: boom" >&2
        exit 1
        ;;
      *) echo "live-shot: capture passed" ;;
    esac
    ;;
  *chat-check.mjs*) echo "chat-check: the page shows the web reply: HELLO" ;;
esac
exit 0
"#;

/// The node stub that fails the chat page.
const NODE_FAILS_CHAT: &str = r#"#!/usr/bin/env bash
case "$*" in
  *live-shot.mjs*) echo "live-shot: /token-usage at 1920x955: the input profile passed" ;;
  *chat-check.mjs*)
    echo "chat-check: the page showed no web reply holding HELLO within 20000 ms" >&2
    exit 1
    ;;
esac
exit 0
"#;

/// The action bounds a test runs under: short enough to keep a failing action's retry inside the test's time.
pub(super) const BOUNDS: [(&str, &str); 6] = [
  ("CHARLIEBOT_SWITCH_VOICE_WAIT_S", "10"),
  ("CHARLIEBOT_SWITCH_USAGE_WAIT_S", "10"),
  ("CHARLIEBOT_SWITCH_CHAT_WAIT_S", "10"),
  ("CHARLIEBOT_SWITCH_CRON_WAIT_S", "3"),
  ("CHARLIEBOT_SWITCH_WAKE_WAIT_S", "3"),
  ("CHARLIEBOT_SWITCH_ACTIONS_CLEANUP_WAIT_S", "3"),
];

/// The real actions file, which the switch runs instead of the world's stand-in.
pub(super) fn real_actions() -> String {
  harness::repo_root().join("scripts/switch/ready-actions.sh").display().to_string()
}

/// A `date` stub that answers `date +%s` with the fixed epoch FAKE_EPOCH names and runs the real date for every
/// other call, so the cron check's wall time is deterministic.
const DATE_STUB: &str = r#"#!/usr/bin/env bash
if [ "${1:-}" = "+%s" ]; then
  printf '%s\n' "${FAKE_EPOCH:?FAKE_EPOCH is unset}"
else
  exec /usr/bin/date "$@"
fi
"#;

/// `ready-actions.sh --only cron` against the stand-in server, with `date +%s` answered by `epoch` and `timezone`
/// written into the home's config.yaml. The created task's fields are in the server directory's cron_tasks.log.
fn cron_only(world: &World, timezone: &str, epoch: &str) -> Run {
  world.sandbox.stub("date", DATE_STUB);
  let config = fs::read_to_string(world.home.join("config.yaml")).expect("the config");
  fs::write(world.home.join("config.yaml"), format!("{config}timezone: {timezone}\n"))
    .expect("the config with a timezone");
  let _server = world.start_fake_server(&[]);
  let key_dir = world.root().join("cron-key");
  fs::create_dir_all(&key_dir).expect("the key directory");
  fs::write(key_dir.join("access-key"), format!("{ACCESS_KEY}\n")).expect("the key file");
  let work = world.root().join("cron-work");
  fs::create_dir_all(&work).expect("the work directory");
  let mut env = world.env.clone();
  env.insert("TZ".to_string(), "America/Los_Angeles".to_string());
  env.insert("FAKE_EPOCH".to_string(), epoch.to_string());
  env.insert("CHARLIEBOT_SWITCH_CRON_WAIT_S".to_string(), "10".to_string());
  let actions = real_actions();
  let mut command = harness::command("bash", &env);
  command.arg(&actions).args([
    "--base",
    &format!("http://127.0.0.1:{}", world.port),
    "--home",
    &world.home.display().to_string(),
    "--key-file",
    &key_dir.join("access-key").display().to_string(),
    "--backend",
    "claude-opus",
    "--only",
    "cron",
    "--work",
    &work.display().to_string(),
  ]);
  harness::run(&mut command)
}

/// The one scheduled task the stand-in's cron route recorded, as its JSON object.
fn created_cron_task(world: &World) -> Value {
  let log = world.root().join("server").join("cron_tasks.log");
  let text = fs::read_to_string(&log).expect("the cron tasks log");
  let lines: Vec<&str> = text.lines().collect();
  assert_eq!(lines.len(), 1, "one scheduled task: {text}");
  serde_json::from_str(lines[0]).expect("the task JSON")
}

/// `record_voice_offer` against a port nothing listens on — the old server whose page does not answer — then
/// `ready_actions --only voice` against the live stand-in. The offer goes unrecorded and the voice action uses
/// whatever backend the new server offers. `voice_backend` is the stand-in's menu offer.
fn voice_unrecorded(world: &World, voice_backend: &str) -> Run {
  let server = world.start_fake_server(&[("voice_backend", json!(voice_backend))]);
  let dead = TcpListener::bind(("127.0.0.1", 0)).expect("a dead port");
  let dead_port = dead.local_addr().expect("the dead port").port();
  drop(dead);
  let key_dir = world.root().join("voice-key");
  fs::create_dir_all(&key_dir).expect("the key directory");
  fs::write(key_dir.join("access-key"), format!("{ACCESS_KEY}\n")).expect("the key file");
  let work = world.root().join("voice-work");
  fs::create_dir_all(&work).expect("the work directory");
  let mut env = world.env.clone();
  env.insert("CHARLIEBOT_SWITCH_VOICE_WAIT_S".to_string(), "10".to_string());
  let script = r#"
source "$1" rust "$2"
REPO_ROOT="$3"
HOME_DIR="$4"
WORK="$5"
ACTIONS_KEY_DIR="$6"
CHECK_BACKEND="$7"
READY_ACTIONS="$8"
DEAD_PORT="${9}"
LIVE_PORT="${10}"
PORT=$DEAD_PORT
record_voice_offer || exit 9
PORT=$LIVE_PORT
ready_actions --only voice
"#;
  let mut command = harness::command("bash", &env);
  command
    .args(["-c", script, "bash"])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(&world.clone)
    .arg(&world.home)
    .arg(&work)
    .arg(&key_dir)
    .arg("claude-opus")
    .arg(real_actions())
    .arg(dead_port.to_string())
    .arg(world.port.to_string());
  let run = harness::run(&mut command);
  drop(server);
  run
}

/// `post_ready_checks` with the real ready actions against a stand-in server that answers with `behavior`. The probe
/// turn and the delegation check pass, so a nonzero exit is the actions' or the switch back's. Returns the run.
fn post_ready_with_actions(
  world: &World,
  behavior: &[(&str, Value)],
  voice_backend: &str,
  node: &str,
) -> Run {
  let server = world.start_fake_server(behavior);
  world.sandbox.stub("node", node);
  let work = world.root().join("actions-work");
  fs::create_dir_all(&work).expect("the actions work directory");
  let key_dir = world.root().join("actions-key");
  fs::create_dir_all(&key_dir).expect("the actions key directory");
  fs::write(key_dir.join("access-key"), format!("{ACCESS_KEY}\n")).expect("the key file");
  let mut env = world.env.clone();
  env.insert("PORT".to_string(), world.port.to_string());
  env.insert("KEY".to_string(), ACCESS_KEY.to_string());
  env.insert("WORK".to_string(), work.display().to_string());
  for (name, value) in BOUNDS {
    env.insert(name.to_string(), value.to_string());
  }
  let script = r#"
source "$1" rust "$2"
REPO_ROOT="$3"
PORT="$4"
HOME_DIR="$5"
KEY="$6"
WORK="$7"
ACTIONS_KEY_DIR="$8"
CHECK_BACKEND="$9"
VOICE_BACKEND="${10}"
READY_ACTIONS="${11}"
OLD_STOPPED=0
OLD_IMPL="rust ${12}"
probe_turn() { :; }
delegation_check() { :; }
post_ready_checks
"#;
  let mut command = harness::command("bash", &env);
  command
    .args(["-c", script, "bash"])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(&world.clone)
    .arg(world.port.to_string())
    .arg(&world.home)
    .arg(ACCESS_KEY)
    .arg(&work)
    .arg(&key_dir)
    .arg("claude-opus")
    .arg(voice_backend)
    .arg(real_actions())
    .arg(&world.old_sha);
  let run = harness::run(&mut command);
  drop(server);
  run
}

/// The behavior a passing action set needs: the voice menu offers the backend, and the task and the trigger fire.
fn passing_behavior() -> Vec<(&'static str, Value)> {
  vec![
    ("voice_backend", json!("gemini")),
    ("cron_fire", json!("fires")),
    ("wake_fire", json!("fires")),
  ]
}

#[test]
#[ignore = "integration"]
fn test_the_five_ready_actions_pass_against_the_stand_in_server() {
  let world = World::new();
  let run = post_ready_with_actions(&world, &passing_behavior(), "gemini", NODE_PASSES);

  assert_eq!(run.code, 0, "{}", run.describe());
  for action in ["voice", "usage", "chat", "cron", "wake"] {
    assert!(
      run.stdout.contains(&format!("action={action} verdict=pass time=")),
      "{action}: {}",
      run.describe()
    );
  }
  assert!(run.stdout.contains("ready-actions: PASS"), "{}", run.describe());
  assert!(run.stdout.contains("ready-actions: total="), "{}", run.describe());
  // The voice action removed its recording and archived its session; the cron action removed its task file.
  let tasks: Vec<String> = fs::read_dir(world.home.join("config.d/cron.d"))
    .map(|entries| {
      entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect()
    })
    .unwrap_or_default();
  assert!(tasks.iter().all(|name| !name.starts_with("switch-check-")), "{tasks:?}");
}

#[test]
#[ignore = "integration"]
fn test_a_voice_action_that_the_new_server_no_longer_offers_switches_back() {
  // The old server offered gemini, and the new one offers none: the release dropped the host's voice backend.
  let world = World::new();
  let run = post_ready_with_actions(
    &world,
    &[("voice_backend", json!("")), ("cron_fire", json!("fires")), ("wake_fire", json!("fires"))],
    "gemini",
    NODE_PASSES,
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stdout.contains("action=voice verdict=fail"), "{}", run.describe());
  assert!(
    run.stdout.contains("the new server does not offer voice backend gemini"),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("switch back: the ready actions failed"), "{}", run.describe());
  assert!(run.stdout.contains("switch back: nothing changed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_usage_page_that_answers_an_error_switches_back() {
  let world = World::new();
  let run = post_ready_with_actions(&world, &passing_behavior(), "", NODE_FAILS_USAGE);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stdout.contains("action=usage verdict=fail"), "{}", run.describe());
  assert!(run.stdout.contains("opening /token-usage failed"), "{}", run.describe());
  assert!(run.stdout.contains("switch back: the ready actions failed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_chat_page_that_refuses_the_message_switches_back() {
  let world = World::new();
  let run = post_ready_with_actions(&world, &passing_behavior(), "", NODE_FAILS_CHAT);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stdout.contains("action=chat verdict=fail"), "{}", run.describe());
  assert!(run.stdout.contains("the chat page did not show the web reply"), "{}", run.describe());
  assert!(run.stdout.contains("switch back: the ready actions failed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_refused_scheduled_task_fire_switches_back() {
  let world = World::new();
  let run = post_ready_with_actions(
    &world,
    &[
      ("voice_backend", json!("gemini")),
      ("cron_fire", json!("refused")),
      ("wake_fire", json!("fires")),
    ],
    "",
    NODE_PASSES,
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stdout.contains("action=cron verdict=fail"), "{}", run.describe());
  assert!(run.stdout.contains("did not run"), "{}", run.describe());
  assert!(run.stdout.contains("switch back: the ready actions failed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_trigger_that_is_never_delivered_switches_back() {
  let world = World::new();
  let run = post_ready_with_actions(
    &world,
    &[
      ("voice_backend", json!("gemini")),
      ("cron_fire", json!("fires")),
      ("wake_fire", json!("never")),
    ],
    "",
    NODE_PASSES,
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stdout.contains("action=wake verdict=fail"), "{}", run.describe());
  assert!(run.stdout.contains("the trigger did not wake the session"), "{}", run.describe());
  assert!(run.stdout.contains("switch back: the ready actions failed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_triggered_run_that_never_ends_switches_back_and_is_named_as_started() {
  let world = World::new();
  let run = post_ready_with_actions(
    &world,
    &[
      ("voice_backend", json!("gemini")),
      ("cron_fire", json!("fires")),
      ("wake_fire", json!("hangs")),
    ],
    "",
    NODE_PASSES,
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stdout.contains("action=wake verdict=fail"), "{}", run.describe());
  assert!(run.stdout.contains("started and did not end in time"), "{}", run.describe());
  assert!(!run.stdout.contains("the trigger did not wake the session"), "{}", run.describe());
  assert!(run.stdout.contains("switch back: the ready actions failed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_the_wake_trigger_tells_the_woken_model_where_its_turn_ends() {
  // A bare marker gives the model no task, and it keeps working past the action's bound.
  let world = World::new();
  let run = post_ready_with_actions(&world, &passing_behavior(), "gemini", NODE_PASSES);

  assert_eq!(run.code, 0, "{}", run.describe());
  let log =
    fs::read_to_string(world.root().join("server").join("triggers.log")).expect("the triggers log");
  let message: String =
    serde_json::from_str(log.lines().next().expect("one trigger")).expect("the message JSON");
  assert!(message.contains("switch-wake-check-"), "{message}");
  assert!(message.contains("HELLO"), "{message}");
}

#[test]
#[ignore = "integration"]
fn test_the_switch_reports_switch_complete_when_all_five_actions_pass() {
  // The whole forward path with the real actions file: the probe turn and the delegation check are stubs, and the
  // five actions run against the serving stand-in. A pass reaches SWITCH COMPLETE and switches nothing back.
  let mut world = World::new();
  world.sandbox.stub("node", NODE_PASSES);
  world.seed_live_run("run-live", Some("claude-opus"));
  world.record_outcome("run-live", "success");
  let pid = world.live[0].id();
  let old = world.old_sha.clone();
  let new = world.new_sha.clone();
  let behavior = passing_behavior();
  write_behavior(&world.releases.join(&old), &behavior);
  write_behavior(&world.releases.join(&new), &behavior);
  let pane = world.start_pane();
  world.start_server(&pane);
  let mut extra = BOUNDS.to_vec();
  let actions = real_actions();
  extra.push(("CHARLIEBOT_SWITCH_READY_ACTIONS", actions.as_str()));

  let run = world.switch_forward_with_ready_actions(pid, &drain_line("run-live"), &extra);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("SWITCH COMPLETE:"), "{}", world.report(&run));
  for action in ["voice", "usage", "chat", "cron", "wake"] {
    assert!(
      run.stdout.contains(&format!("action={action} verdict=pass time=")),
      "{action}: {}",
      world.report(&run)
    );
  }
  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_a_back_run_runs_none_of_the_ready_actions() {
  // A back run restores a release that already serves, so no action runs — the usage page included — and a failing
  // action cannot end the run as a switch back that succeeded. The actions file records every call it gets.
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_BACK_RUN".to_string(), "1".to_string());
  let stub = world.root().join("actions-stub.sh");
  let marker = world.root().join("actions-called");
  harness::write_executable(&stub, "#!/usr/bin/env bash\necho \"$@\" >> \"$MARKER\"\nexit 0\n");
  world.env.insert("CHARLIEBOT_SWITCH_READY_ACTIONS".to_string(), stub.display().to_string());
  world.env.insert("MARKER".to_string(), marker.display().to_string());
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();

  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(!marker.exists(), "a back run ran the ready actions: {}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_an_unanswered_voice_offer_still_runs_the_voice_action() {
  // The old server's page does not answer, so its offer goes unrecorded: the switch goes on, and the voice action
  // uses whatever backend the new server offers.
  let world = World::new();
  let run = voice_unrecorded(&world, "gemini");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("the old server's page did not answer"), "{}", run.describe());
  assert!(run.stdout.contains("using the new server's voice backend gemini"), "{}", run.describe());
  assert!(run.stdout.contains("action=voice verdict=pass"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_an_unanswered_voice_offer_skips_voice_when_the_new_server_offers_none() {
  // The old server's offer went unrecorded and the new server offers no voice backend: the voice action is skipped
  // with the reason, and the other actions are unaffected.
  let world = World::new();
  let run = voice_unrecorded(&world, "");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("skipped: the old server's offer went unrecorded"),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("action=voice verdict=pass"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_the_cron_task_uses_utc_for_both_the_schedule_and_the_request() {
  // At 19:30:30 UTC the instance reads 15:30 and the process reads 12:30.
  let world = World::new();
  let run = cron_only(&world, "America/New_York", "1781551830");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("action=cron verdict=pass"), "{}", run.describe());
  let task = created_cron_task(&world);
  assert_eq!(task["timezone"], json!("UTC"), "{task}");
  assert_eq!(task["cron"], json!("31 19 15 6 *"), "{task}");
}

#[test]
#[ignore = "integration"]
fn test_the_cron_task_in_the_last_seconds_of_a_minute_names_the_minute_after_next() {
  // 2026-06-15 19:30:50 UTC leaves 10 s in the minute: a task for the next minute could miss it and wait a year, so
  // the cron names the minute after the next — "32 19 15 6 *" in UTC, where "+1 minute" alone would give "31 19".
  let world = World::new();
  let run = cron_only(&world, "UTC", "1781551850");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("action=cron verdict=pass"), "{}", run.describe());
  let task = created_cron_task(&world);
  assert_eq!(task["timezone"], json!("UTC"), "{task}");
  assert_eq!(task["cron"], json!("32 19 15 6 *"), "{task}");
}
