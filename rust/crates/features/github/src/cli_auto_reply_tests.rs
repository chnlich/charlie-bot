//! `github draft` of an auto reply past its cold-read rounds, end to end. The command runs in a child test process,
//! which owns its environment, against a loopback server.

use std::ffi::OsString;
use std::process::Command;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::test_support::LoopbackServer;
use charliebot_core::run_token::SESSION_ID_ENV;
use serde_json::{Deserializer, Value, json};

use super::*;

const ARGS_ENV: &str = "GITHUB_DRAFT_TEST_ARGS";

/// The command under test. It does nothing unless the case below spawned it. A submission past its rounds composes no
/// host, so the factory fails.
#[test]
fn draft_command_child() {
  let Ok(args) = std::env::var(ARGS_ENV) else { return };
  let args: Vec<OsString> = args.split(' ').map(OsString::from).collect();
  if let Err(error) = main(&args, &LazyHost::new(|| anyhow::bail!("nothing is read"))) {
    eprintln!("{}", error.body);
    std::process::exit(error.code);
  }
}

#[test]
#[ignore = "integration"]
fn a_third_submission_of_an_auto_reply_registers_a_card_and_sends_nothing() {
  let home = tempfile::tempdir().unwrap();
  let body = home.path().join("body.txt");
  std::fs::write(&body, "[AI auto reply] The build is green.").unwrap();
  let replies = [json!({"unread": false}), json!({"draft_id": "d1", "card": "synthetic-card"})];
  let server = LoopbackServer::start(
    replies.iter().map(|reply| (200, reply.to_string().into_bytes())).collect(),
  );
  let port = server.base().rsplit(':').next().unwrap();
  std::fs::write(home.path().join("config.yaml"), format!("server:\n  port: {port}\n")).unwrap();

  let module = module_path!().split_once("::").unwrap().1;
  let output = Command::new(std::env::current_exe().unwrap())
    .args(["--exact", &format!("{module}::draft_command_child"), "--nocapture"])
    .env_clear()
    .env("CHARLIEBOT_HOME", home.path())
    .env("HOME", home.path())
    .env(SESSION_ID_ENV, "synthetic-session")
    .env(ARGS_ENV, format!("draft --repo owner/repo --number 1 --file {}", body.display()))
    .output()
    .unwrap();

  let stdout = String::from_utf8_lossy(&output.stdout);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(server.next_request().starts_with("POST /api/internal/web/draft/unread "));
  assert!(server.next_request().starts_with("POST /api/internal/drafts "));
  assert!(server.no_request(), "the command sent the draft");
  // The test harness writes around the command's output, so the readback is the first JSON value from its brace.
  let mut values =
    Deserializer::from_str(&stdout[stdout.find('{').unwrap()..]).into_iter::<Value>();
  let readback = values.next().unwrap().unwrap();
  assert_eq!(readback["outcome"], "held");
  assert_eq!(readback["card"], "synthetic-card");
  assert!(readback["reason"].as_str().unwrap().contains("not read again"), "{readback}");
}
