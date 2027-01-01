//! The devin command, its prompt and export files, and the reading of its final output.
//!
//! Each turn runs `devin acp`, the CLI's Agent Client Protocol server on stdio: the handshake sets the session to
//! bypass, the initial prompt and each mid-turn message are `session/prompt` requests, and the output streams to the
//! raw log (`acp`). The export path stays for the print-mode captures a pre-ACP run leaves behind: `devin --print`
//! wrote the final answer to stdout and the trajectory to the export file, and `export` turns it into events once
//! the process has exited.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_agents::acp::codec::{AcpCodec, SharedSession};
use charliebot_agents::acp::handshake::SessionSetup;
use charliebot_agents::cli_base::{CapturedEvents, finished, framed_prompt};
use charliebot_agents::event_builders::make_error_event;
use charliebot_agents::foreground::devin_config::{
  devin_session_database, session_devin_config_path, user_devin_config_path, write_devin_config,
};
use charliebot_agents::provider_refusal;
use charliebot_agents::transport::final_stdout;
use charliebot_core::str_methods;
use charliebot_services::backend::{
  Env, FinalStdoutOutcome, LaunchArgs, RetryAfter, Translate, TransportKind,
};
use charliebot_services::midturn_delivery::{
  DeliveryState, ExitedProbe, RATE_LIMIT_WAITS_ALONE_KWARG, RUN_ID_KWARG,
};
use charliebot_store::devin_store;
use futures_util::future::BoxFuture;
use regex::Regex;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::io::AsyncWrite;

use super::acp::{DevinDialect, DevinTranslate, RateLimit};
use super::export;
use super::options::login_env;
use super::preamble;
use crate::shared::cli_driver::CliDriver;
use crate::shared::gated_run_lifecycle::open_acp_turn;

/// The prompt file of a print-mode turn, in the run's log directory. Only a capture keeps it: an ACP turn's prompt is
/// a `session/prompt` request on stdin.
const PROMPT_FILE_NAME: &str = "devin_prompt.md";
/// The export file the print-mode CLI wrote after the turn, in the run's log directory. A recovered capture still
/// reads it.
const EXPORT_FILE_NAME: &str = "devin_export.json";
/// The session config option that selects the permission mode; bypass lets every tool call run unattended.
const BYPASS_CONFIG_ID: &str = "mode";
const BYPASS_CONFIG_VALUE: &str = "bypass";
static RETRYABLE_ERROR_KEY: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#""cognition\.ai/retryable"\s*:\s*true\b"#)
    .expect("the Devin retryable-key pattern is valid")
});

static UNAVAILABLE_ERROR_KIND: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#""cognition\.ai/errorKind"\s*:\s*"unavailable""#)
    .expect("the Devin error-kind pattern is valid")
});

/// The `devin` backend of one launch.
pub struct DevinBackend {
  devin_bin: String,
  model: String,
  instructions_content: Option<String>,
  resume_session_id: Option<String>,
  extra_flags: Vec<String>,
  /// The user's Devin config that the per-launch config extends. Its lookup error fails each turn's launch.
  user_config: io::Result<PathBuf>,
  /// The Devin session store the silence rule reads. A test points it at a temporary store.
  session_database: io::Result<PathBuf>,
  /// The XDG data directory of the Devin login this option runs under. `None` runs the host's own login.
  data_home: Option<PathBuf>,
  /// Whether the run's directory is a pre-ACP print-mode capture (`final_stdout.context.json` exists). A capture
  /// keeps the print argv, the FinalStdout transport and the export reader for its whole life, so an in-flight run
  /// of the old driver still finishes; every other launch runs `devin acp`.
  capture: bool,
  midturn_run_id: Option<String>,
  /// Whether the run waits a rate limit out on its own session: no other pool member can take its input, so the
  /// longer bounds of `provider_refusal::MAX_WAIT_ALONE` and `MAX_WAITS_ALONE` apply.
  waits_alone: bool,
  session: SharedSession,
  midturn: Arc<DeliveryState>,
}

impl DevinBackend {
  /// The backend of one launch. `devin_bin` is the resolved CLI, `model` is the option's model id and `data_home` is the
  /// option's login directory, when it names one. A launch with no Run id has no mid-turn offers, and its state binds
  /// to no Run.
  pub fn from_launch(
    devin_bin: String,
    model: &str,
    data_home: Option<PathBuf>,
    launch: LaunchArgs,
  ) -> anyhow::Result<Self> {
    let midturn_run_id = match launch.backend_kwargs.get(RUN_ID_KWARG) {
      None | Some(Value::Null) => None,
      Some(Value::String(run_id)) => Some(run_id.clone()).filter(|run_id| !run_id.is_empty()),
      Some(_) => bail!("{RUN_ID_KWARG} must be a string"),
    };
    let waits_alone = match launch.backend_kwargs.get(RATE_LIMIT_WAITS_ALONE_KWARG) {
      None | Some(Value::Null) => false,
      Some(Value::Bool(alone)) => *alone,
      Some(_) => bail!("{RATE_LIMIT_WAITS_ALONE_KWARG} must be a boolean"),
    };
    let session_database = match &data_home {
      Some(dir) => Ok(devin_store::database_in(dir)),
      None => devin_session_database(),
    };
    let resume_session_id = launch.resume_session_id.filter(|id| !id.is_empty());
    // A resumed turn loads the session it names, and the load answer need not repeat that id, so the session starts as it.
    let session: SharedSession = Arc::new(Mutex::new(resume_session_id.clone()));
    let run_id = midturn_run_id.as_deref().unwrap_or_default();
    let mut codec = AcpCodec::with_dialect(
      Arc::clone(&session),
      Some(Box::new(DevinDialect::new().waits_alone(waits_alone))),
    );
    // The same setup the handshake sends: a restart that finds its answer never came sends it again.
    codec.set_session_setup(SessionSetup::SetConfigOption {
      config_id: BYPASS_CONFIG_ID.to_string(),
      value: json!(BYPASS_CONFIG_VALUE),
    });
    let midturn = DeliveryState::new(run_id, Box::new(codec));
    let capture = launch.log_dir.as_deref().is_some_and(final_stdout::is_capture);
    Ok(Self {
      devin_bin,
      model: model.to_string(),
      instructions_content: preamble::system_instructions(
        launch.instructions_content,
        launch.manager_turn,
      ),
      resume_session_id,
      extra_flags: launch.extra_flags,
      user_config: user_devin_config_path(),
      session_database,
      data_home,
      capture,
      midturn_run_id,
      waits_alone,
      session,
      midturn,
    })
  }

  /// The ACP command of one turn, in the form the live probe verified: the per-run config before `acp`, the process
  /// model and the configured model after it, then the configured flags. The print-mode flags (`--prompt-file`,
  /// `--export`, `--print`, `--permission-mode`, `--respect-workspace-trust`, `--resume`) belong to no ACP turn: the
  /// prompt and each mid-turn message are `session/prompt` requests on stdin, bypass comes from
  /// `session/set_config_option`, and a resumed turn is `session/load` of the held session id.
  fn argv(&self, config_file: &Path) -> Vec<String> {
    let mut command = vec![
      self.devin_bin.clone(),
      "--config".to_string(),
      config_file.display().to_string(),
      "acp".to_string(),
      "--process-model=in-process".to_string(),
      format!("--model={}", self.model),
    ];
    command.extend(self.extra_flags.iter().cloned());
    command
  }

  /// The print-mode command of a captured run, kept for the pre-ACP processes whose directories hold
  /// `final_stdout.context.json`. `--export` and `--resume` bind their value with `=`, so the optional-value flags
  /// cannot take the next argument as their value. `--respect-workspace-trust` takes `false` as the next argument, so
  /// a fresh worker or session directory runs without a trust refusal. `--print` comes last, because its optional
  /// value would take the argument after it.
  fn print_argv(&self, prompt_file: &Path, export_file: &Path, config_file: &Path) -> Vec<String> {
    let mut command = vec![
      self.devin_bin.clone(),
      format!("--prompt-file={}", prompt_file.display()),
      "--permission-mode=dangerous".to_string(),
      "--respect-workspace-trust".to_string(),
      "false".to_string(),
      format!("--model={}", self.model),
      format!("--config={}", config_file.display()),
    ];
    if let Some(session_id) = &self.resume_session_id {
      command.push(format!("--resume={session_id}"));
    }
    command.push(format!("--export={}", export_file.display()));
    command.extend(self.extra_flags.iter().cloned());
    command.push("--print".to_string());
    command
  }

  /// The events and guard of a finished turn. A nonzero exit carries Devin's stderr, which holds its quota and login
  /// errors. A zero exit reads the export. Any failure there becomes the turn's guard error, which fails the run.
  fn finish(
    &self,
    transport_dir: Option<&Path>,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
  ) -> FinalStdoutOutcome {
    if exit_code != 0 {
      return finished(
        vec![make_error_event(&nonzero_exit_message(stderr, exit_code))],
        exit_code,
        None,
      );
    }
    match self.turn_events(transport_dir, str_methods::strip(stdout)) {
      Ok(events) => finished(events, exit_code, None),
      Err(error) => {
        let message = format!("{error:#}");
        finished(vec![make_error_event(&message)], exit_code, Some(message))
      }
    }
  }

  fn turn_events(&self, transport_dir: Option<&Path>, answer: &str) -> anyhow::Result<Vec<Value>> {
    let run_dir = transport_dir.context("the devin turn has no log directory")?;
    let export_file = run_dir.join(EXPORT_FILE_NAME);
    let text = fs::read_to_string(&export_file)
      .with_context(|| format!("devin export file {} cannot be read", export_file.display()))?;
    export::turn_events(&text, answer)
      .with_context(|| format!("devin export file {} is unusable", export_file.display()))
  }
}

impl CliDriver for DevinBackend {
  fn retry_after(&self, error_text: &str) -> Option<RetryAfter> {
    retry_after_error_at(error_text, OffsetDateTime::now_utc(), self.waits_alone)
  }

  /// The command of one turn. Every turn writes the per-launch config, from the user's Devin config and the
  /// foreground cap's hook. A captured print-mode run also writes the framed prompt file its argv names; an ACP turn's
  /// prompt is the `session/prompt` its stdin writer sends after the handshake, so it writes no prompt file.
  fn command(&self, prompt: &str, transport_dir: Option<&Path>) -> anyhow::Result<Vec<String>> {
    let run_dir = transport_dir.context("the devin turn has no log directory")?;
    let config_file = session_devin_config_path(run_dir).with_context(|| {
      format!("locating the Devin config for session run {}", run_dir.display())
    })?;
    let user_config = self.user_config.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
    write_devin_config(&config_file, user_config)
      .with_context(|| format!("writing the devin config {}", config_file.display()))?;
    if self.capture {
      let prompt_file = run_dir.join(PROMPT_FILE_NAME);
      fs::write(&prompt_file, framed_prompt(self.instructions_content.as_deref(), prompt))
        .with_context(|| format!("writing the devin prompt file {}", prompt_file.display()))?;
      Ok(self.print_argv(&prompt_file, &run_dir.join(EXPORT_FILE_NAME), &config_file))
    } else {
      Ok(self.argv(&config_file))
    }
  }

  /// A captured run's raw log holds the events `materialize` wrote; an ACP run's holds JSON-RPC lines the dialect
  /// reads.
  fn translator(&self) -> Box<dyn Translate> {
    if self.capture {
      Box::new(CapturedEvents)
    } else {
      Box::new(DevinTranslate::new(Arc::clone(&self.midturn)))
    }
  }

  fn transport(&self) -> TransportKind {
    if self.capture { TransportKind::FinalStdout } else { TransportKind::RawLog }
  }

  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    let database = self.session_database.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Some(database.clone()))
  }

  fn session_store_model(&self) -> Option<&str> {
    Some(&self.model)
  }

  /// An ACP turn's raw log marks the model's first answer, so a turn that never gets one ends at the no-output
  /// limit. A captured print-mode run keeps the session-store rule.
  fn no_output_silence_limit(&self) -> Option<Duration> {
    (!self.capture).then_some(charliebot_agents::transport::silence::TURN_NO_OUTPUT_LIMIT)
  }

  /// The process of a login with a `data_home` reads and writes that login's data directory. The host's own login adds
  /// no variable.
  fn child_env(&self, mut env: Env) -> anyhow::Result<Env> {
    env.extend(login_env(self.data_home.as_deref()));
    Ok(env)
  }

  /// An ACP turn's prompt is the framed text the handshake's `session/prompt` carries. A captured run's prompt rides
  /// its prompt file, so it has no stdin payload.
  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    if self.capture {
      None
    } else {
      Some(framed_prompt(self.instructions_content.as_deref(), prompt))
    }
  }

  fn midturn_run_id(&self) -> Option<String> {
    if self.capture { None } else { self.midturn_run_id.clone() }
  }

  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    if self.capture { None } else { Some(Arc::clone(&self.midturn)) }
  }

  /// An ACP turn's stdin is the run's named pipe, which the handshake writes through and mid-turn offers reuse. A
  /// captured run reads no stdin.
  fn input_is_fifo(&self) -> bool {
    !self.capture
  }

  /// The ACP handshake — `initialize`, `session/new` or `session/load`, then `session/set_config_option` for bypass —
  /// and the initial prompt as the session's first `session/prompt`. The session is the stored one a turn resumes, or
  /// a new one.
  fn write_stdin_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
    cwd: &Path,
    transport_dir: Option<&Path>,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    if self.capture {
      return None;
    }
    let setup = SessionSetup::SetConfigOption {
      config_id: BYPASS_CONFIG_ID.to_string(),
      value: json!(BYPASS_CONFIG_VALUE),
    };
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
      "devin",
    ))
  }

  /// Each answered prompt may end the turn; the delivery state settles the candidate end the codec signaled.
  fn on_event<'a>(&'a self, _event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    if self.capture {
      return None;
    }
    let state = Arc::clone(&self.midturn);
    Some(Box::pin(async move { state.settle_turn().await }))
  }

  fn finish_final_stdout(
    &self,
    transport_dir: Option<&Path>,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
  ) -> FinalStdoutOutcome {
    self.finish(transport_dir, stdout, stderr, exit_code)
  }
}

/// The message of a nonzero exit: Devin's stderr text, so its quota message reaches the turn's error.
fn nonzero_exit_message(stderr: &str, exit_code: i32) -> String {
  let text = str_methods::strip(stderr);
  if text.is_empty() {
    format!("devin exited {exit_code} with no stderr output")
  } else {
    format!("devin exited {exit_code}: {text}")
  }
}

#[cfg(test)]
fn retry_after_error(error_text: &str) -> Option<RetryAfter> {
  retry_after_error_at(error_text, OffsetDateTime::now_utc(), false)
}

fn retry_after_error_at(
  error_text: &str,
  now: OffsetDateTime,
  waits_alone: bool,
) -> Option<RetryAfter> {
  if !RETRYABLE_ERROR_KEY.is_match(error_text) {
    return None;
  }
  let reset = provider_refusal::stated_reset(error_text, now)?;
  // The dialect waits these out on the run's session, so the refusal reaches a caller only once its waits are used up.
  let bound =
    if waits_alone { provider_refusal::MAX_WAIT_ALONE } else { provider_refusal::MAX_WAIT };
  let waited_in_run = UNAVAILABLE_ERROR_KIND.is_match(error_text)
    && match RateLimit::of(error_text) {
      Some(RateLimit::Request) => true,
      Some(RateLimit::FreeModel) => reset.after <= bound,
      None => false,
    };
  Some(RetryAfter { after: reset.after, resets_at: reset.resets_at, waited_in_run })
}

#[cfg(test)]
mod tests;
