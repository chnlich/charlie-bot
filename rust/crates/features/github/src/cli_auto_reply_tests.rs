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

/// An approval without a text registers with no cold read, and one whose text starts with the auto-reply prefix is not
/// sent by the command.
#[test]
#[ignore = "integration"]
fn a_verdict_registers_a_card_and_sends_nothing() {
  let home = tempfile::tempdir().unwrap();
  let body = home.path().join("body.txt");
  std::fs::write(&body, "[AI auto reply] Fine.").unwrap();
  let commit = "f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c";
  let line = format!("draft --repo owner/repo --number 1 --review approve --commit {commit}");
  let registered = json!({"draft_id": "d1", "card": "synthetic-card"});
  for (args, replies) in [
    (line.clone(), vec![registered.clone()]),
    (format!("{line} --file {}", body.display()), vec![json!({"unread": false}), registered]),
  ] {
    let last = replies.len() - 1;
    let (output, server) = run_command(home.path(), &args, &replies);
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    for _ in 0..last {
      assert!(server.next_request().starts_with("POST /api/internal/web/draft/unread "));
    }
    let request = server.next_request();
    assert!(request.starts_with("POST /api/internal/drafts "), "{request}");
    assert!(server.no_request(), "the command sent the draft");
  }
}

fn run_command(
  home: &std::path::Path,
  args: &str,
  replies: &[Value],
) -> (std::process::Output, LoopbackServer) {
  let server = LoopbackServer::start(
    replies.iter().map(|reply| (200, reply.to_string().into_bytes())).collect(),
  );
  let port = server.base().rsplit(':').next().unwrap();
  std::fs::write(home.join("config.yaml"), format!("server:\n  port: {port}\n")).unwrap();
  let module = module_path!().split_once("::").unwrap().1;
  let output = Command::new(std::env::current_exe().unwrap())
    .args(["--exact", &format!("{module}::draft_command_child"), "--nocapture"])
    .env_clear()
    .env("CHARLIEBOT_HOME", home)
    .env("HOME", home)
    .env(SESSION_ID_ENV, "synthetic-session")
    .env(ARGS_ENV, args)
    .output()
    .unwrap();
  (output, server)
}

#[test]
#[ignore = "integration"]
fn a_third_submission_of_an_auto_reply_registers_a_card_and_sends_nothing() {
  let home = tempfile::tempdir().unwrap();
  let body = home.path().join("body.txt");
  std::fs::write(&body, "[AI auto reply] The build is green.").unwrap();
  let replies = [json!({"unread": false}), json!({"draft_id": "d1", "card": "synthetic-card"})];
  let args = format!("draft --repo owner/repo --number 1 --file {}", body.display());
  let (output, server) = run_command(home.path(), &args, &replies);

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
