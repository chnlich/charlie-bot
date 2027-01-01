//! The lifecycle of a backend that takes live input: a gated Run (a manager turn or a worker work run) names its Run to
//! the process, which then takes live input from it. `open_acp_turn` is the first write to such a process over ACP.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::acp::codec::SharedSession;
use charliebot_agents::acp::handshake::{self, HandshakeSpec, SessionSetup, SessionStart};
use charliebot_core::fsutil;
use charliebot_services::backend::{
  BackendLifecycle, Launch, LaunchContext, LaunchRefused, MemberFailure,
};
use charliebot_services::midturn_delivery::{
  DeliveryState, ExitedProbe, RUN_ID_KWARG, launch_kwargs,
};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::RAW_LOG_NAME;
use charliebot_store::run_records::{MIDTURN_INITIAL_PROMPT_NAME, RunKind};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::io::AsyncWrite;

/// The handshake with `setup`, then `prompt` as the session's first `session/prompt`. The session is the stored one
/// that `resume_session_id` names, or a new one. `agent` names the process in a handshake error.
#[allow(clippy::too_many_arguments)]
pub fn open_acp_turn(
  mut stdin: Box<dyn AsyncWrite + Send + Unpin>,
  exited: ExitedProbe,
  prompt: &str,
  cwd: &Path,
  transport_dir: Option<&Path>,
  resume_session_id: Option<&str>,
  setup: SessionSetup,
  session: &SharedSession,
  midturn: &Arc<DeliveryState>,
  agent: &'static str,
) -> BoxFuture<'static, anyhow::Result<()>> {
  let log_dir = transport_dir.expect("the run's log directory is set before the first write");
  let raw_path = log_dir.join(RAW_LOG_NAME);
  let start = match resume_session_id {
    Some(id) => SessionStart::Load(id.to_string()),
    None => SessionStart::New,
  };
  let spec = HandshakeSpec { start, cwd: cwd.to_path_buf(), setup };
  let session = Arc::clone(session);
  let state = Arc::clone(midturn);
  let prompt = prompt.to_string();
  let prompt_record = log_dir.join(MIDTURN_INITIAL_PROMPT_NAME);
  Box::pin(async move {
    // The input log cannot record the prompt before the handshake names its session, so the framed text stays in the
    // run directory: a restart that finds the input log empty writes it again instead of leaving the turn unanswered.
    fsutil::atomic_write_text(&prompt_record, &prompt)
      .context("writing the initial prompt record")?;
    handshake::run(stdin.as_mut(), &raw_path, &exited, &session, &spec)
      .await
      .with_context(|| format!("the {agent} ACP handshake"))?;
    state.write_prompt(stdin, exited, &prompt).await
  })
}

pub struct GatedRunLifecycle;

impl BackendLifecycle for GatedRunLifecycle {
  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      let meta = ctx.session_meta.lock().expect("launch metadata mutex is not poisoned");
      let backend_kwargs = self
        .midturn_launch_kwargs(&meta, ctx.run_kind, ctx.run_id.as_deref())
        .map_err(|error| LaunchRefused {
        message: error.to_string(),
        failure: MemberFailure::Other,
        resets_at: None,
      })?;
      Ok(Launch {
        backend_kwargs,
        resume_id: ctx.held_native_id.clone(),
        prompt: None,
        account_label: None,
        login_record: None,
        private: None,
      })
    })
  }

  fn midturn_launch_kwargs(
    &self,
    meta: &SessionMetadata,
    run_kind: RunKind,
    run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    Ok(match launch_kwargs(meta, run_kind, run_id)? {
      Some(run_id) => Map::from_iter([(RUN_ID_KWARG.to_string(), Value::String(run_id))]),
      None => Map::new(),
    })
  }
}
