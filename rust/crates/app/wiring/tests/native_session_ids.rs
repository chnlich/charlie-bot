//! A resumed run of every backend type that can resume names the conversation it was attached to.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use charliebot_core::config::BackendOption;
use charliebot_services::backend::LaunchArgs;
use charliebot_services::{FeatureContext, test_home};
use charliebot_tasks::native_session::native_session_id;
use serde_json::{Value, json};
use serde_yaml::Mapping;
use tokio::runtime::Runtime;

const HELD: &str = "held-conversation";

/// What a resumed run of `backend_type` leaves: the lines of its raw log, and whether its events log alone names the
/// conversation. `None` for a type without a case.
fn resumed_output(backend_type: &str) -> Option<(Vec<Value>, bool)> {
  let claude = vec![json!({"type": "system", "subtype": "init", "session_id": HELD})];
  // An ACP `session/load` answer, which names no session id. Request 2 is the session request.
  let acp = vec![json!({"jsonrpc": "2.0", "id": 2, "result": {"modes": {}, "configOptions": []}})];
  Some(match backend_type {
    "cc-claude" | "cc-anthropic-compatible" | "cc-openai-compatible" => (claude, false),
    "codex" => (vec![json!({"type": "thread.started", "thread_id": HELD})], false),
    "gemini" => (vec![json!({"type": "init", "session_id": HELD})], false),
    "charlie-code" => (vec![json!({"type": "session", "session_id": HELD})], false),
    "antigravity" | "devin" => (acp, true),
    // The server backend emits the attach event itself, and its raw log has no line that names the conversation.
    "opencode" => (Vec::new(), true),
    _ => return None,
  })
}

/// The option fields that `backend_type` needs to build; without them its translator is not the backend's own.
fn option_fields(backend_type: &str) -> Mapping {
  let mut fields = Mapping::new();
  if ["charlie-code", "cc-openai-compatible", "cc-anthropic-compatible"].contains(&backend_type) {
    fields.insert("api_base".into(), "http://localhost:9".into());
  }
  if backend_type == "cc-anthropic-compatible" {
    fields.insert("context_window".into(), 200_000.into());
  }
  fields
}

/// Puts an empty stand-in of each backend CLI on `PATH`, so every type builds on a host that has none of them.
fn stub_backend_clis(dir: &Path) {
  for name in ["agy", "charlie-code", "claude", "codex", "devin", "gemini", "opencode"] {
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\n").expect("the stub writes");
    fs::set_permissions(&path, Permissions::from_mode(0o755)).expect("the stub is executable");
  }
  // SAFETY: this binary holds one test, which calls this before it starts any thread.
  unsafe { std::env::set_var("PATH", dir) };
}

#[test]
fn a_resumed_run_names_the_conversation_it_was_attached_to() {
  let home = tempfile::tempdir().expect("a temporary home is available");
  stub_backend_clis(home.path());
  Runtime::new().expect("the runtime starts").block_on(check_every_type(home.path()));
}

async fn check_every_type(home: &Path) {
  let hooks = charliebot_wiring::hooks().expect("the server's packages register");
  let features = test_home::features_over(home, hooks.clone());
  // The proxying Claude types read the server's access key when they build.
  fs::write(home.join("credentials.yaml"), "charliebot:\n  access_key: synthetic-access-key\n")
    .expect("the credentials write");
  let resumable: Vec<&str> = hooks
    .backend_type_names()
    .filter(|backend_type| hooks.resume_parts(backend_type, HELD).is_ok())
    .collect();
  assert!(!resumable.is_empty());
  for backend_type in resumable {
    let (raw, attach_only) = resumed_output(backend_type)
      .unwrap_or_else(|| panic!("add a resumed-run case for backend type {backend_type}"));
    let run_dir = home.join(format!("run-{backend_type}"));
    fs::create_dir_all(&run_dir).expect("the run directory is created");
    let raw_path = run_dir.join("raw.jsonl");
    let lines: String = raw.iter().map(|line| format!("{line}\n")).collect();
    fs::write(&raw_path, lines).expect("the raw log writes");
    if attach_only {
      let attached = json!({"type": "session_attached", "session_id": HELD});
      fs::write(run_dir.join("events.jsonl"), format!("{attached}\n")).expect("the events write");
    }
    let option = backend_option(backend_type);
    let cfg = features.config.get().expect("the synthetic config loads");
    if let Err(error) = hooks.build_backend(&option, &cfg, LaunchArgs::default()) {
      panic!("{backend_type} does not build: {error:#}");
    }
    let named = native_session_id(&features, &raw_path, &option).await.expect("the logs read");
    assert_eq!(named.as_deref(), Some(HELD), "{backend_type}");
  }
  check_reset_and_unattached(home, &features).await;
}

/// A reset conversation replaces the old one, whether the raw log or only the events log names the new one, and a run
/// that attached to none names none.
async fn check_reset_and_unattached(home: &Path, features: &FeatureContext) {
  let option = backend_option("codex");
  let attached = |id: &str| format!("{}\n", json!({"type": "session_attached", "session_id": id}));
  let started = format!("{}\n", json!({"type": "thread.started", "thread_id": "new"}));
  let cases = [
    ("raw names the new one", Some(started), Some(attached("old")), Some("new")),
    ("events alone name both", None, Some(attached("old") + &attached("new")), Some("new")),
    ("never attached", Some(String::new()), None, None),
  ];
  for (case, raw, events, expected) in cases {
    let run_dir = home.join(case);
    fs::create_dir_all(&run_dir).expect("the run directory is created");
    for (file, text) in [("raw.jsonl", raw), ("events.jsonl", events)] {
      if let Some(text) = text {
        fs::write(run_dir.join(file), text).expect("the log writes");
      }
    }
    let named = native_session_id(features, &run_dir.join("raw.jsonl"), &option)
      .await
      .expect("the logs read");
    assert_eq!(named.as_deref(), expected, "{case}");
  }
}

fn backend_option(backend_type: &str) -> BackendOption {
  BackendOption {
    id: backend_type.to_string(),
    label: backend_type.to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: backend_type.to_string(),
    type_fields: option_fields(backend_type),
    visible: true,
    manager_turns_only: false,
  }
}
