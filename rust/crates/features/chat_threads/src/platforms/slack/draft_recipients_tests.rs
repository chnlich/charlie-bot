//! `slack draft` with a recipient lookup and an auto reply's hold, end to end. Each case runs the command in a child
//! test process, which owns its environment, against a loopback Slack, a loopback server and a scripted reader.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::cli_host::LazyHost;
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::test_scripted::{
  Responder, ScriptRecord, TOOL_LESS_TYPE, register_scripted_types, scripted_config,
};
use charliebot_cli_common::test_support::LoopbackServer;
use charliebot_core::RepoRoot;
use charliebot_core::config::CallClass;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_services::{RuntimeHooks, StartupStop};
use charliebot_tasks::cold_read_draft::{Request, draft_prompt_pair};
use charliebot_tasks::cold_read_probe::text_probe_prompt;
use serde_json::{Deserializer, Value, json};
use tempfile::TempDir;

use super::*;
use crate::platforms::slack::cli;

const SLACK_ENV: &str = "DRAFT_TEST_SLACK";
const ANSWER_ENV: &str = "DRAFT_TEST_ANSWER";
const ARGS_ENV: &str = "DRAFT_TEST_ARGS";
const HOME_ENV: &str = "CHARLIEBOT_HOME";
const PROMPT_FILE: &str = "prompt.txt";
const BODY: &str = "Hi Ann, the build is green.";
const CLEAN: &str = "(2) none\n(6) none";
const CLEAN_WITH_RECIPIENTS: &str = "(2) none\n(6) none\n(7) none";

fn checkout() -> RepoRoot {
  let path = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root");
  RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
}

/// A host whose cold read is the scripted type, answering `answer` and keeping its prompt in `home`.
fn host_over(home: PathBuf, slack: String, answer: String) -> CliHost {
  let prompt_file = home.join(PROMPT_FILE);
  let responder: Arc<Responder> = Arc::new(move |call| {
    std::fs::write(&prompt_file, &call.prompt)?;
    Ok(answer.clone())
  });
  let cfg =
    scripted_config(&home, &[("reader", TOOL_LESS_TYPE)], &[], &[(CallClass::ColdRead, "reader")]);
  let mut hooks = RuntimeHooks::new();
  register_scripted_types(&mut hooks, responder, Arc::new(ScriptRecord::default())).unwrap();
  hooks.install_package("features.taste", charliebot_taste::register).unwrap();
  hooks.set_api_base_override(config::NAME, slack).unwrap();
  let registry = Arc::new(hooks);
  let pool = Arc::new(BackendPool::new(
    Arc::clone(&registry),
    Arc::new(QuotaLedger::open(&home)),
    Arc::new(ReservationTable::new(true)),
  ));
  CliHost {
    cfg,
    registry,
    repo_root: checkout(),
    base_env: AgentBaseEnvironment { values: Default::default() },
    pool,
    startup_stop: StartupStop::default(),
  }
}

fn child_host() -> anyhow::Result<CliHost> {
  let var = |name: &str| std::env::var(name).expect("the parent sets the child's variables");
  Ok(host_over(PathBuf::from(var(HOME_ENV)), var(SLACK_ENV), var(ANSWER_ENV)))
}

/// The command under test. It does nothing unless a case spawned it.
#[test]
fn draft_command_child() {
  let Ok(args) = std::env::var(ARGS_ENV) else { return };
  let args: Vec<OsString> = args.split(' ').map(OsString::from).collect();
  if let Err(error) = cli::main(&args, &LazyHost::new(child_host)) {
    eprintln!("{}", error.body);
    std::process::exit(error.code);
  }
}

struct Ran {
  code: i32,
  stdout: String,
  stderr: String,
  /// The routes the server received, in order.
  routes: Vec<String>,
  slack: LoopbackServer,
  prompt: String,
  home: TempDir,
}

/// Runs `draft <target>` over `BODY` with the Slack answers `slack` and the reader's `answer`. The server answers the
/// unread readback, then one call: the record of a held read, or the registration.
fn run_draft(target: &str, slack: &[(u16, Value)], answer: &str) -> Ran {
  run_body(BODY, target, &[json!({"unread": true}), registration()], slack, answer)
}

fn registration() -> Value {
  json!({"draft_id": "d1", "card": "synthetic-card"})
}

/// Runs `draft <target>` over `text`, with `replies` as the server's answers, one for each request the command must
/// send.
fn run_body(
  text: &str,
  target: &str,
  replies: &[Value],
  slack: &[(u16, Value)],
  answer: &str,
) -> Ran {
  let home = tempfile::tempdir().unwrap();
  let body = home.path().join("body.txt");
  std::fs::write(&body, text).unwrap();
  let server = LoopbackServer::start(
    replies.iter().map(|reply| (200, reply.to_string().into_bytes())).collect(),
  );
  let slack = LoopbackServer::start(
    slack.iter().map(|(status, reply)| (*status, reply.to_string().into_bytes())).collect(),
  );
  let port = server.base().rsplit(':').next().unwrap();
  std::fs::write(home.path().join("config.yaml"), format!("server:\n  port: {port}\n")).unwrap();
  std::fs::write(home.path().join("credentials.yaml"), "slack:\n  user_token: synthetic\n")
    .unwrap();

  let module = module_path!().split_once("::").unwrap().1;
  let output = Command::new(std::env::current_exe().unwrap())
    .args(["--exact", &format!("{module}::draft_command_child"), "--nocapture"])
    .env_clear()
    .env(HOME_ENV, home.path())
    .env("HOME", home.path())
    .env(SESSION_ID_ENV, "synthetic-session")
    .env(SLACK_ENV, format!("{}/api/", slack.base()))
    .env(ANSWER_ENV, answer)
    .env(ARGS_ENV, format!("draft {target} --file {}", body.display()))
    .output()
    .unwrap();

  assert!(output.status.code().is_some(), "the child was killed");
  eprintln!("child: {} {}", output.status, String::from_utf8_lossy(&output.stderr));
  let routes = (0..replies.len())
    .map(|_| server.next_request().split(' ').nth(1).unwrap().to_string())
    .collect();
  assert!(server.no_request(), "the command sent an unscripted request");
  Ran {
    code: output.status.code().unwrap(),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    routes,
    slack,
    prompt: std::fs::read_to_string(home.path().join(PROMPT_FILE)).unwrap_or_default(),
    home,
  }
}

fn user(display: &str, real: &str) -> (u16, Value) {
  (200, json!({"ok": true, "user": {"profile": {"display_name": display, "real_name": real}}}))
}

/// The prompt of a draft read with no recipients.
fn prompt_without_recipients(home: &Path) -> String {
  let host = host_over(home.to_path_buf(), String::new(), String::new());
  let (_, questions) = draft_prompt_pair(&host.repo_root, BODY, &[], None).unwrap();
  text_probe_prompt(&host, BODY, &questions).unwrap()
}

const REGISTER: &str = "/api/internal/drafts";

#[test]
fn a_direct_message_channel_puts_the_recipients_names_in_the_read() {
  let info = (200, json!({"ok": true, "channel": {"user": "U1"}}));

  let ran = run_draft("--channel D1", &[info, user("bo", "Bo Synthetic")], CLEAN_WITH_RECIPIENTS);

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert!(ran.prompt.contains(r#"{"id":"U1","names":["bo","Bo Synthetic"]}"#), "{}", ran.prompt);
  assert!(ran.slack.next_request().starts_with("GET /api/conversations.info?channel=D1 "));
  assert!(ran.slack.next_request().starts_with("GET /api/users.info?user=U1 "));
}

#[test]
fn a_users_target_puts_every_recipients_names_in_the_read() {
  let slack = [user("", "Bo Synthetic"), user("cy", "Cy Synthetic")];

  let ran = run_draft("--users U1,U2", &slack, CLEAN_WITH_RECIPIENTS);

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert!(ran.prompt.contains(r#"{"id":"U1","names":["Bo Synthetic"]}"#), "{}", ran.prompt);
  assert!(ran.prompt.contains(r#"{"id":"U2","names":["cy","Cy Synthetic"]}"#), "{}", ran.prompt);
}

#[test]
fn a_greeting_of_someone_else_holds_the_draft_and_registers_nothing() {
  let answer = "(2) none\n(6) none\n(7) \"Hi Ann\" greets a person other than the recipient bo.";

  let ran = run_draft("--users U1", &[user("bo", "Bo Synthetic")], answer);

  assert_eq!(ran.code, 3, "{}", ran.stderr);
  assert!(ran.stdout.contains("FAIL: \"Hi Ann\" greets a person other than"), "{}", ran.stdout);
  assert!(!ran.routes.iter().any(|route| route == REGISTER), "{:?}", ran.routes);
}

#[test]
fn a_quoted_greeting_that_closes_with_pass_registers_the_draft() {
  for question_seven in ["(7) \"Hi Ann\"\nPASS", "(7) no greeting\nPASS"] {
    let answer = format!("(2) none\n(6) none\n{question_seven}");

    let ran = run_draft("--users U1", &[user("Ann", "Ann Synthetic")], &answer);

    assert_eq!(ran.code, 0, "{question_seven}: {}", ran.stderr);
    assert_eq!(ran.routes.last().map(String::as_str), Some(REGISTER));
  }
}

#[test]
fn a_quoted_wrong_greeting_without_pass_holds_the_draft_and_prints_it() {
  let answer =
    "(2) none\n(6) none\n(7) \"Hi Ann\"\nThe greeting \"Hi Ann\" misses the recipient bo.";

  let ran = run_draft("--users U1", &[user("bo", "Bo Synthetic")], answer);

  assert_eq!(ran.code, 3, "{}", ran.stderr);
  assert!(ran.stdout.contains("\"Hi Ann\" misses the recipient bo"), "{}", ran.stdout);
  assert!(!ran.routes.iter().any(|route| route == REGISTER), "{:?}", ran.routes);
}

const AUTO_BODY: &str = "[AI auto reply] The build is green.";
const AUTO_TARGET: &str = "--channel C1 --answers 1700000000.000100";

#[test]
fn a_third_submission_of_an_auto_reply_registers_a_card_and_sends_nothing() {
  let replies = [json!({"unread": false}), registration()];

  let ran = run_body(AUTO_BODY, AUTO_TARGET, &replies, &[], CLEAN);

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert_eq!(ran.routes.last().map(String::as_str), Some(REGISTER));
  // The test harness writes around the command's output, so the readback is the first JSON value from its brace.
  let mut values =
    Deserializer::from_str(&ran.stdout[ran.stdout.find('{').unwrap()..]).into_iter::<Value>();
  let readback = values.next().unwrap().unwrap();
  assert_eq!(readback["outcome"], "held");
  assert_eq!(readback["card"], "synthetic-card");
  assert!(readback["reason"].as_str().unwrap().contains("not read again"), "{readback}");
}

#[test]
fn a_revised_auto_reply_that_passes_its_read_is_sent_without_a_click() {
  let sent = json!({"sender": "U-SYNTHETIC", "url": "synthetic-message"});
  let replies = [json!({"unread": true}), registration(), sent];

  let ran = run_body(AUTO_BODY, AUTO_TARGET, &replies, &[], CLEAN);

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert_eq!(
    ran.routes.last().map(String::as_str),
    Some("/api/sessions/synthetic-session/drafts/d1/send")
  );
}

const ASKED_TARGET: &str = "--channel C1 --asked-by 4";

fn asked_words() -> Value {
  json!({"place": "#synthetic-room", "messages": [{"from": "operator", "text": "say the build is green", "named": true}]})
}

#[test]
fn an_asked_message_is_sent_when_the_read_finds_the_words_ask_for_it() {
  let sent = json!({"sender": "U-SYNTHETIC", "url": "synthetic-message"});
  let replies = [asked_words(), json!({"unread": true}), registration(), sent];
  let answer = "(2) none\n(6) none\n(8) they ask for it\nPASS";

  let ran = run_body(AUTO_BODY, ASKED_TARGET, &replies, &[], answer);

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert_eq!(
    ran.routes.last().map(String::as_str),
    Some("/api/sessions/synthetic-session/drafts/d1/send")
  );
  let words = asked_words();
  let host = host_over(ran.home.path().to_path_buf(), String::new(), String::new());
  let request = Some(Request::Message(&words));
  let (_, questions) = draft_prompt_pair(&host.repo_root, AUTO_BODY, &[], request).unwrap();
  assert!(questions.contains("say the build is green") && questions.contains("#synthetic-room"));
  assert_eq!(ran.prompt, text_probe_prompt(&host, AUTO_BODY, &questions).unwrap());
}

#[test]
fn an_asked_message_waits_on_its_card_when_the_read_refuses_or_cannot_run() {
  for (answer, reason) in [
    ("(2) none\n(6) none\n(8) the words ask for another room", "another room"),
    ("no numbered answer", "could not run"),
  ] {
    let replies = [asked_words(), json!({"unread": true}), registration()];

    let ran = run_body(AUTO_BODY, ASKED_TARGET, &replies, &[], answer);

    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.routes.last().map(String::as_str), Some(REGISTER));
    assert!(ran.stdout.contains("held") && ran.stdout.contains(reason), "{}", ran.stdout);
  }
}

#[test]
fn a_third_submission_of_a_click_body_registers_as_before() {
  let replies = [json!({"unread": false}), registration()];

  let ran = run_body(
    "[AI reply, reviewed by Bo] The build is green.",
    "--channel C1",
    &replies,
    &[],
    CLEAN,
  );

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert_eq!(ran.routes.last().map(String::as_str), Some(REGISTER));
  assert!(!ran.stdout.contains("held"), "{}", ran.stdout);
}

#[test]
fn a_failed_lookup_reads_the_draft_as_before_and_warns() {
  let refused = (200, json!({"ok": false, "error": "user_not_found"}));
  let failed = (500, json!("unavailable"));
  let nameless = user("", "");

  for reply in [refused, failed, nameless] {
    let ran = run_draft("--users U1", std::slice::from_ref(&reply), CLEAN);

    assert_eq!(ran.code, 0, "{reply:?}: {}", ran.stderr);
    assert!(ran.stderr.contains("Warning: the recipient was not checked"), "{}", ran.stderr);
    assert_eq!(ran.prompt, prompt_without_recipients(ran.home.path()));
    assert_eq!(ran.routes.last().map(String::as_str), Some(REGISTER));
  }
}

#[test]
fn a_channel_target_is_read_as_before_without_a_lookup() {
  for target in ["--channel C1", "--channel C1 --thread 1700000000.000100", "--channel G1"] {
    let ran = run_draft(target, &[], CLEAN);

    assert_eq!(ran.code, 0, "{target}: {}", ran.stderr);
    assert_eq!(ran.prompt, prompt_without_recipients(ran.home.path()));
    assert!(ran.slack.no_request(), "{target} looked a person up");
    assert!(!ran.stderr.contains("not checked"), "{}", ran.stderr);
  }
}
