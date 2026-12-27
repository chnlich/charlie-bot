//! The switch's five ready actions against a real server on a synthetic home: a stand-in model CLI, a stand-in voice
//! provider, and the real headless Chrome for the usage page and the chat page. The actions file is
//! `scripts/switch/ready-actions.sh`; a passing run is what the release switch's third post-ready step requires.
//!
//! The model is a stand-in `charlie-code` on the server's PATH, and the voice provider is a WebSocket server in this
//! test that answers the Gemini live protocol with one final transcription. The home, the server and the provider are
//! all under the test's temporary directory; no live home, port or session is read.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

use tempfile::Builder;
use tungstenite::Message;

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;
use charliebot_shell_harness::built_binary;
use support::Server;
use support::chrome::chrome_binary;

/// The synthetic access key: no secret, and long enough for the server's key checks.
const ACCESS_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// The backend id the config names for the probe call and for new sessions.
const BACKEND: &str = "clc-synthetic";
/// The backend id of the thinking-only stand-in.
const THINKING_BACKEND: &str = "codex-synthetic";
/// The voice backend id the config offers.
const VOICE_BACKEND: &str = "gemini";
/// The sentence the stand-in model answers with, and the transcription the stand-in voice provider gives.
const ANSWER: &str = "HELLO";
const TRANSCRIPT: &str = "the quick brown fox jumps over the lazy dog";

/// How the stand-in model answers a turn.
#[derive(Clone, Copy)]
enum Model {
  /// Posts the answer with the real `charliebot web reply`.
  Replies,
  /// As `Replies`, with the first send answered by a forced refusal that asks for a retry and posts nothing.
  RepliesAfterRefusal,
  /// Runs the same command under a run token the server refuses, then answers as plain turn output.
  ReplyRefused,
  /// Answers as plain turn output only.
  PlainOutput,
  /// Thinks the answer and says nothing: a codex stream, which carries reasoning.
  ThinksOnly,
}

/// The stand-in model CLI: one complete charlie-code stream that runs `command`, when there is one, and ends on the
/// answer as its thought and result. As a real model does, it sends the command again while the server's refusal asks
/// for a retry, four sends at most: the server refuses a reply when its history changes during the check, which the
/// turn's own start can do. The last send's output is the stream's observation, as a real turn records it.
fn charlie_code_stand_in(command: Option<&str>) -> String {
  let run = command.map_or_else(String::new, |command| {
    format!(
      "printf {ANSWER} > \"$CHARLIEBOT_HOME/sessions/$CHARLIEBOT_SESSION_ID/reply.md\"\n\
       printf '%s\\n' '{{\"type\":\"command\",\"id\":\"reply\",\"command\":\"charliebot web reply\"}}'\n\
       for send in 1 2 3 4; do\n\
       output=$({command} 2>&1)\n\
       [[ $output == *'retry the reply'* ]] || break\n\
       done\n\
       jq -cn --arg output \"$output\" '{{type: \"observation\", id: \"reply\", output: $output}}'\n\
       sleep 5\n"
    )
  });
  format!(
    r#"#!/usr/bin/env bash
printf '%s\n' '{{"type":"session","session_id":"synthetic"}}'
{run}printf '%s\n' '{{"type":"thought","text":"{ANSWER}"}}'
printf '%s\n' '{{"type":"result","completed":true,"usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#
  )
}

/// The stand-in codex CLI: one turn whose only item is reasoning that holds the answer.
const THINKING_MODEL: &str = r#"#!/usr/bin/env bash
cat > /dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"synthetic-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item-1","type":"reasoning","text":"HELLO"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#;

fn write_executable(path: &Path, text: &str) {
  fs::write(path, text).expect("the stand-in is written");
  let mut permissions = fs::metadata(path).expect("the stand-in metadata").permissions();
  use std::os::unix::fs::PermissionsExt;
  permissions.set_mode(0o755);
  fs::set_permissions(path, permissions).expect("the stand-in is executable");
}

/// A WebSocket stand-in for the voice provider: answers the setup with setupComplete and sends one final
/// transcription when the client starts its audio. With `fails` it closes at the setup instead, as a provider outage
/// does. The listener is bound here so the config names its port.
fn start_voice_provider(fails: bool) -> u16 {
  let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a voice provider port is free");
  let port = listener.local_addr().expect("the voice provider address").port();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let Ok(mut socket) = tungstenite::accept(stream) else { continue };
      loop {
        match socket.read() {
          Ok(Message::Text(text)) => {
            let text = text.as_str();
            if fails {
              let _ = socket.close(None);
              let _ = socket.flush();
              break;
            }
            if text.contains("\"setup\"") {
              let _ = socket.send(Message::Text(r#"{"setupComplete":{}}"#.into()));
            } else if text.contains("activityStart") {
              let answer = format!(
                r#"{{"serverContent":{{"inputTranscription":{{"text":"{TRANSCRIPT}"}}}}}}"#
              );
              let _ = socket.send(Message::Text(answer.into()));
            }
          }
          Ok(Message::Close(_)) | Err(_) => break,
          _ => {}
        }
      }
    }
  });
  port
}

/// The config of the synthetic home: the stand-in CLC backend, the stand-in voice provider, and no limits that need a
/// user manager.
fn config_text(port: u16, voice_port: u16) -> String {
  format!(
    "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  session_swap_max_mb: 0\n  \
     session_tasks_max: 0\n  min_free_disk_gib: 0\n  enable_local_work_guard: false\n\
     backends:\n  options:\n    - id: {BACKEND}\n      label: Synthetic CLC\n      type: charlie-code\n      \
     model: synthetic-model\n      api_base: http://127.0.0.1:9/v1\n    - id: {THINKING_BACKEND}\n      \
     label: Synthetic Codex\n      type: codex\n      model: gpt-5.5\n  calls:\n    probe: {BACKEND}\n    \
     new_session: {BACKEND}\n\
     voice:\n  default_backend: {VOICE_BACKEND}\n  backends:\n    {VOICE_BACKEND}:\n      label: Synthetic Voice\n      \
     model: synthetic-voice\n      endpoint: ws://127.0.0.1:{voice_port}\n      credential: synthetic_voice.api_key\n"
  )
}

/// `ready-actions.sh` with `extra` arguments against a real server on a synthetic home. Returns the home's directory,
/// which holds the server's log, and the actions' output.
fn run_actions(model: Model, voice_fails: bool, extra: &[&str]) -> (tempfile::TempDir, Output) {
  let (root, mut runs) = run_switches(1, model, voice_fails, extra);
  (root, runs.remove(0).0)
}

/// The actions run `switches` times, one after another, against one server and home, as release switches do. Returns
/// each run's output with the number of sessions the home held after it.
fn run_switches(
  switches: usize,
  model: Model,
  voice_fails: bool,
  extra: &[&str],
) -> (tempfile::TempDir, Vec<(Output, usize)>) {
  // The cron fire refuses a prompt file inside a checkout that is not at its origin tip, so the whole world sits in
  // the system temp dir, outside every checkout, not in the target dir inside this worktree.
  let root =
    Builder::new().prefix("switch-actions-").tempdir().expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  // paths.workspace_dirs defaults to ~/workspace, and the server's HOME is the test root: a run refuses to start
  // without it.
  fs::create_dir_all(root.path().join("workspace")).expect("the workspace is created");
  let bin = root.path().join("bin");
  fs::create_dir_all(&bin).expect("the stand-in bin directory is created");
  // `web reply` takes its text from a file inside the session's own directory.
  let text_file = "\"$CHARLIEBOT_HOME/sessions/$CHARLIEBOT_SESSION_ID/reply.md\"";
  let reply = format!("{} web reply --file {text_file}", built_binary("charliebot").display());
  let refused = format!("CHARLIEBOT_RUN_TOKEN=refused {reply}");
  // The marker directory makes the refusal happen once per home.
  let refused_once = format!(
    "if mkdir \"$CHARLIEBOT_HOME/refused-once\" 2>/dev/null; then \
     echo '{{\"error\": \"Session history changed while checking the reply; retry the reply\"}}'; \
     else {reply}; fi"
  );
  let command = match model {
    Model::Replies => Some(reply.as_str()),
    Model::RepliesAfterRefusal => Some(refused_once.as_str()),
    Model::ReplyRefused => Some(refused.as_str()),
    Model::PlainOutput | Model::ThinksOnly => None,
  };
  write_executable(&bin.join("charlie-code"), &charlie_code_stand_in(command));
  write_executable(&bin.join("codex"), THINKING_MODEL);
  let backend = if matches!(model, Model::ThinksOnly) { THINKING_BACKEND } else { BACKEND };
  fs::write(
    home.join("credentials.yaml"),
    format!("synthetic_voice:\n  api_key: synthetic\ncharliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("the credentials are written");
  let voice_port = start_voice_provider(voice_fails);
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let log = root.path().join("server.log");
  let path = format!("{}:/usr/bin:/bin", bin.display());
  let server = Server::start_with_config(
    root.path(),
    &home,
    &log,
    &server_bin,
    &repo_root,
    &[("PATH", path.as_str())],
    |port| config_text(port, voice_port),
  );

  let key_file = root.path().join("access-key");
  fs::write(&key_file, format!("{ACCESS_KEY}\n")).expect("the key file is written");
  let work = root.path().join("actions-work");
  let chrome = chrome_binary();
  let actions = repo_root.join("scripts/switch/ready-actions.sh");
  let base = format!("http://127.0.0.1:{}", server.port());
  let runs = (0..switches)
    .map(|_| {
      let output = Command::new("bash")
        .arg(&actions)
        .args([
          "--base",
          base.as_str(),
          "--home",
          home.to_str().expect("the home path is UTF-8"),
          "--key-file",
          key_file.to_str().expect("the key path is UTF-8"),
          "--backend",
          backend,
          "--voice-backend",
          VOICE_BACKEND,
          "--work",
          work.to_str().expect("the work path is UTF-8"),
        ])
        .args(extra)
        .env("LIVE_SHOT_CHROME", &chrome)
        // A check that cannot pass waits out its bound twice, so the bound is short where no reply is due.
        .env(
          "CHARLIEBOT_SWITCH_CHAT_WAIT_S",
          if matches!(model, Model::Replies | Model::RepliesAfterRefusal) { "150" } else { "30" },
        )
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()))
        .output()
        .expect("the ready actions run");
      let sessions = fs::read_dir(home.join("sessions")).expect("the sessions list").count();
      (output, sessions)
    })
    .collect();

  drop(server);
  (root, runs)
}

/// The `voice/` directories the home's sessions keep: each one is an entry in the recordings list.
fn voice_dirs(home: &Path) -> Vec<String> {
  fs::read_dir(home.join("sessions"))
    .map(|entries| {
      entries
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("voice"))
        .filter(|path| path.exists())
        .map(|path| path.display().to_string())
        .collect()
    })
    .unwrap_or_default()
}

#[test]
#[ignore = "integration"]
fn the_five_ready_actions_pass_on_a_real_server_with_stand_in_providers() {
  let (root, mut runs) = run_switches(2, Model::Replies, false, &[]);
  let (second, second_sessions) = runs.remove(1);
  let (output, first_sessions) = runs.remove(0);
  // The second switch reopens each action's session: it passes, its chat check reads its own reply beside the first
  // one, and it adds no session.
  let second_stdout = String::from_utf8_lossy(&second.stdout);
  assert!(second.status.success(), "the second switch failed:\n{second_stdout}");
  assert!(!second_stdout.contains("failed on attempt"), "{second_stdout}");
  assert_eq!(second_sessions, first_sessions, "{second_stdout}");
  let home = root.path().join("home");
  let log = root.path().join("server.log");
  let stdout = String::from_utf8_lossy(&output.stdout);
  let stderr = String::from_utf8_lossy(&output.stderr);
  // The actions' own verdict lines, for the run's log and for the evidence of a passing check.
  println!("{stdout}");
  if !stderr.is_empty() {
    eprintln!("{stderr}");
  }
  let server_log = fs::read_to_string(&log).unwrap_or_default();
  assert!(
    output.status.success(),
    "the ready actions exited {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}\nserver log:\n{server_log}",
    output.status.code()
  );
  for action in ["voice", "usage", "chat", "cron", "wake"] {
    assert!(
      stdout.contains(&format!("action={action} verdict=pass time=")),
      "the {action} action did not pass:\n{stdout}\nstderr:\n{stderr}\nserver log:\n{server_log}"
    );
  }
  assert!(stdout.contains("ready-actions: PASS"), "{stdout}");
  // The answer the chat action read is the stand-in model's, and the transcript the voice action read is the
  // provider's: the checks read what a person sees, not only the HTTP status.
  assert!(stdout.contains(&format!("the page shows the web reply: {ANSWER}")), "{stdout}");
  // The chat check's reply leaves no unread mark on the archived check session.
  let chat = stdout
    .lines()
    .find(|line| line.contains("the page shows the web reply"))
    .and_then(|line| line.split("session=").nth(1))
    .and_then(|rest| rest.split_whitespace().next())
    .expect("the chat line names its session");
  let metadata = fs::read_to_string(home.join("sessions").join(chat).join("metadata.json"))
    .expect("the chat session's metadata reads");
  let metadata: serde_json::Value = serde_json::from_str(&metadata).expect("the metadata is JSON");
  assert_eq!(metadata["has_unread"], false, "{metadata}");
  assert!(stdout.contains(TRANSCRIPT), "{stdout}");
  // The voice action left no entry in the recordings list: no session keeps a voice directory.
  let voice_dirs = voice_dirs(&home);
  assert!(voice_dirs.is_empty(), "the voice action left recordings: {voice_dirs:?}");
  // The scheduled task and its prompt file are gone, and no switch-check task file remains.
  let cron_dir = home.join("config.d/cron.d");
  let leftovers: Vec<String> = fs::read_dir(&cron_dir)
    .map(|entries| {
      entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("switch-check-"))
        .collect()
    })
    .unwrap_or_default();
  assert!(leftovers.is_empty(), "the cron action left task files: {leftovers:?}");
}

#[test]
#[ignore = "integration"]
fn a_failed_voice_action_leaves_no_recording() {
  let (root, output) = run_actions(Model::Replies, true, &["--only", "voice"]);
  let stdout = String::from_utf8_lossy(&output.stdout);
  assert_eq!(output.status.code(), Some(1), "{stdout}");
  assert!(stdout.contains("action=voice verdict=fail"), "{stdout}");
  let voice_dirs = voice_dirs(&root.path().join("home"));
  assert!(voice_dirs.is_empty(), "the failed voice action left recordings: {voice_dirs:?}");
}

#[test]
#[ignore = "integration"]
fn the_stand_in_sends_a_reply_again_when_the_refusal_asks_for_a_retry() {
  let (root, output) = run_actions(Model::RepliesAfterRefusal, false, &["--only", "chat"]);
  let stdout = String::from_utf8_lossy(&output.stdout);
  assert!(output.status.success(), "{stdout}");
  assert!(!stdout.contains("failed on attempt"), "{stdout}");
  assert!(root.path().join("home/refused-once").is_dir(), "no send was refused:\n{stdout}");
}

/// The chat action alone against a model that shows the user no web reply. Returns the actions' output.
fn run_failing_chat(model: Model) -> String {
  let (_root, output) = run_actions(model, false, &["--only", "chat"]);
  let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
  println!("{stdout}");
  assert_eq!(output.status.code(), Some(1), "{stdout}");
  assert!(stdout.contains("action=chat verdict=fail"), "{stdout}");
  assert!(stdout.contains("the page showed no web reply holding HELLO"), "{stdout}");
  stdout
}

#[test]
#[ignore = "integration"]
fn a_refused_reply_command_fails_the_chat_action() {
  let stdout = run_failing_chat(Model::ReplyRefused);
  assert!(stdout.contains("refused reply: "), "{stdout}");
}

#[test]
#[ignore = "integration"]
fn an_answer_in_the_turn_output_alone_fails_the_chat_action() {
  run_failing_chat(Model::PlainOutput);
}

#[test]
#[ignore = "integration"]
fn thinking_alone_fails_the_chat_action() {
  run_failing_chat(Model::ThinksOnly);
}

#[test]
fn the_stand_in_voice_provider_answers_the_gemini_setup() {
  // The provider itself, without a server: the test holds it to the protocol the voice backend speaks, so a broken
  // stand-in fails here instead of inside the slow server check.
  let port = start_voice_provider(false);
  let (mut socket, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}"))
    .expect("the stand-in accepts a connection");
  socket
    .send(Message::Text(r#"{"setup":{"model":"synthetic-voice"}}"#.into()))
    .expect("the setup sends");
  let reply = socket.read().expect("the setup reply");
  let reply_text = reply.to_text().expect("a text reply").to_string();
  assert!(reply_text.contains("setupComplete"), "{reply_text}");
  socket
    .send(Message::Text(r#"{"realtimeInput":{"activityStart":{}}}"#.into()))
    .expect("the audio start sends");
  let answer = socket.read().expect("the transcription");
  let answer_text = answer.to_text().expect("a text answer").to_string();
  assert!(answer_text.contains(TRANSCRIPT), "{answer_text}");
  let _ = socket.close(None);
  let _ = socket.flush();
}
