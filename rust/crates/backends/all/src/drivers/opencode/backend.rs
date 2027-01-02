//! The opencode session protocol.

mod one_shot;
mod translator;

#[cfg(test)]
pub(crate) use self::one_shot::collect_one_shot;
use self::one_shot::{OpenCodeOneShotRequest, run_one_shot};
pub use self::translator::OpenCodeTranslator;
use self::translator::TurnTerminal;

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::fs;
use std::future::Future;
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::text_repr::value_str;
use charliebot_services::backend::{
  AGENTS_INSTRUCTIONS_FILE_NAME, AgentBackend, BackendFactory, BackendLifecycle, Env, LaunchArgs,
  ServeProcessSpec, ServeTransport, ServeTurn, ServeTurnArgs, ServeTurnResult, Translate,
  TransportKind,
};
use futures_util::future::BoxFuture;
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value, json};
use tokio::sync::watch::Receiver;
use uuid::Uuid;

use super::options::{OpenCodeOption, model_overrides_config};
use super::protocol::{self, reject_permission};
use super::relay::{self, TurnRecord};
use super::server::{OpenCodeHost, OpenCodeServer, OpenCodeServerPool, Turn};
use charliebot_agents::cli_base::{apply_proxy_env, image_mime};
use charliebot_agents::event_builders;
use charliebot_agents::runner::EventFn;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::follow;
use charliebot_core::cgroup::{SESSION_CGROUP_ENV, SESSION_CGROUP_OOM_SCORE_ADJ};

const RUN_PLAN_MARKER: &str = "__charliebot_opencode_run__=";

static RUN_PLANS: OnceLock<Mutex<HashMap<String, Arc<OpenCodeRunPlan>>>> = OnceLock::new();

/// The opencode backend type of one launch.
pub struct OpenCodeBackend {
  model: String,
  proxy_url: Option<String>,
  /// The `providers` keys of this option's context limit and request-body fields, which the one-shot config carries.
  one_shot_context: Map<String, Value>,
  host: OpenCodeHost,
  pool: Arc<OpenCodeServerPool>,
  launch: LaunchArgs,
  cgroup_config: SessionCgroupConfig,
  recovered_model: Option<String>,
  recovered_model_limit: Option<Map<String, Value>>,
}

impl OpenCodeBackend {
  pub fn new(
    model: String,
    option: OpenCodeOption,
    one_shot_context: Map<String, Value>,
    host: OpenCodeHost,
    pool: Arc<OpenCodeServerPool>,
    launch: LaunchArgs,
    cgroup_config: SessionCgroupConfig,
  ) -> Self {
    Self {
      model,
      proxy_url: option.proxy_url,
      one_shot_context,
      host,
      pool,
      launch,
      cgroup_config,
      recovered_model: None,
      recovered_model_limit: None,
    }
  }

  fn run_plan(&self) -> Arc<OpenCodeRunPlan> {
    Arc::new(OpenCodeRunPlan {
      model: self.model.clone(),
      proxy_url: self.proxy_url.clone(),
      host: self.host.clone(),
      pool: Arc::clone(&self.pool),
      instructions_content: self.launch.instructions_content.clone(),
      instructions_file: self.launch.instructions_file.clone(),
      resume_session_id: self
        .launch
        .resume_session_id
        .as_ref()
        .filter(|id| !id.is_empty())
        .cloned(),
    })
  }

  async fn run_one_shot(
    &self,
    base_env: &Env,
    prompt: &str,
    system: &str,
    timeout: Option<Duration>,
  ) -> anyhow::Result<String> {
    run_one_shot(OpenCodeOneShotRequest {
      host: self.host.clone(),
      model: self.model.clone(),
      proxy_url: self.proxy_url.clone(),
      one_shot_context: self.one_shot_context.clone(),
      cgroup_session_id: self.launch.cgroup_session_id.clone(),
      cgroup_config: self.cgroup_config.clone(),
      base_env: base_env.clone(),
      prompt: prompt.to_string(),
      system: system.to_string(),
      timeout,
    })
    .await
  }
}

impl AgentBackend for OpenCodeBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    Some((AGENTS_INSTRUCTIONS_FILE_NAME, "opencode_wrote_agents_md"))
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    let id = Uuid::new_v4().simple().to_string();
    RUN_PLANS
      .get_or_init(|| Mutex::new(HashMap::new()))
      .lock()
      .expect("opencode run plan map is not poisoned")
      .insert(id.clone(), self.run_plan());
    let executable = std::env::current_exe()?;
    Ok(vec![
      executable.to_string_lossy().into_owned(),
      relay::RELAY_ARG.to_string(),
      format!("{RUN_PLAN_MARKER}{id}"),
    ])
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(OpenCodeTranslator::with_model_limit(
      self.recovered_model.clone().unwrap_or_else(|| self.model.clone()),
      self.recovered_model_limit.clone(),
    ))
  }

  fn transport(&self) -> TransportKind {
    TransportKind::Serve
  }

  fn one_shot_text<'a>(
    &'a mut self,
    base_env: &'a Env,
    prompt: &'a str,
    system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    Some(Box::pin(self.run_one_shot(base_env, prompt, system, timeout)))
  }
}

/// The OpenCode factory.
pub struct OpenCodeFactory {
  host: OpenCodeHost,
  pool: Arc<OpenCodeServerPool>,
}

impl OpenCodeFactory {
  pub fn new(host: OpenCodeHost, pool: Arc<OpenCodeServerPool>) -> Self {
    Self { host, pool }
  }
}

impl BackendFactory for OpenCodeFactory {
  fn one_shot_is_tool_less(&self) -> bool {
    true
  }

  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("the opencode backend type needs its backends.options entry")?;
    let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
    let fields = OpenCodeOption::from_fields(&option.type_fields).map_err(anyhow::Error::msg)?;
    let one_shot_context = model_overrides_config(std::slice::from_ref(option))?;
    self.pool.record_options(&cfg.backends.options);
    self.pool.adopt_existing()?;
    let recovered_turn = match launch.log_dir.as_deref() {
      Some(directory) => relay::read_turn_record(directory)?,
      None => None,
    };
    let mut backend = OpenCodeBackend::new(
      model,
      fields,
      one_shot_context,
      self.host.clone(),
      Arc::clone(&self.pool),
      launch,
      SessionCgroupConfig::from_config(cfg),
    );
    if let Some(turn) = recovered_turn {
      backend.recovered_model = Some(turn.model);
      backend.recovered_model_limit = turn.model_limit;
    }
    Ok(Box::new(backend))
  }
}

/// The immutable launch settings carried from the factory into the Serve transport.
pub(crate) struct OpenCodeRunPlan {
  model: String,
  proxy_url: Option<String>,
  host: OpenCodeHost,
  pool: Arc<OpenCodeServerPool>,
  instructions_content: Option<String>,
  instructions_file: Option<PathBuf>,
  resume_session_id: Option<String>,
}

pub(crate) fn take_run_plan(command: &[String]) -> anyhow::Result<Arc<OpenCodeRunPlan>> {
  let marker = command.get(2).context("the opencode serve command has no run plan")?;
  let id = marker
    .strip_prefix(RUN_PLAN_MARKER)
    .context("the opencode serve command has an invalid run plan")?;
  RUN_PLANS
    .get_or_init(|| Mutex::new(HashMap::new()))
    .lock()
    .expect("opencode run plan map is not poisoned")
    .remove(id)
    .context("the opencode serve run plan was not registered")
}

/// The opencode lifecycle: each of its processes serves one turn over the shared server (`TransportKind::Serve`).
pub(crate) struct OpenCodeLifecycle;

impl BackendLifecycle for OpenCodeLifecycle {
  fn serve_transport(&self) -> Option<Arc<dyn ServeTransport>> {
    Some(Arc::new(OpenCodeServe))
  }
}

/// The opencode serve transport: the run plan that `build_command` registered, and the server's table of live turns.
struct OpenCodeServe;

impl ServeTransport for OpenCodeServe {
  fn take_turn(&self, command: &[String]) -> anyhow::Result<Box<dyn ServeTurn>> {
    Ok(Box::new(OpenCodeTurn { plan: take_run_plan(command)? }))
  }

  fn finish_active_turn(&self, pid: u32) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(super::server::finish_active_turn(pid))
  }

  fn reject_event(&self, event: &Value) -> anyhow::Result<()> {
    reject_permission(event)
  }
}

/// One opencode turn, with the run plan that `take_turn` took before its process spawned.
struct OpenCodeTurn {
  plan: Arc<OpenCodeRunPlan>,
}

impl ServeTurn for OpenCodeTurn {
  fn identity_process(
    &self,
    command: &[String],
    run_directory: &Path,
  ) -> anyhow::Result<Option<ServeProcessSpec>> {
    match fs::remove_file(run_directory.join(relay::TURN_RECORD_NAME)) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(error.into()),
    }
    let program = command.first().context("OpenCode relay command has no executable")?;
    let parent = relay::parent_identity()?;
    let parent_start = parent.pid_start.context("OpenCode relay parent pid has no start time")?;
    let mut env = Env::from([
      (protocol::RELAY_DIRECTORY_VAR.to_string(), run_directory.display().to_string()),
      (
        protocol::SERVER_DIRECTORY_VAR.to_string(),
        self
          .plan
          .host
          .profile_home
          .join(charliebot_core::home::OPENCODE_DIR_NAME)
          .join(relay::SERVER_DIRECTORY_NAME)
          .display()
          .to_string(),
      ),
      (protocol::PARENT_PID_VAR.to_string(), parent.pid.to_string()),
      (protocol::PARENT_START_VAR.to_string(), parent_start.clone()),
    ]);
    #[cfg(test)]
    let args = vec![
      "--exact".into(),
      "drivers::opencode::backend_tests::relay_subprocess_entry".into(),
      "--ignored".into(),
    ];
    #[cfg(not(test))]
    let args = vec![
      relay::RELAY_ARG.into(),
      run_directory.as_os_str().to_owned(),
      parent.pid.to_string().into(),
      parent_start.into(),
    ];
    #[cfg(test)]
    {
      env.insert("CHARLIEBOT_OPENCODE_RELAY_TEST".to_string(), "1".to_string());
    }
    Ok(Some(ServeProcessSpec {
      program: program.clone().into(),
      args,
      env: std::mem::take(&mut env),
    }))
  }

  fn run(
    self: Box<Self>,
    args: ServeTurnArgs,
  ) -> BoxFuture<'static, anyhow::Result<ServeTurnResult>> {
    Box::pin(run_turn(self.plan, args))
  }
}

pub(crate) async fn run_turn(
  plan: Arc<OpenCodeRunPlan>,
  mut args: ServeTurnArgs,
) -> anyhow::Result<ServeTurnResult> {
  let server = plan.pool.server_for(plan.proxy_url.clone());
  let mut turn: Option<Arc<Turn>> = None;
  let mut unregistered_claim: Option<String> = None;
  let mut failed = false;
  let mut succeeded = false;
  let body_result =
    run_turn_body(&plan, &server, &mut args, &mut turn, &mut unregistered_claim).await;
  let mut result = match body_result {
    Ok(true) => {
      succeeded = true;
      Ok(())
    }
    Ok(false) => {
      failed = true;
      Ok(())
    }
    Err(RunError::TurnExited) => Ok(()),
    Err(RunError::Backend(error)) => {
      failed = true;
      let detail = error.to_string();
      emit(
        &args.on_event,
        event_builders::make_error_event(&format!("OpenCode backend failed: {detail}")),
      )
      .await
      .map_err(|error| anyhow::anyhow!(error.to_string()))
    }
    Err(RunError::Event(error)) => Err(error),
  };
  let turn_end = if let Some(turn) = turn { turn.finish().await } else { Ok(()) };
  let claim_release = if let Some(directory) = unregistered_claim {
    server.release_claim(&directory).await
  } else {
    Ok(())
  };
  if let Err(error) = turn_end.and(claim_release) {
    tracing::error!(target: AGENTS_LOG_TARGET, error = %error, "opencode_turn_end_failed");
    failed = true;
    if let Err(event_error) = emit(
      &args.on_event,
      event_builders::make_error_event(&format!("OpenCode backend failed: {error}")),
    )
    .await
      && result.is_ok()
    {
      result = Err(anyhow::anyhow!(event_error.to_string()));
    }
  }
  result?;
  let exit_code = if failed {
    Some(1)
  } else if succeeded {
    Some(0)
  } else {
    process_exit_code(&args.exit)
  };
  Ok(ServeTurnResult { exit_code })
}

async fn run_turn_body(
  plan: &OpenCodeRunPlan,
  server: &Arc<OpenCodeServer>,
  args: &mut ServeTurnArgs,
  turn: &mut Option<Arc<Turn>>,
  unregistered_claim: &mut Option<String>,
) -> Result<bool, RunError> {
  let directory = args.cwd.to_string_lossy().to_string();
  server.claim(&directory).await;
  *unregistered_claim = Some(directory.clone());
  await_or_exit(server.ensure_running(), &mut args.exit).await?.map_err(RunError::Backend)?;
  let session_id = await_or_exit(open_session(plan, server, &args.cwd), &mut args.exit)
    .await?
    .map_err(RunError::Backend)?;
  let current = server
    .register_relay_claimed(&session_id, &directory, args.process_id)
    .map_err(RunError::Backend)?;
  *unregistered_claim = None;
  *turn = Some(Arc::clone(&current));
  emit(&args.on_event, json!({"type": event_types::SESSION_ATTACHED, "session_id": session_id}))
    .await?;
  let model_limit = match await_or_exit(fetch_model_limit(plan, server, &args.cwd), &mut args.exit)
    .await?
  {
    Ok(limit) => limit,
    Err(error) => {
      tracing::warn!(target: AGENTS_LOG_TARGET, model = %plan.model, error = %error, "opencode_context_catalog_unavailable");
      None
    }
  };
  await_or_exit(server.wait_interrupts_settled(&session_id), &mut args.exit)
    .await?
    .map_err(RunError::Backend)?;
  await_or_exit(
    put_environment(plan, server, &session_id, &args.env, args.cgroup_path.as_deref()),
    &mut args.exit,
  )
  .await?
  .map_err(RunError::Backend)?;
  if plan.instructions_file.is_none()
    && plan.instructions_content.as_ref().is_some_and(|content| !content.is_empty())
  {
    await_or_exit(reload_locations(server), &mut args.exit).await?.map_err(RunError::Backend)?;
  }
  let prompt = effective_prompt(plan, &args.prompt);
  let prompt_request = prompt_request(&prompt, &args.uploaded_files);
  let record_name = server.record_name().map_err(RunError::Backend)?;
  relay::write_turn_record(
    &args.run_directory.join(relay::TURN_RECORD_NAME),
    &TurnRecord {
      server_record: record_name,
      session_id: session_id.clone(),
      prompt_request,
      model: plan.model.clone(),
      model_limit: model_limit.clone(),
    },
  )
  .map_err(RunError::Backend)?;

  let translator =
    Arc::new(Mutex::new(OpenCodeTranslator::with_model_limit(plan.model.clone(), model_limit)));
  let callback_failure = Arc::new(Mutex::new(None));
  let translate_state = Arc::clone(&translator);
  let event_state = Arc::clone(&translator);
  let callback_failure_for_handler = Arc::clone(&callback_failure);
  let handler = args.on_event.clone();
  let server_for_handler = Arc::clone(server);
  let alive = args.exit.clone();
  let relay_exit = args.exit.clone();
  let follow_result = follow::tail_follow_events(
    &args.raw_log,
    move |event| {
      reject_permission(&event)?;
      translate_state
        .lock()
        .expect("OpenCode translator mutex is not poisoned")
        .translate_event(&event)
    },
    move |event| {
      let handler = handler.clone();
      let failure = Arc::clone(&callback_failure_for_handler);
      let server = Arc::clone(&server_for_handler);
      let mut relay_exit = relay_exit.clone();
      async move {
        let mut event = event;
        if event.get("type").and_then(Value::as_str) == Some(event_types::ERROR)
          && event
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| message.starts_with("OpenCode backend failed:"))
          && let Some(reason) = server.failure_reason_after_stream_end().await
        {
          let message = format!("OpenCode backend failed: {reason}");
          let object = event.as_object_mut().expect("error event is an object");
          object.insert("message".to_string(), json!(message));
          object.insert("content".to_string(), json!(message));
        }
        if event.get("type").and_then(Value::as_str) == Some(event_types::ERROR)
          && event.get("message").and_then(Value::as_str).is_some_and(|message| {
            message.starts_with("OpenCode execution interrupted (reason: user)")
          })
        {
          wait_turn_process(&mut relay_exit).await;
          if process_exit_code(&relay_exit) == Some(-libc::SIGTERM) {
            return Ok(());
          }
        }
        if let Err(error) = handler(event).await {
          let message = format!("{error:#}");
          *failure.lock().expect("OpenCode event callback mutex is not poisoned") = Some(error);
          return Err(io::Error::other(message));
        }
        Ok(())
      }
    },
    move || alive.borrow().is_none(),
    Some(&args.raw_cursor),
    args.recorder.as_ref(),
    0,
    args.post_result_timeout,
    args.buffer_limit,
    follow::TAIL_POLL_INTERVAL,
  )
  .await;
  if let Some(error) =
    callback_failure.lock().expect("OpenCode event callback mutex is not poisoned").take()
  {
    return Err(RunError::Event(error));
  }
  let summary = follow_result.map_err(RunError::Backend)?;
  let status =
    event_state.lock().expect("OpenCode translator mutex is not poisoned").terminal_status();
  if status == Some(TurnTerminal::Interrupted)
    && process_exit_code(&args.exit) == Some(-libc::SIGTERM)
  {
    return Err(RunError::TurnExited);
  }
  match (summary.saw_result, status) {
    (true, Some(TurnTerminal::Succeeded)) => Ok(true),
    (_, Some(TurnTerminal::Failed | TurnTerminal::Interrupted | TurnTerminal::RelayEnded)) => {
      Ok(false)
    }
    _ => Err(RunError::Backend(anyhow::anyhow!("OpenCode relay exited without a terminal event"))),
  }
}

#[derive(Debug)]
enum RunError {
  TurnExited,
  Backend(anyhow::Error),
  Event(anyhow::Error),
}

impl Display for RunError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::TurnExited => formatter.write_str("OpenCode turn process exited"),
      Self::Backend(error) | Self::Event(error) => write!(formatter, "{error}"),
    }
  }
}

impl std::error::Error for RunError {}

impl From<()> for RunError {
  fn from(_: ()) -> Self {
    Self::TurnExited
  }
}

impl From<anyhow::Error> for RunError {
  fn from(error: anyhow::Error) -> Self {
    Self::Event(error)
  }
}

async fn emit(on_event: &EventFn, event: Value) -> Result<(), RunError> {
  on_event(event).await.map_err(RunError::Event)
}

async fn await_or_exit<T>(
  future: impl Future<Output = T>,
  exit: &mut Receiver<Option<Result<i32, String>>>,
) -> Result<T, ()> {
  tokio::select! {
    result = future => Ok(result),
    _ = wait_turn_process(exit) => Err(()),
  }
}

async fn wait_turn_process(exit: &mut Receiver<Option<Result<i32, String>>>) {
  loop {
    if exit.borrow().is_some() {
      return;
    }
    if exit.changed().await.is_err() {
      return;
    }
  }
}

fn process_exit_code(exit: &Receiver<Option<Result<i32, String>>>) -> Option<i32> {
  match exit.borrow().as_ref() {
    Some(Ok(code)) => Some(*code),
    Some(Err(_)) => Some(-1),
    None => None,
  }
}

async fn open_session(
  plan: &OpenCodeRunPlan,
  server: &OpenCodeServer,
  cwd: &Path,
) -> anyhow::Result<String> {
  if let Some(session_id) = &plan.resume_session_id {
    let response =
      server.client_request(Method::GET, &format!("/api/session/{session_id}"))?.send().await?;
    if response.status() == StatusCode::NOT_FOUND {
      bail!(
        "OpenCode session {session_id} is not in the opencode store at {}; the turn does not create a replacement session",
        plan.host.data_dir().display()
      );
    }
    response.error_for_status()?;
    return Ok(session_id.clone());
  }
  let (provider_id, model_id) = split_model(&plan.model)?;
  let body = json!({
    "location": {"directory": cwd.to_string_lossy()},
    "model": {"id": model_id, "providerID": provider_id}
  });
  let response = server.client_request(Method::POST, "/api/session")?.json(&body).send().await?;
  let body = response.error_for_status()?.json::<Value>().await?;
  body
    .pointer("/data/id")
    .and_then(Value::as_str)
    .map(str::to_string)
    .context("opencode create-session response has no string data.id")
}

async fn fetch_model_limit(
  plan: &OpenCodeRunPlan,
  server: &OpenCodeServer,
  cwd: &Path,
) -> anyhow::Result<Option<Map<String, Value>>> {
  let (provider_id, model_id) = split_model(&plan.model)?;
  let response = server
    .client_request(Method::GET, "/api/model")?
    .query(&[("location[directory]", cwd.to_string_lossy().as_ref())])
    .send()
    .await?;
  let payload = response.error_for_status()?.json::<Value>().await?;
  if payload.get("data").and_then(Value::as_array).is_none() {
    tracing::warn!(target: AGENTS_LOG_TARGET, provider_id, model_id, "opencode_context_catalog_unavailable");
    return Ok(None);
  };
  if let Some(limit) = extract_model_limit(&payload, provider_id, model_id) {
    return Ok(Some(limit));
  }
  tracing::warn!(target: AGENTS_LOG_TARGET, provider_id, model_id, "opencode_context_catalog_unavailable");
  Ok(None)
}

pub(super) fn extract_model_limit(
  payload: &Value,
  provider_id: &str,
  model_id: &str,
) -> Option<Map<String, Value>> {
  let models = payload.get("data")?.as_array()?;
  models.iter().find_map(|model| {
    (model.get("providerID")?.as_str()? == provider_id && model.get("id")?.as_str()? == model_id)
      .then(|| model.get("limit")?.as_object().cloned())
      .flatten()
  })
}

async fn put_environment(
  plan: &OpenCodeRunPlan,
  server: &OpenCodeServer,
  session_id: &str,
  env: &Env,
  cgroup: Option<&Path>,
) -> anyhow::Result<()> {
  let join_script = plan.host.join_script();
  if !join_script.is_file() {
    bail!("opencode join script is missing at {}", join_script.display());
  }
  let mut variables = env.clone();
  if let Some(proxy_url) = &plan.proxy_url {
    apply_proxy_env(&mut variables, proxy_url);
  }
  if let Some(cgroup) = cgroup {
    variables.insert("BASH_ENV".to_string(), join_script.display().to_string());
    variables.insert(SESSION_CGROUP_ENV.to_string(), cgroup.display().to_string());
    variables.insert(
      "CHARLIEBOT_SESSION_OOM_SCORE_ADJ".to_string(),
      SESSION_CGROUP_OOM_SCORE_ADJ.to_string(),
    );
  }
  let response = server
    .client_request(Method::PUT, &format!("/api/session/{session_id}/environment"))?
    .json(&json!({"variables": variables}))
    .send()
    .await?;
  response.error_for_status()?;
  Ok(())
}

async fn reload_locations(server: &OpenCodeServer) -> anyhow::Result<()> {
  server.client_request(Method::POST, "/api/location/reload")?.send().await?.error_for_status()?;
  Ok(())
}

fn prompt_request(prompt: &str, uploaded_files: &[Value]) -> Value {
  let mut body = json!({"text": prompt});
  let attachments = image_file_attachments(uploaded_files);
  if !attachments.is_empty() {
    let object = body.as_object_mut().expect("the prompt body is a JSON object");
    object.insert("files".to_string(), Value::Array(attachments));
  }
  body
}

fn effective_prompt(plan: &OpenCodeRunPlan, prompt: &str) -> String {
  if plan.instructions_file.is_some()
    && let Some(content) = plan.instructions_content.as_ref().filter(|content| !content.is_empty())
  {
    return charliebot_agents::one_shot::frame_system_prompt(content, prompt);
  }
  prompt.to_string()
}

fn split_model(model: &str) -> anyhow::Result<(&str, &str)> {
  let mut parts = model.split('/');
  let provider = parts.next().context("not enough values to unpack (expected 2, got 0)")?;
  let model_id = parts.next().context("not enough values to unpack (expected 2, got 1)")?;
  if parts.next().is_some() {
    bail!("too many values to unpack (expected 2)");
  }
  Ok((provider, model_id))
}

pub(super) fn image_file_attachments(uploaded_files: &[Value]) -> Vec<Value> {
  let mut attachments = Vec::new();
  for reference in uploaded_files {
    let filename = reference.get("filename").map(value_str).unwrap_or_default();
    let extension = filename.rsplit('.').next().unwrap_or_default();
    let Some(mime) = image_mime(extension) else {
      continue;
    };
    let path = reference.get("path").map(value_str).unwrap_or_default();
    let data = match fs::read(&path) {
      Ok(data) => data,
      Err(error) => {
        tracing::warn!(target: AGENTS_LOG_TARGET, path, filename, error = %error, "opencode_attachment_unreadable");
        continue;
      }
    };
    use base64::Engine;
    attachments.push(json!({
      "uri": format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)),
      "name": filename
    }));
  }
  attachments
}
