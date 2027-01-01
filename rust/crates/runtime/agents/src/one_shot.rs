//! Tool-capable single-prompt agent execution.

use std::fmt::{Display, Formatter};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_core::event_types;
use charliebot_services::StartupStop;
use charliebot_services::backend::Env;
use charliebot_services::child_env::AgentBaseEnvironment;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::time;

use crate::backend_types::BuiltBackend;
use crate::launch_loop::ChildEnvPolicy;
use crate::runner::{AgentRunner, EventFn, RunRequest};
use crate::start_gate::StartRefusedByStop;
use crate::transport::cgroup::SessionCgroupConfig;

/// The final answer of one run of a built backend with `base_env` in a temporary working directory. The run starts
/// no agent process once `startup_stop` has begun.
pub async fn agent_one_shot_text(
  mut built: BuiltBackend,
  base_env: &Env,
  prompt: &str,
  system_prompt: &str,
  timeout: Option<Duration>,
  startup_stop: &StartupStop,
) -> anyhow::Result<String> {
  built.launch.instructions_file = None;
  built.launch.instructions_content = None;
  let cwd = crate::one_shot_dir::one_shot_dir()?;
  let result = FinalResult::default();
  let runner = AgentRunner::new(&built.backend_type, built.backend, built.launch.clone());
  let mut request = RunRequest::new(
    frame_system_prompt(system_prompt, prompt),
    cwd.path().to_path_buf(),
    AgentBaseEnvironment { values: base_env.clone() },
    SessionCgroupConfig::disabled(),
    built.registry,
  );
  request.child_env_policy = ChildEnvPolicy::Inherited;
  request.on_event = result.on_event();
  request.refuse_start_after(startup_stop.clone());
  let outcome = match timeout {
    Some(limit) => match time::timeout(limit, runner.run(request)).await {
      Ok(run) => run.context("running tool-capable one-shot backend")?,
      Err(error) => {
        runner.terminate().await.context("terminating timed-out one-shot backend")?;
        return Err(error.into());
      }
    },
    None => runner.run(request).await.context("running tool-capable one-shot backend")?,
  };
  if let Some(exit_code) = outcome.exit_code.filter(|exit_code| *exit_code != 0) {
    match result.text() {
      Ok(text) => {
        bail!("tool-capable one-shot backend exited with code {exit_code}; result: {text}")
      }
      Err(error) => bail!("tool-capable one-shot backend exited with code {exit_code}: {error:#}"),
    }
  }
  result.text()
}

/// Why one native, tool-less one-shot produced no answer.
#[derive(Debug)]
pub struct NativeOneShotError {
  message: String,
  timed_out: bool,
}

impl NativeOneShotError {
  pub(crate) fn other(message: impl Into<String>) -> NativeOneShotError {
    NativeOneShotError { message: message.into(), timed_out: false }
  }

  fn timeout(message: impl Into<String>) -> NativeOneShotError {
    NativeOneShotError { message: message.into(), timed_out: true }
  }

  /// Whether the caller's cap ended the call.
  pub fn timed_out(&self) -> bool {
    self.timed_out
  }
}

impl Display for NativeOneShotError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for NativeOneShotError {}

/// The one tool-less call: a backend's native one-shot under `timeout`. It starts no tools. A backend without the native
/// path is an error, never a fallback to the tool-capable one-shot.
pub async fn native_one_shot_text(
  mut built: BuiltBackend,
  base_env: &Env,
  prompt: &str,
  system: &str,
  timeout: Duration,
) -> Result<String, NativeOneShotError> {
  let Some(call) = built.backend.one_shot_text(base_env, prompt, system, Some(timeout)) else {
    return Err(NativeOneShotError::other("the backend has no native one-shot path"));
  };
  match time::timeout(timeout, call).await {
    Ok(Ok(answer)) => Ok(answer),
    Ok(Err(error)) => Err(NativeOneShotError::other(format!("{error:#}"))),
    Err(error) => {
      Err(NativeOneShotError::timeout(format!("the call timed out after {timeout:?}: {error}")))
    }
  }
}

/// The final answer of a run: the `result` text of its first result event. Each backend's translator writes its final
/// answer into that event, and Claude Code writes it there itself, so the assistant text before it is never joined.
/// The message of the run's latest error event before that result is kept beside it: a failed turn's result event
/// often carries no text, and the error event is where the provider states its refusal. Cloning shares the collector,
/// so the event callback and the reader see the same result.
#[derive(Clone, Default)]
pub struct FinalResult {
  state: Arc<Mutex<FinalResultState>>,
}

/// What the run's events have said so far.
#[derive(Default)]
struct FinalResultState {
  /// The first result event of the run, or `None` before one arrives.
  result_event: Option<Value>,
  /// The message of the run's latest error event before its result event, or `None` before one arrives.
  error_message: Option<String>,
}

impl FinalResult {
  /// The event callback a run feeds its translated events to.
  pub fn on_event(&self) -> EventFn {
    let state = Arc::clone(&self.state);
    Arc::new(move |event: Value| -> BoxFuture<'static, anyhow::Result<()>> {
      let state = Arc::clone(&state);
      Box::pin(async move {
        let mut state = state.lock().expect("final result lock is not poisoned");
        match event.get("type").and_then(Value::as_str) {
          Some(event_types::RESULT) => {
            state.result_event.get_or_insert(event);
          }
          Some(event_types::ERROR) if state.result_event.is_none() => {
            if let Some(message) = event.get("message").and_then(Value::as_str)
              && !message.trim().is_empty()
            {
              state.error_message = Some(message.trim().to_string());
            }
          }
          _ => {}
        }
        Ok(())
      })
    })
  }

  /// The final answer, trimmed. It is empty when the result event's text is empty, which each caller judges. Fails when
  /// the run emitted no result event or the result event carries no text. An error result fails with its own text, or
  /// with the run's error event message when its text is empty or absent.
  pub fn text(&self) -> anyhow::Result<String> {
    let state = self.state.lock().expect("final result lock is not poisoned");
    let Some(event) = state.result_event.as_ref() else {
      bail!("the run ended without a final result event");
    };
    if event.get(event_types::IS_ERROR).and_then(Value::as_bool) == Some(true) {
      let result_text =
        event.get("result").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
      match (result_text, state.error_message.as_deref()) {
        (Some(text), _) => bail!("the final result event is an error result: {text}"),
        (None, Some(message)) => bail!(
          "the final result event is an error result with no text; the run's error event reports: {message}"
        ),
        (None, None) => bail!("the final result event is an error result with no text"),
      }
    }
    match event.get("result").and_then(Value::as_str) {
      Some(text) => Ok(text.trim().to_string()),
      None => bail!("the final result event carries no text"),
    }
  }
}

/// The backend's one-shot text: its CLI-native one-shot when the backend has one, else the tool-capable
/// [`agent_one_shot_text`]. Once `startup_stop` has begun, it fails with `StartRefusedByStop` before either path starts
/// an agent process.
pub async fn one_shot_text(
  mut built: BuiltBackend,
  base_env: &Env,
  prompt: &str,
  system_prompt: &str,
  timeout: Option<Duration>,
  startup_stop: &StartupStop,
) -> anyhow::Result<String> {
  if startup_stop.is_cancelled() {
    return Err(StartRefusedByStop.into());
  }
  if let Some(native) = built.backend.one_shot_text(base_env, prompt, system_prompt, timeout) {
    return native.await;
  }
  agent_one_shot_text(built, base_env, prompt, system_prompt, timeout, startup_stop).await
}

pub fn frame_system_prompt(system_prompt: &str, prompt: &str) -> String {
  format!("<system-instructions>\n{system_prompt}\n</system-instructions>\n\n{prompt}")
}

pub fn assistant_text(event: &Value) -> String {
  let Some(blocks) =
    event.get("message").and_then(|message| message.get("content")).and_then(Value::as_array)
  else {
    return String::new();
  };
  blocks
    .iter()
    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
    .filter_map(|block| block.get("text").and_then(Value::as_str))
    .collect()
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;
  use std::fs;
  use std::path::{Path, PathBuf};

  use charliebot_services::RuntimeHooks;
  use charliebot_services::backend::{
    AgentBackend, Env, LaunchArgs, MemberFailure, Translate, TransportKind,
  };
  use charliebot_store::metadata::UtcDateTime;
  use serde_json::json;

  pub(crate) struct ScriptedBackend {
    pub(crate) script: String,
    pub(crate) native_answer: Option<String>,
    /// The transport directory the runner handed to `prepare_transport`.
    pub(crate) seen_log_dir: Arc<Mutex<Option<PathBuf>>>,
  }

  impl AgentBackend for ScriptedBackend {
    fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
      None
    }

    fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()> {
      *self.seen_log_dir.lock().expect("seen log dir lock is not poisoned") =
        Some(log_dir.to_path_buf());
      Ok(())
    }

    fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
      Ok(vec!["/bin/sh".to_string(), "-c".to_string(), self.script.clone()])
    }

    fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
      Ok(env)
    }

    fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
      None
    }

    fn translator(&self) -> Box<dyn Translate> {
      Box::new(IdentityTranslate)
    }

    fn transport(&self) -> TransportKind {
      TransportKind::RawLog
    }

    fn one_shot_text<'a>(
      &'a mut self,
      _base_env: &'a Env,
      _prompt: &'a str,
      _system: &'a str,
      _timeout: Option<Duration>,
    ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
      let answer = self.native_answer.clone()?;
      Some(Box::pin(async move { Ok(answer) }))
    }
  }

  struct IdentityTranslate;

  impl Translate for IdentityTranslate {
    fn translate(&mut self, event: Value) -> anyhow::Result<Vec<Value>> {
      Ok(vec![event])
    }
  }

  #[test]
  fn assistant_text_reads_text_blocks_only() {
    assert_eq!(
      assistant_text(
        &json!({"message":{"content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"visible"}]}})
      ),
      "visible"
    );
    assert_eq!(
      frame_system_prompt("system", "user"),
      "<system-instructions>\nsystem\n</system-instructions>\n\nuser"
    );
  }

  /// The answer is the first result event's text, trimmed. Assistant text is never the answer. A run with no result
  /// event, or a result event with no text field, fails by name; an empty text is the answer's own.
  #[tokio::test]
  async fn final_result_is_the_first_result_text_and_names_a_run_without_one() {
    let final_result = FinalResult::default();
    let on_event = final_result.on_event();
    let no_result = final_result.text().unwrap_err().to_string();
    assert!(no_result.contains("without a final result event"), "{no_result}");

    on_event(
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"intermediate"}]}}),
    )
    .await
    .unwrap();
    assert!(final_result.text().unwrap_err().to_string().contains("without a final result event"));

    on_event(json!({"type":"result","result":"  final answer \n"})).await.unwrap();
    on_event(json!({"type":"result","result":"second result"})).await.unwrap();
    assert_eq!(final_result.text().unwrap(), "final answer");

    let empty = FinalResult::default();
    empty.on_event()(json!({"type":"result","result":"   "})).await.unwrap();
    assert_eq!(empty.text().unwrap(), "");

    let textless = FinalResult::default();
    textless.on_event()(json!({"type":"result","usage":{}})).await.unwrap();
    let message = textless.text().unwrap_err().to_string();
    assert!(message.contains("carries no text"), "{message}");

    let error_result = FinalResult::default();
    let original_text = "Individual quota reached. Please upgrade your subscription.";
    error_result.on_event()(json!({"type":"result","is_error":true,"result":original_text}))
      .await
      .unwrap();
    let message = error_result.text().unwrap_err().to_string();
    assert!(message.contains(original_text), "{message}");

    let error_without_text = FinalResult::default();
    error_without_text.on_event()(json!({"type":"result","is_error":true})).await.unwrap();
    let message = error_without_text.text().unwrap_err().to_string();
    assert!(message.contains("error result with no text"), "{message}");

    let explicit_success = FinalResult::default();
    explicit_success.on_event()(json!({"type":"result","is_error":false,"result":"answer"}))
      .await
      .unwrap();
    assert_eq!(explicit_success.text().unwrap(), "answer");
  }

  /// A failed turn's error result often carries no text: the provider's refusal is the error event before it, so the
  /// failure names that event's message. The callers' refusal classification then reads the provider's reason, and a
  /// reset the message states sets the hold's end. An error result with its own text keeps it, and a success stays
  /// the answer whatever error event came before.
  #[tokio::test]
  async fn an_error_result_without_text_reports_the_error_event_message() {
    let now = UtcDateTime::parse("2026-01-01T00:00:00Z").expect("fixed time parses");

    let failed = FinalResult::default();
    failed.on_event()(json!({
      "type": "error",
      "message": "⚠ Your AI credits balance is too low to continue.",
      "content": "⚠ Your AI credits balance is too low to continue."
    }))
    .await
    .unwrap();
    failed.on_event()(json!({"type":"result","is_error":true,"result":""})).await.unwrap();
    let message = failed.text().unwrap_err().to_string();
    assert!(message.contains("credits balance is too low"), "{message}");
    let refusal = crate::provider_refusal::classify(&message, None, now);
    assert_eq!(refusal.failure, MemberFailure::Quota);
    assert_eq!(refusal.resets_at, None);

    let reset = FinalResult::default();
    reset.on_event()(json!({
      "type": "error",
      "message": "Individual quota reached. Resets in 110h5m41s."
    }))
    .await
    .unwrap();
    reset.on_event()(json!({"type":"result","is_error":true})).await.unwrap();
    let message = reset.text().unwrap_err().to_string();
    let refusal = crate::provider_refusal::classify(&message, None, now);
    assert_eq!(refusal.failure, MemberFailure::Quota);
    assert_eq!(
      refusal.resets_at,
      Some(UtcDateTime::parse("2026-01-05T14:05:41Z").expect("fixed time parses"))
    );

    let own_text = FinalResult::default();
    own_text.on_event()(json!({"type":"error","message":"error event text"})).await.unwrap();
    own_text.on_event()(json!({"type":"result","is_error":true,"result":"result text"}))
      .await
      .unwrap();
    let message = own_text.text().unwrap_err().to_string();
    assert!(message.contains("result text"), "{message}");
    assert!(!message.contains("error event text"), "{message}");

    let recovered = FinalResult::default();
    recovered.on_event()(json!({"type":"error","message":"quota exhausted"})).await.unwrap();
    recovered.on_event()(json!({"type":"result","result":"answer"})).await.unwrap();
    assert_eq!(recovered.text().unwrap(), "answer");

    let bare = FinalResult::default();
    bare.on_event()(json!({"type":"result","is_error":true,"result":""})).await.unwrap();
    assert!(bare.text().unwrap_err().to_string().contains("error result with no text"));
  }

  /// A one-shot whose turn fails with an error event and an empty error result fails with the error event's message,
  /// so the callers' refusal classification reads the provider's reason.
  #[tokio::test]
  async fn agent_one_shot_text_fails_with_the_error_event_of_a_failed_turn() {
    let root = tempfile::tempdir().unwrap();
    let script = concat!(
      "cat <<'EVENTS'\n",
      "{\"type\":\"error\",\"message\":\"⚠ Your AI credits balance is too low to continue.\",\"content\":\"⚠ Your AI credits balance is too low to continue.\"}\n",
      "{\"type\":\"result\",\"result\":\"\",\"is_error\":true}\n",
      "EVENTS\n"
    )
    .to_string();
    let built = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script,
        native_answer: None,
        seen_log_dir: Arc::new(Mutex::new(None)),
      }),
      launch: LaunchArgs::default(),
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };
    let base_env = crate::gh_wrapper::stub_environment(root.path(), "/bin:/usr/bin");

    let error =
      agent_one_shot_text(built, &base_env, "prompt", "system", None, &StartupStop::default())
        .await
        .expect_err("a failed turn is a failed one-shot");
    let message = format!("{error:#}");
    assert!(message.contains("credits balance is too low"), "{message}");
    let refusal = crate::provider_refusal::classify(&message, None, UtcDateTime::now());
    assert_eq!(refusal.failure, MemberFailure::Quota);
  }

  #[tokio::test]
  async fn agent_one_shot_text_answers_with_the_result_text() {
    let root = tempfile::tempdir().unwrap();
    let instructions_file = root.path().join("instructions.md");
    let script = concat!(
      "cat <<'EVENTS'\n",
      "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"intermediate\"}]}}\n",
      "{\"type\":\"result\",\"result\":\"answer\",\"usage\":{}}\n",
      "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ignored\"}]}}\n",
      "EVENTS\n"
    )
    .to_string();
    // The script records its working directory so the test can check the one-shot cwd removal.
    let record = root.path().join("cwd.txt");
    let script = format!("pwd > {};\n{}", record.display(), script);
    let seen_log_dir = Arc::new(Mutex::new(None));
    let built = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script,
        native_answer: None,
        seen_log_dir: Arc::clone(&seen_log_dir),
      }),
      launch: LaunchArgs {
        instructions_content: Some("must not be written".to_string()),
        instructions_file: Some(instructions_file.clone()),
        extra_flags: Vec::new(),
        buffer_limit: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: serde_json::Map::new(),
        manager_turn: false,
      },
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };

    let agent_path = "/synthetic/agent-entry-points:/synthetic/system-bin:/bin:/usr/bin";
    let mut base_env = crate::gh_wrapper::stub_environment(root.path(), agent_path);
    base_env.insert("PYDANTIC_DISABLE_PLUGINS".to_string(), "__all__".to_string());
    let answer =
      agent_one_shot_text(built, &base_env, "prompt", "system", None, &StartupStop::default())
        .await
        .unwrap();

    assert_eq!(answer, "answer");
    assert!(!instructions_file.exists());

    // The run's throwaway transport dir (`charliebot-run-*`) and the
    // one-shot cwd (`charliebot-oneshot-*`) are both gone once the call returns.
    let log_dir = seen_log_dir
      .lock()
      .expect("seen log dir lock is not poisoned")
      .clone()
      .expect("prepare_transport did not observe the run's log dir");
    assert!(
      log_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .starts_with("charliebot-run-"),
      "unexpected run log dir name: {}",
      log_dir.display()
    );
    assert!(!log_dir.exists(), "run log dir survived the run: {}", log_dir.display());
    let cwd = fs::read_to_string(&record).unwrap();
    let cwd = cwd.trim();
    assert!(
      cwd.rsplit('/').next().unwrap().starts_with("charliebot-oneshot-"),
      "unexpected one-shot cwd: {cwd}"
    );
    assert!(!Path::new(cwd).exists(), "one-shot cwd survived the call: {cwd}");
  }

  #[tokio::test]
  async fn agent_one_shot_text_rejects_nonzero_exit_with_result_text() {
    let root = tempfile::tempdir().unwrap();
    let script = concat!(
      "cat <<'EVENTS'\n",
      "{\"type\":\"result\",\"result\":\"Individual quota reached\"}\n",
      "EVENTS\n",
      "exit 7\n"
    )
    .to_string();
    let built = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script,
        native_answer: None,
        seen_log_dir: Arc::new(Mutex::new(None)),
      }),
      launch: LaunchArgs::default(),
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };
    let base_env = crate::gh_wrapper::stub_environment(root.path(), "/bin:/usr/bin");

    let error =
      agent_one_shot_text(built, &base_env, "prompt", "system", None, &StartupStop::default())
        .await
        .expect_err("a nonzero process exit is a failed one-shot");
    let message = format!("{error:#}");
    assert!(message.contains("code 7"), "{message}");
    assert!(message.contains("Individual quota reached"), "{message}");
  }

  #[tokio::test]
  async fn dispatcher_takes_the_native_one_shot_and_falls_back_to_the_tool_capable_one() {
    let root = tempfile::tempdir().unwrap();
    let base_env = crate::gh_wrapper::stub_environment(root.path(), "/bin:/usr/bin");
    let native = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script: "exit 1".to_string(),
        native_answer: Some("native".to_string()),
        seen_log_dir: Arc::new(Mutex::new(None)),
      }),
      launch: LaunchArgs::default(),
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };
    let startup_stop = StartupStop::default();
    assert_eq!(
      one_shot_text(native, &base_env, "prompt", "system", None, &startup_stop).await.unwrap(),
      "native"
    );

    let script = "printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"tool-capable\"}]}}' '{\"type\":\"result\",\"result\":\"tool-capable\"}'";
    let tool_capable = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script: script.to_string(),
        native_answer: None,
        seen_log_dir: Arc::new(Mutex::new(None)),
      }),
      launch: LaunchArgs::default(),
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };
    assert_eq!(
      one_shot_text(tool_capable, &base_env, "prompt", "system", None, &startup_stop)
        .await
        .unwrap(),
      "tool-capable"
    );
  }

  /// Once the stop began, a one-shot starts no agent process on either path. The tool-capable script creates a marker
  /// first, so the marker's absence shows that no process started.
  #[tokio::test]
  async fn a_one_shot_after_the_stop_began_starts_no_agent() {
    let root = tempfile::tempdir().unwrap();
    let base_env = crate::gh_wrapper::stub_environment(root.path(), "/bin:/usr/bin");
    let marker = root.path().join("started");
    let startup_stop = StartupStop::default();
    startup_stop.cancel();

    let tool_capable = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script: format!(
          "touch {}\n{}",
          marker.display(),
          "printf '%s\\n' '{\"type\":\"result\",\"result\":\"late\"}'"
        ),
        native_answer: None,
        seen_log_dir: Arc::new(Mutex::new(None)),
      }),
      launch: LaunchArgs::default(),
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };
    let error =
      agent_one_shot_text(tool_capable, &base_env, "prompt", "system", None, &startup_stop)
        .await
        .expect_err("a one-shot after the stop began is refused");
    assert!(error.downcast_ref::<StartRefusedByStop>().is_some(), "{error:#}");
    assert!(!marker.exists(), "the refused one-shot started its agent process");

    let native = BuiltBackend {
      backend: Box::new(ScriptedBackend {
        script: "exit 1".to_string(),
        native_answer: Some("native".to_string()),
        seen_log_dir: Arc::new(Mutex::new(None)),
      }),
      launch: LaunchArgs::default(),
      backend_type: "scripted".to_string(),
      registry: Arc::new(RuntimeHooks::new()),
    };
    let error = one_shot_text(native, &base_env, "prompt", "system", None, &startup_stop)
      .await
      .expect_err("the native one-shot after the stop began is refused");
    assert!(error.downcast_ref::<StartRefusedByStop>().is_some(), "{error:#}");
  }
}
