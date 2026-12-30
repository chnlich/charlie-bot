use std::fs;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_agents::cli_base::apply_proxy_env;
use charliebot_agents::one_shot_dir::one_shot_dir;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::kill::{KillGroupOnDrop, kill_process_group};
use charliebot_services::backend::Env;
use serde_json::{Map, Value, json};
use tempfile::{Builder, TempDir};
use tokio::sync::watch::{self, Receiver};

use crate::drivers::opencode::protocol::{self, error_text};
use crate::drivers::opencode::server::OpenCodeHost;
use charliebot_agents::transport::spawn::{SpawnSpec, spawn_one_shot};
use charliebot_core::home;
use charliebot_core::paths;
use charliebot_core::proc_status;
use charliebot_core::str_methods;
use nix::sys::signal::Signal;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

pub(super) struct OpenCodeOneShotRequest {
  pub(super) host: OpenCodeHost,
  pub(super) model: String,
  pub(super) proxy_url: Option<String>,
  pub(super) one_shot_context: Map<String, Value>,
  pub(super) cgroup_session_id: Option<String>,
  pub(super) cgroup_config: SessionCgroupConfig,
  pub(super) base_env: Env,
  pub(super) prompt: String,
  pub(super) system: String,
  pub(super) timeout: Option<Duration>,
}

/// The one-shot XDG root, a temporary directory named `charliebot-opencode-oneshot-*`. Removing it is the Drop of the
/// returned TempDir.
pub(super) fn oneshot_root() -> anyhow::Result<TempDir> {
  Ok(Builder::new().prefix("charliebot-opencode-oneshot-").tempdir()?)
}

pub(super) async fn run_one_shot(request: OpenCodeOneShotRequest) -> anyhow::Result<String> {
  let OpenCodeOneShotRequest {
    host,
    model,
    proxy_url,
    one_shot_context,
    cgroup_session_id,
    cgroup_config,
    base_env,
    prompt,
    system,
    timeout,
  } = request;
  if !host.program.program.is_file() {
    bail!("opencode 2.0 binary not found at {}", host.program.display.display());
  }
  let framed = charliebot_agents::one_shot::frame_system_prompt(&system, &prompt);
  let root = oneshot_root()?;
  let prompt_file = root.path().join("launch-prompt.md");
  fs::write(&prompt_file, framed)
    .with_context(|| format!("writing the opencode prompt file {}", prompt_file.display()))?;
  let mut env = base_env;
  env.extend(host.extra_env.clone());
  env.insert(
    paths::XDG_DATA_HOME_ENV.to_string(),
    root.path().join(home::OPENCODE_XDG_DATA_DIR_NAME).display().to_string(),
  );
  env.insert(
    protocol::XDG_STATE_HOME_VAR.to_string(),
    root.path().join(home::OPENCODE_XDG_STATE_DIR_NAME).display().to_string(),
  );
  env
    .insert(paths::XDG_CACHE_HOME_ENV.to_string(), root.path().join("cache").display().to_string());
  let mut config = json!({"permission": {"*": "deny"}});
  config.as_object_mut().expect("the one-shot config is a JSON object").extend(one_shot_context);
  env.insert(protocol::CONFIG_CONTENT_VAR.to_string(), config.to_string());
  if let Some(proxy_url) = &proxy_url {
    apply_proxy_env(&mut env, proxy_url);
  }
  let mut args = host.program.args.clone();
  args.push("run".into());
  args.push("--standalone".into());
  args.push("--format".into());
  args.push("json".into());
  args.push("--file".into());
  args.push(prompt_file.to_string_lossy().into_owned().into());
  args.push("-m".into());
  args.push(model.into());
  args.push("--".into());
  args.push("Follow the task prompt in the attached file.".into());
  // The one-shot starts in an empty directory, so opencode reads no project rule file of the caller's directory.
  let work_dir = one_shot_dir()?;
  let spec = SpawnSpec::new(
    host.program.program.as_os_str(),
    args,
    Some(work_dir.path().to_path_buf()),
    env.into_iter().map(|(key, value)| (key.into(), value.into())).collect(),
    cgroup_session_id,
    cgroup_config,
  );
  let mut spawned =
    spawn_one_shot(&spec, Some(Signal::SIGKILL)).await.context("spawning the opencode one-shot")?;
  let pid = spawned.child.id().context("opencode one-shot did not expose its process id")?;
  let mut kill_on_cancel = KillGroupOnDrop::new(pid);
  let stdout = spawned.child.stdout.take().context("opencode one-shot stdout was not piped")?;
  let stderr = spawned.child.stderr.take().context("opencode one-shot stderr was not piped")?;
  let (exit_tx, mut exit_rx) = watch::channel(None);
  let mut child = spawned.child;
  tokio::spawn(async move {
    let code = child
      .wait()
      .await
      .map(|status| proc_status::code_of(status).expect("an exit status has a code or signal"))
      .map_err(|error| error.to_string());
    let _ = exit_tx.send(Some(code));
  });
  let stderr_task = tokio::spawn(async move {
    let mut stderr = stderr;
    let mut bytes = Vec::new();
    stderr.read_to_end(&mut bytes).await.map(|_| bytes)
  });
  let collect = collect_one_shot(stdout);
  let collect_result = match timeout {
    Some(limit) => match tokio::time::timeout(limit, collect).await {
      Ok(result) => result,
      Err(error) => {
        kill_process_group(pid, Signal::SIGKILL);
        Err(anyhow::Error::from(error))
      }
    },
    None => collect.await,
  };
  if collect_result.is_err() && exit_rx.borrow().is_none() {
    kill_process_group(pid, Signal::SIGKILL);
  }
  let exit_result = wait_child_exit(&mut exit_rx).await;
  kill_on_cancel.disarm();
  let stderr_result = stderr_task.await.context("waiting for opencode one-shot stderr reader")?;
  drop(root);
  let text = collect_result?;
  exit_result?;
  stderr_result?;
  Ok(text)
}

pub(crate) async fn collect_one_shot(stdout: impl AsyncRead + Unpin) -> anyhow::Result<String> {
  let mut reader = BufReader::new(stdout);
  let mut line = Vec::new();
  let mut parts = Vec::new();
  let mut error = None;
  loop {
    line.clear();
    if reader.read_until(b'\n', &mut line).await? == 0 {
      break;
    }
    let Some(event) = charliebot_agents::transport::spawn::parse_backend_line(&line) else {
      continue;
    };
    match event.get("type").and_then(Value::as_str) {
      Some("error") => {
        error = Some(format!("opencode run failed: {}", error_text(event.get("error"))))
      }
      Some("text") => parts.push(
        event
          .pointer("/part/text")
          .and_then(Value::as_str)
          .context("opencode text event has no part.text")?
          .to_string(),
      ),
      // A step boundary carries no answer text, and the one-shot reads no token usage from it.
      Some("step_start") => {}
      Some("step_finish") => {}
      // The one-shot denies every tool in its config, so no tool output joins the answer.
      Some("tool_use") => {}
      Some("tool") => {}
      // Reasoning parts hold the model's thinking, and the answer is the text parts alone.
      Some("reasoning") => {}
      // A wait notice lists the background jobs that the run waits for, with no answer text.
      Some("background_wait") => {}
      // A retried attempt sends its answer text in later events, so the retry notice carries none.
      Some("retry") => {}
      // An unnamed type fails the run: it may carry answer text, and folding past it would return a partial answer.
      other => bail!(
        "opencode run emitted an event type that the one-shot fold does not name: {}",
        other.unwrap_or("<missing>")
      ),
    }
    if error.is_some() {
      break;
    }
  }
  if let Some(error) = error {
    bail!(error);
  }
  Ok(str_methods::strip(&parts.concat()).to_string())
}

async fn wait_child_exit(exit: &mut Receiver<Option<Result<i32, String>>>) -> anyhow::Result<i32> {
  loop {
    if let Some(code) = exit.borrow().clone() {
      return code.map_err(anyhow::Error::msg);
    }
    exit.changed().await.context("opencode one-shot exit channel closed")?;
  }
}

#[test]
fn oneshot_root_uses_the_prefix_and_is_removed_on_drop() {
  let root = oneshot_root().expect("creating the opencode one-shot root");
  let name = root
    .path()
    .file_name()
    .and_then(|n| n.to_str())
    .expect("one-shot root has a file name")
    .to_string();
  assert!(
    name.starts_with("charliebot-opencode-oneshot-"),
    "unexpected one-shot root name: {name}"
  );
  let path = root.path().to_path_buf();
  assert!(path.exists());
  drop(root);
  assert!(!path.exists(), "one-shot root survived its drop: {}", path.display());
}
