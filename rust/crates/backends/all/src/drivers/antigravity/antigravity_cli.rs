//! The antigravity command, child environment and live input. Each turn runs `agy acp`, which speaks the Agent Client
//! Protocol on its stdio: the initial prompt and each message that arrives mid-turn are `session/prompt` requests on
//! one session (`charliebot_agents::acp`). agy's output goes to the raw log, which the follower translates line by line,
//! and its input is the run's named pipe.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use charliebot_agents::acp::codec::{AcpCodec, SharedSession};
use charliebot_agents::acp::handshake::SessionSetup;
use charliebot_agents::cli_base::{
  SKIP_PERMISSIONS_FLAG, framed_prompt, prepend_path_dir, strip_google_api_keys,
};
use charliebot_agents::foreground::agy_hooks::{
  agy_hooks_path, agy_hooks_path_in, ensure_cap_hook,
};
use charliebot_agents::provider_refusal;
use charliebot_services::backend::{
  Env, LaunchArgs, MidturnTranslate, RetryAfter, Translate, TransportKind,
};
use charliebot_services::midturn_delivery::{DeliveryState, ExitedProbe, RUN_ID_KWARG};
use futures_util::future::BoxFuture;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::io::AsyncWrite;

use crate::drivers::antigravity::acp::AntigravityDialect;
use crate::shared::cli_driver::CliDriver;
use crate::shared::gated_run_lifecycle::open_acp_turn;

use super::logins;

/// The `agy acp` backend of one launch.
pub struct AntigravityBackend {
  agy_bin: String,
  user_local_bin: String,
  model: String,
  /// The `--gemini-dir` an `accounts.antigravity` login takes; `None` runs on the default `~/.gemini`.
  gemini_dir: Option<PathBuf>,
  instructions_content: Option<String>,
  resume_session_id: Option<String>,
  extra_flags: Vec<String>,
  midturn_run_id: Option<String>,
  session: SharedSession,
  midturn: Arc<DeliveryState>,
}

impl AntigravityBackend {
  /// The backend of one launch. A launch with no Run id has no mid-turn offers, and its state binds to no Run.
  pub fn from_launch(
    agy_bin: String,
    user_local_bin: String,
    model: &str,
    gemini_dir: Option<PathBuf>,
    launch: LaunchArgs,
  ) -> anyhow::Result<Self> {
    let midturn_run_id = match launch.backend_kwargs.get(RUN_ID_KWARG) {
      None | Some(Value::Null) => None,
      Some(Value::String(run_id)) => Some(run_id.clone()).filter(|run_id| !run_id.is_empty()),
      Some(_) => bail!("{RUN_ID_KWARG} must be a string"),
    };
    let session: SharedSession = Arc::new(Mutex::new(None));
    let run_id = midturn_run_id.as_deref().unwrap_or_default();
    let mut codec =
      AcpCodec::with_dialect(Arc::clone(&session), Some(Box::new(AntigravityDialect)));
    // The same setup the handshake sends: a restart that finds its answer never came sends it again.
    codec.set_session_setup(SessionSetup::SetModel { model: model.to_string() });
    let midturn = DeliveryState::new(run_id, Box::new(codec));
    Ok(Self {
      agy_bin,
      user_local_bin,
      model: model.to_string(),
      gemini_dir,
      instructions_content: launch.instructions_content.filter(|content| !content.is_empty()),
      resume_session_id: launch.resume_session_id.filter(|id| !id.is_empty()),
      extra_flags: launch.extra_flags,
      midturn_run_id,
      session,
      midturn,
    })
  }

  /// The ACP command: `agy acp` with the permission flag that the turn's tool calls need, the login's gemini dir when
  /// the option names one, then the configured flags.
  fn argv(&self) -> Vec<String> {
    let mut command =
      vec![self.agy_bin.clone(), "acp".to_string(), SKIP_PERMISSIONS_FLAG.to_string()];
    if let Some(dir) = &self.gemini_dir {
      command.push("--gemini-dir".to_string());
      command.push(dir.to_string_lossy().into_owned());
    }
    command.extend(self.extra_flags.iter().cloned());
    command
  }

  /// The child env: the Google API keys stripped, so the CLI bills through its OAuth login, the user-local bin on
  /// PATH, and file token storage for an extra login, whose token the spawn keeps in its gemini dir.
  fn launch_env(&self, env: Env) -> Env {
    let mut env = strip_google_api_keys(&env);
    prepend_path_dir(&mut env, &self.user_local_bin);
    if self.gemini_dir.is_some() {
      env.extend(logins::file_token_storage_env());
    }
    env
  }
}

impl CliDriver for AntigravityBackend {
  /// Ensure the foreground-cap hook of the login's gemini dir before each launch. agy reads its hook file at each
  /// launch and takes no per-launch hook argument, so the cap's entry lives in the user-level file of the gemini dir
  /// the spawn's `--gemini-dir` names.
  fn prepare_transport(&self, _log_dir: &Path) -> anyhow::Result<()> {
    let hooks_path = match &self.gemini_dir {
      Some(dir) => agy_hooks_path_in(dir),
      None => agy_hooks_path()?,
    };
    ensure_cap_hook(&hooks_path)
      .with_context(|| format!("ensuring the foreground cap hook in {}", hooks_path.display()))?;
    Ok(())
  }

  fn command(&self, _prompt: &str, _transport_dir: Option<&Path>) -> anyhow::Result<Vec<String>> {
    Ok(self.argv())
  }

  fn child_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(self.launch_env(env))
  }

  /// The initial prompt goes over ACP on stdin, after the handshake (`write_stdin_prompt`).
  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    Some(framed_prompt(self.instructions_content.as_deref(), prompt))
  }

  fn midturn_run_id(&self) -> Option<String> {
    self.midturn_run_id.clone()
  }

  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    Some(Arc::clone(&self.midturn))
  }

  fn input_is_fifo(&self) -> bool {
    true
  }

  /// The handshake, then the initial prompt as the first `session/prompt`. The session is the stored one a turn
  /// resumes, or a new one.
  fn write_stdin_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
    cwd: &Path,
    transport_dir: Option<&Path>,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    let setup = SessionSetup::SetModel { model: self.model.clone() };
    Some(open_acp_turn(
      stdin,
      exited,
      prompt,
      cwd,
      transport_dir,
      self.resume_session_id.as_deref(),
      setup,
      &self.session,
      &self.midturn,
      "agy",
    ))
  }

  fn on_event<'a>(&'a self, _event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    let state = Arc::clone(&self.midturn);
    Some(Box::pin(async move { state.settle_turn().await }))
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(MidturnTranslate(Arc::clone(&self.midturn)))
  }

  fn retry_after(&self, error_text: &str) -> Option<RetryAfter> {
    if !provider_refusal::is_spent_quota_error(error_text) {
      return None;
    }
    let reset = provider_refusal::stated_reset(error_text, OffsetDateTime::now_utc())?;
    Some(RetryAfter { after: reset.after, resets_at: reset.resets_at, waited_in_run: false })
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use serde_json::Map;

  use super::*;

  fn backend(launch: LaunchArgs) -> AntigravityBackend {
    backend_on(None, launch)
  }

  fn backend_on(gemini_dir: Option<PathBuf>, launch: LaunchArgs) -> AntigravityBackend {
    AntigravityBackend::from_launch(
      "/opt/agy".to_string(),
      "/home/u/.local/bin".to_string(),
      "m",
      gemini_dir,
      launch,
    )
    .unwrap()
  }

  #[test]
  fn only_spent_quota_with_a_stated_reset_supplies_a_retry_time() {
    let driver = backend(LaunchArgs::default());
    for (duration, seconds) in [("4h57m35s", 17855), ("4h57m1s", 17821), ("30s", 30)] {
      let message = format!(
        "⚠ 5-hour third-party usage limit reached. Switch to Gemini models or \
         wait for your limit to reset. Resets in {duration}."
      );
      let start = OffsetDateTime::now_utc();
      let retry = driver.retry_after(&message).unwrap();
      let end = OffsetDateTime::now_utc();
      assert_eq!(retry.after, Duration::from_secs(seconds));
      assert!((start + retry.after..=end + retry.after).contains(&retry.resets_at));
      assert!(!retry.waited_in_run);
    }
    assert!(driver.retry_after("⚠ Your AI credits balance is too low to continue.").is_none());
    assert!(driver.retry_after("Cache refresh failed. Resets in 30s.").is_none());
  }

  #[test]
  fn the_turn_runs_agy_acp_with_the_permission_flag_and_no_prompt_argument() {
    let argv =
      backend(LaunchArgs { extra_flags: vec!["--verbose".to_string()], ..LaunchArgs::default() })
        .command("hello", None)
        .unwrap();
    assert_eq!(argv, ["/opt/agy", "acp", SKIP_PERMISSIONS_FLAG, "--verbose"]);
  }

  #[test]
  fn an_extra_login_passes_its_gemini_dir_and_forces_file_token_storage() {
    let dir = PathBuf::from("/synthetic/.gemini-two");
    let backend = backend_on(Some(dir.clone()), LaunchArgs::default());
    assert_eq!(
      backend.command("hello", None).unwrap(),
      ["/opt/agy", "acp", SKIP_PERMISSIONS_FLAG, "--gemini-dir", "/synthetic/.gemini-two"]
    );
    let home = charliebot_core::paths::HOME_ENV;
    let env = backend.launch_env(Env::from([(home.into(), "/synthetic/home".into())]));
    assert_eq!(env[home], "/synthetic/home");
    assert_eq!(env.get(logins::FORCE_FILE_TOKEN_STORAGE).map(String::as_str), Some("1"));
    let default_env = backend_on(None, LaunchArgs::default()).launch_env(Env::new());
    assert!(!default_env.contains_key(logins::FORCE_FILE_TOKEN_STORAGE));
  }

  #[test]
  fn an_extra_login_ensures_the_cap_hook_in_its_own_gemini_dir() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend_on(Some(dir.path().to_path_buf()), LaunchArgs::default());
    backend.prepare_transport(dir.path()).unwrap();
    let hooks = dir.path().join("config/hooks.json");
    assert!(hooks.is_file(), "{}", hooks.display());
    let text = std::fs::read_to_string(&hooks).unwrap();
    assert!(text.contains("charliebot-foreground-cap"), "{text}");
  }

  #[test]
  fn the_initial_prompt_is_framed_for_stdin() {
    let launch =
      LaunchArgs { instructions_content: Some("Be brief.".to_string()), ..LaunchArgs::default() };
    let framed = backend(launch).stdin_prompt("hello").unwrap();
    assert!(framed.ends_with("hello"), "{framed}");
    assert!(framed.contains("Be brief."), "{framed}");
  }

  #[test]
  fn a_run_without_a_run_id_takes_no_offers_and_a_run_id_names_the_process() {
    assert_eq!(backend(LaunchArgs::default()).midturn_run_id(), None);
    let launch = LaunchArgs {
      backend_kwargs: Map::from_iter([(RUN_ID_KWARG.to_string(), Value::from("run-1"))]),
      ..LaunchArgs::default()
    };
    assert_eq!(backend(launch).midturn_run_id().as_deref(), Some("run-1"));
  }

  #[test]
  fn the_child_env_loses_the_google_keys_and_gains_the_user_local_bin() {
    let env = Env::from([
      ("GOOGLE_API_KEY".to_string(), "k".to_string()),
      ("PATH".to_string(), "/usr/bin".to_string()),
    ]);
    let env = backend(LaunchArgs::default()).launch_env(env);
    assert!(!env.contains_key("GOOGLE_API_KEY"));
    assert!(env["PATH"].starts_with("/home/u/.local/bin"), "{}", env["PATH"]);
  }
}
