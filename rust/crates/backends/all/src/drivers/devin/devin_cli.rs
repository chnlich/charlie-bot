//! The devin command, its prompt and export files, and the reading of its final output.
//!
//! `devin --print` writes the final answer to stdout and the turn's trajectory to the export file. The runner hands
//! over stdout once the process has exited, and `export` turns the trajectory into events.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Context;
use charliebot_agents::cli_base::{CapturedEvents, finished, framed_prompt};
use charliebot_agents::event_builders::make_error_event;
use charliebot_agents::foreground::devin_config::{
  devin_session_database, devin_session_database_in, session_devin_config_path,
  user_devin_config_path, write_devin_config,
};
use charliebot_core::str_methods;
use charliebot_services::backend::{
  Env, FinalStdoutOutcome, LaunchArgs, RetryAfter, Translate, TransportKind,
};
use regex::Regex;
use serde_json::Value;
use time::{Date, Month, OffsetDateTime, Time};

use super::export;
use super::options::login_env;
use crate::shared::cli_driver::CliDriver;

/// The prompt file of a turn, in the run's log directory.
const PROMPT_FILE_NAME: &str = "devin_prompt.md";
/// The export file the CLI writes after the turn, in the run's log directory.
const EXPORT_FILE_NAME: &str = "devin_export.json";
static RETRYABLE_ERROR_KEY: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#""cognition\.ai/retryable"\s*:\s*true\b"#)
    .expect("the Devin retryable-key pattern is valid")
});
static RESET_SECONDS: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)\breset in\s+(\d+)\s+seconds\b")
    .expect("the Devin reset-duration pattern is valid")
});
static RESET_DAILY: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"(?i)\breset in\s+(\d+)\s+hours?\s+(\d+)\s+minutes?\s+\(at\s+([A-Za-z]{3})\s+(\d{1,2})\s+(\d{2}):(\d{2})\s+UTC\)",
  )
  .expect("the Devin daily-reset pattern is valid")
});

/// The `devin --print` backend of one launch.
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
}

impl DevinBackend {
  /// The backend of one launch. `devin_bin` is the resolved CLI, `model` is the option's model id and `data_home` is the
  /// option's login directory, when it names one.
  pub fn from_launch(
    devin_bin: String,
    model: &str,
    data_home: Option<PathBuf>,
    launch: LaunchArgs,
  ) -> Self {
    let session_database = match &data_home {
      Some(dir) => Ok(devin_session_database_in(dir)),
      None => devin_session_database(),
    };
    Self {
      devin_bin,
      model: model.to_string(),
      instructions_content: launch.instructions_content.filter(|content| !content.is_empty()),
      resume_session_id: launch.resume_session_id.filter(|id| !id.is_empty()),
      extra_flags: launch.extra_flags,
      user_config: user_devin_config_path(),
      session_database,
      data_home,
    }
  }

  /// The print-mode command of one turn. `--export` and `--resume` bind their value with `=`, so the optional-value
  /// flags cannot take the next argument as their value. `--respect-workspace-trust` takes `false` as the next
  /// argument, so a fresh worker or session directory runs without a trust refusal. `--print` comes last, because its
  /// optional value would take the argument after it. The prompt comes from the prompt file, and the config is the
  /// per-launch file in the CharlieBot session directory that carries the foreground cap.
  fn argv(&self, prompt_file: &Path, export_file: &Path, config_file: &Path) -> Vec<String> {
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
    retry_after_error(error_text)
  }

  /// The command that reads the framed prompt file written into the run's log directory. The prompt file is
  /// the only carrier of the instructions: the type writes no instructions file in the working directory. The
  /// per-launch config is written beside it, from the user's Devin config and the foreground cap's hook.
  fn command(&self, prompt: &str, transport_dir: Option<&Path>) -> anyhow::Result<Vec<String>> {
    let run_dir = transport_dir.context("the devin turn has no log directory")?;
    let prompt_file = run_dir.join(PROMPT_FILE_NAME);
    fs::write(&prompt_file, framed_prompt(self.instructions_content.as_deref(), prompt))
      .with_context(|| format!("writing the devin prompt file {}", prompt_file.display()))?;
    let config_file = session_devin_config_path(run_dir).with_context(|| {
      format!("locating the Devin config for session run {}", run_dir.display())
    })?;
    let user_config = self.user_config.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
    write_devin_config(&config_file, user_config)
      .with_context(|| format!("writing the devin config {}", config_file.display()))?;
    Ok(self.argv(&prompt_file, &run_dir.join(EXPORT_FILE_NAME), &config_file))
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(CapturedEvents)
  }

  fn transport(&self) -> TransportKind {
    TransportKind::FinalStdout
  }

  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    let database = self.session_database.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Some(database.clone()))
  }

  fn session_store_model(&self) -> Option<&str> {
    Some(&self.model)
  }

  /// The process of a login with a `data_home` reads and writes that login's data directory. The host's own login adds
  /// no variable.
  fn child_env(&self, mut env: Env) -> anyhow::Result<Env> {
    env.extend(login_env(self.data_home.as_deref()));
    Ok(env)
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

fn retry_after_error(error_text: &str) -> Option<RetryAfter> {
  retry_after_error_at(error_text, OffsetDateTime::now_utc())
}

fn retry_after_error_at(error_text: &str, now: OffsetDateTime) -> Option<RetryAfter> {
  if !RETRYABLE_ERROR_KEY.is_match(error_text) {
    return None;
  }
  if let Some(captures) = RESET_DAILY.captures(error_text) {
    let hours = captures.get(1)?.as_str().parse::<u64>().ok()?;
    let minutes = captures.get(2)?.as_str().parse::<u64>().ok()?;
    let seconds = hours.checked_mul(3600)?.checked_add(minutes.checked_mul(60)?)?;
    let after = Duration::from_secs(seconds);
    let expected = now.checked_add(time::Duration::try_from(after).ok()?)?;
    let month = month(captures.get(3)?.as_str())?;
    let day = captures.get(4)?.as_str().parse::<u8>().ok()?;
    let hour = captures.get(5)?.as_str().parse::<u8>().ok()?;
    let minute = captures.get(6)?.as_str().parse::<u8>().ok()?;
    let resets_at = [now.year() - 1, now.year(), now.year() + 1]
      .into_iter()
      .filter_map(|year| {
        let date = Date::from_calendar_date(year, month, day).ok()?;
        let time = Time::from_hms(hour, minute, 0).ok()?;
        Some(date.with_time(time).assume_utc())
      })
      .min_by_key(|candidate| (candidate.unix_timestamp() - expected.unix_timestamp()).abs())?;
    return Some(RetryAfter { after, resets_at });
  }
  let seconds = RESET_SECONDS.captures(error_text)?.get(1)?.as_str().parse::<u64>().ok()?;
  let after = Duration::from_secs(seconds);
  let resets_at = now.checked_add(time::Duration::try_from(after).ok()?)?;
  Some(RetryAfter { after, resets_at })
}

fn month(name: &str) -> Option<Month> {
  match name.to_ascii_lowercase().as_str() {
    "jan" => Some(Month::January),
    "feb" => Some(Month::February),
    "mar" => Some(Month::March),
    "apr" => Some(Month::April),
    "may" => Some(Month::May),
    "jun" => Some(Month::June),
    "jul" => Some(Month::July),
    "aug" => Some(Month::August),
    "sep" => Some(Month::September),
    "oct" => Some(Month::October),
    "nov" => Some(Month::November),
    "dec" => Some(Month::December),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;
  use std::path::Path;
  use std::sync::{Arc, Mutex};

  use charliebot_agents::one_shot::frame_system_prompt;
  use charliebot_agents::runner::{AgentRunner, RunOutcome, RunRequest};
  use charliebot_agents::transport::cgroup::{SessionCgroupConfig, use_fake_cgroup_hierarchy};
  use charliebot_agents::transport::final_stdout;
  use charliebot_core::cgroup::{AGENTS_SLICE, user_slice_dir};
  use charliebot_services::RuntimeHooks;
  use charliebot_services::child_env::AgentBaseEnvironment;

  use super::*;
  use crate::shared::cli_driver::CliBackend;

  const FIXTURE: &str = include_str!("../../../tests/fixtures/export.json");
  const ANSWER: &str = "The number is 41.";
  const SESSION_ID: &str = "devin-session-7f3a";

  fn backend(launch: LaunchArgs) -> DevinBackend {
    let mut backend =
      DevinBackend::from_launch("/synthetic/bin/devin".to_string(), "swe-2-test", None, launch);
    backend.session_database = Ok(PathBuf::from("/synthetic/devin/sessions.db"));
    backend
  }

  /// The backend of one launch as the runner drives it: the driver with the launch's log directory.
  fn cli(launch: LaunchArgs) -> CliBackend<DevinBackend> {
    let transport_dir = launch.log_dir.clone();
    CliBackend::new(backend(launch), transport_dir)
  }

  fn launch(log_dir: Option<&Path>, resume: Option<&str>) -> LaunchArgs {
    LaunchArgs {
      resume_session_id: resume.map(str::to_string),
      log_dir: log_dir.map(Path::to_path_buf),
      ..Default::default()
    }
  }

  /// The fake `devin` of a test: the stand-in script, linked as `devin` in `root`, with the files the test names
  /// staged beside it. The script records its argv there and reads the staged files it finds.
  fn stage_devin(root: &Path, files: &[(&str, &str)]) {
    symlink(
      Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_devin.sh"),
      root.join("devin"),
    )
    .unwrap();
    for (name, text) in files {
      fs::write(root.join(name), text).unwrap();
    }
  }

  /// The argv the fake `devin` recorded, without its program name.
  fn recorded_argv(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("argv.txt")).unwrap().lines().map(str::to_string).collect()
  }

  fn recorded_call_argv(root: &Path, call: usize) -> Vec<String> {
    fs::read_to_string(root.join(format!("call-{call}-argv.txt")))
      .unwrap()
      .lines()
      .map(str::to_string)
      .collect()
  }

  /// The fake-program helper that cargo builds beside this test binary. The final-stdout supervisor is a separate
  /// process, and `CARGO_BIN_EXE_*` names only this package's binaries.
  fn fake_program_bin() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("the test binary path");
    exe
      .ancestors()
      .skip(1)
      .map(|directory| directory.join("fake_program"))
      .find(|candidate| candidate.is_file())
      .expect(
        "cargo builds the fake-program helper into the target directory that holds the test binary",
      )
  }

  /// One turn run through the agent runner: what the runner returned, the events it emitted before it returned, and
  /// the pid of the process it spawned.
  struct TurnRun {
    result: anyhow::Result<RunOutcome>,
    events: Vec<Value>,
    pid: Option<u32>,
  }

  fn session_run_dir(root: &Path, run_id: &str) -> PathBuf {
    root.join("sessions/synthetic-session/data/runs").join(run_id)
  }

  async fn run_turn(
    root: &Path,
    launch: LaunchArgs,
    cgroup_config: SessionCgroupConfig,
  ) -> TurnRun {
    let devin_bin = root.join("devin").display().to_string();
    let user_config = root.join("home/.config/devin/config.json");
    fs::create_dir_all(user_config.parent().unwrap()).unwrap();
    fs::write(&user_config, "{}\n").unwrap();
    let mut backend = DevinBackend::from_launch(devin_bin, "swe-2-test", None, launch.clone());
    backend.user_config = Ok(user_config);
    backend.session_database = Ok(root.join("devin-sessions.db"));
    let runner =
      AgentRunner::new("devin", Box::new(CliBackend::new(backend, launch.log_dir.clone())), launch);
    let mut request = RunRequest::new(
      "Pick the number in number.txt.".into(),
      root.to_path_buf(),
      AgentBaseEnvironment {
        values: charliebot_agents::gh_wrapper::stub_environment(root, "/bin:/usr/bin"),
      },
      cgroup_config,
      Arc::new(RuntimeHooks::new()),
    );
    // The supervisor is the helper binary. It runs the backend's `devin` path as the child it supervises.
    request.final_stdout_supervisor = Some(fake_program_bin());
    let pid_slot = Arc::new(Mutex::new(None));
    let recorded_pid = pid_slot.clone();
    request.on_spawn = Some(Arc::new(move |identity| {
      let recorded_pid = recorded_pid.clone();
      Box::pin(async move {
        *recorded_pid.lock().unwrap() = Some(identity.pid);
        Ok(())
      })
    }));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = seen.clone();
    request.on_event = Arc::new(move |event| {
      let events = events.clone();
      Box::pin(async move {
        events.lock().unwrap().push(event);
        Ok(())
      })
    });
    let result = runner.run(request).await;
    let events = seen.lock().unwrap().clone();
    let pid = *pid_slot.lock().unwrap();
    TurnRun { result, events, pid }
  }

  #[test]
  fn the_first_and_resume_turn_argv_pass_the_trust_flag_and_bind_the_other_values() {
    let prompt = Path::new("/synthetic/logs/devin_prompt.md");
    let export = Path::new("/synthetic/logs/devin_export.json");
    let config = Path::new("/synthetic/logs/devin_config.json");
    assert_eq!(
      backend(launch(None, None)).argv(prompt, export, config),
      [
        "/synthetic/bin/devin",
        "--prompt-file=/synthetic/logs/devin_prompt.md",
        "--permission-mode=dangerous",
        "--respect-workspace-trust",
        "false",
        "--model=swe-2-test",
        "--config=/synthetic/logs/devin_config.json",
        "--export=/synthetic/logs/devin_export.json",
        "--print",
      ]
    );
    assert_eq!(
      backend(launch(None, Some(SESSION_ID))).argv(prompt, export, config),
      [
        "/synthetic/bin/devin",
        "--prompt-file=/synthetic/logs/devin_prompt.md",
        "--permission-mode=dangerous",
        "--respect-workspace-trust",
        "false",
        "--model=swe-2-test",
        "--config=/synthetic/logs/devin_config.json",
        "--resume=devin-session-7f3a",
        "--export=/synthetic/logs/devin_export.json",
        "--print",
      ]
    );
  }

  #[test]
  fn a_data_home_sets_the_process_env_and_the_session_store_of_its_login() {
    let data_home = PathBuf::from("/synthetic/devin-login");
    let login = DevinBackend::from_launch(
      "/synthetic/bin/devin".to_string(),
      "swe-2-test",
      Some(data_home.clone()),
      launch(None, None),
    );
    assert_eq!(
      CliDriver::child_env(&login, Env::new()).unwrap(),
      Env::from([("XDG_DATA_HOME".to_string(), "/synthetic/devin-login".to_string())])
    );
    assert_eq!(login.session_database.as_ref().unwrap(), &data_home.join("devin/cli/sessions.db"));

    let host_login = backend(launch(None, None));
    assert!(CliDriver::child_env(&host_login, Env::new()).unwrap().is_empty());
  }

  #[test]
  fn retry_after_reads_only_marked_devin_resets() {
    let incident = r#"devin exited 1: Error: Agent error: Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 22 seconds (at 01:19 UTC).: {
  "cognition.ai/errorKind": "unavailable",
  "cognition.ai/retryable": true
}"#;
    assert_eq!(retry_after_error(incident).map(|retry| retry.after), Some(Duration::from_secs(22)));
    assert_eq!(retry_after_error(r#"Reached free model rate limit. reset in 22 seconds."#), None);
    assert_eq!(
      retry_after_error(r#"{"cognition.ai/retryable": true} Reached free model rate limit."#),
      None
    );
    assert_eq!(
      retry_after_error(r#"{"cognition.ai/retryable": true} reset in 600 seconds."#)
        .map(|retry| retry.after),
      Some(Duration::from_secs(600))
    );
  }

  #[test]
  fn the_daily_reset_keeps_its_absolute_time_separate_from_the_wait_duration() {
    use time::format_description::well_known::Rfc3339;

    let now = OffsetDateTime::parse("2026-11-07T08:19:00Z", &Rfc3339).unwrap();
    let incident = r#"Your limit will reset in 15 hours 42 minutes (at Nov 8 00:01 UTC).: {
  "cognition.ai/errorKind": "unavailable",
  "cognition.ai/retryable": true
}"#;

    let retry = retry_after_error_at(incident, now).unwrap();

    assert_eq!(retry.after, Duration::from_secs(15 * 60 * 60 + 42 * 60));
    assert_eq!(
      charliebot_store::metadata::UtcDateTime::from(retry.resets_at),
      charliebot_store::metadata::UtcDateTime::parse("2026-11-08T00:01:00Z").unwrap()
    );
  }

  #[test]
  fn the_prompt_file_holds_the_framed_instructions_and_the_message() {
    let root = tempfile::tempdir().unwrap();
    let run_dir = session_run_dir(root.path(), "run-1");
    fs::create_dir_all(&run_dir).unwrap();
    let prompt_file = run_dir.join(PROMPT_FILE_NAME);

    let mut instructed = backend(LaunchArgs {
      instructions_content: Some("Build stuff.".to_string()),
      ..Default::default()
    });
    let user_config = root.path().join("user_devin_config.json");
    instructed.user_config = Ok(user_config.clone());
    instructed.session_database = Ok(root.path().join("devin-sessions.db"));
    let argv = CliDriver::command(&instructed, "do the work", Some(&run_dir)).unwrap();
    assert_eq!(
      fs::read_to_string(&prompt_file).unwrap(),
      frame_system_prompt("Build stuff.", "do the work")
    );
    assert_eq!(argv[1], format!("--prompt-file={}", prompt_file.display()));
    assert_eq!(
      argv[6],
      format!(
        "--config={}",
        root.path().join("sessions/synthetic-session/devin_config.json").display()
      )
    );

    let mut plain = backend(launch(None, None));
    plain.user_config = Ok(user_config);
    CliDriver::command(&plain, "just the message", Some(&run_dir)).unwrap();
    assert_eq!(fs::read_to_string(&prompt_file).unwrap(), "just the message");
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_turn_runs_devin_in_print_mode_and_emits_the_export_events() {
    let root = tempfile::tempdir().unwrap();
    stage_devin(root.path(), &[("export.json", FIXTURE), ("answer.txt", "The number is 41.\n")]);
    let logs = session_run_dir(root.path(), "run-1");
    let run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    assert_eq!(run.result.unwrap().exit_code, Some(0));

    let logs_text = logs.display();
    let config_file = root.path().join("sessions/synthetic-session/devin_config.json");
    assert_eq!(
      recorded_argv(root.path()),
      [
        format!("--prompt-file={logs_text}/devin_prompt.md"),
        "--permission-mode=dangerous".to_string(),
        "--respect-workspace-trust".to_string(),
        "false".to_string(),
        "--model=swe-2-test".to_string(),
        format!("--config={}", config_file.display()),
        format!("--export={logs_text}/devin_export.json"),
        "--print".to_string(),
      ]
    );
    assert_eq!(run.events, export::turn_events(FIXTURE, ANSWER).unwrap());
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_resumed_turn_passes_the_native_session_id() {
    let root = tempfile::tempdir().unwrap();
    stage_devin(root.path(), &[("export.json", FIXTURE), ("answer.txt", ANSWER)]);
    let logs = session_run_dir(root.path(), "run-1");
    run_turn(root.path(), launch(Some(&logs), Some(SESSION_ID)), SessionCgroupConfig::disabled())
      .await
      .result
      .unwrap();
    assert!(recorded_argv(root.path()).contains(&format!("--resume={SESSION_ID}")));
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_missing_export_fails_the_turn_and_names_its_path() {
    let root = tempfile::tempdir().unwrap();
    stage_devin(root.path(), &[("answer.txt", ANSWER)]);
    let logs = session_run_dir(root.path(), "run-1");
    let run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    let error = run.result.unwrap_err().to_string();
    let export_path = logs.join(EXPORT_FILE_NAME);
    assert!(
      error.contains(&export_path.display().to_string()),
      "the error names the export path: {error}"
    );
    assert_eq!(run.events.len(), 1);
    assert_eq!(run.events[0]["type"], "error");
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn an_export_without_a_session_id_fails_the_turn() {
    let root = tempfile::tempdir().unwrap();
    let without_session = FIXTURE.replace("\"session_id\": \"devin-session-7f3a\",", "");
    stage_devin(root.path(), &[("export.json", without_session.as_str()), ("answer.txt", ANSWER)]);
    let logs = session_run_dir(root.path(), "run-1");
    let run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    let error = run.result.unwrap_err().to_string();
    assert!(
      error.contains("devin export has no session_id"),
      "the error names the missing field: {error}"
    );
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn an_export_without_a_user_step_fails_the_turn_and_names_the_file() {
    let root = tempfile::tempdir().unwrap();
    let without_user = FIXTURE.replace("\"source\": \"user\"", "\"source\": \"system\"");
    stage_devin(root.path(), &[("export.json", without_user.as_str()), ("answer.txt", ANSWER)]);
    let logs = session_run_dir(root.path(), "run-1");
    let run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    let error = run.result.unwrap_err().to_string();
    assert!(
      error.contains("devin export has no user step and no compaction summary"),
      "the error names the cause: {error}"
    );
    let export_path = logs.join(EXPORT_FILE_NAME);
    assert!(
      error.contains(&export_path.display().to_string()),
      "the error names the export path: {error}"
    );
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_current_turn_agent_step_without_metrics_fails_the_turn_and_names_the_file() {
    let root = tempfile::tempdir().unwrap();
    let mut export: Value = serde_json::from_str(FIXTURE).unwrap();
    let last_step = export["steps"].as_array_mut().unwrap().last_mut().unwrap();
    last_step.as_object_mut().unwrap().remove("metrics");
    let without_metrics = export.to_string();
    stage_devin(root.path(), &[("export.json", without_metrics.as_str()), ("answer.txt", ANSWER)]);
    let logs = session_run_dir(root.path(), "run-1");
    let run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    let error = run.result.unwrap_err().to_string();
    assert!(
      error.contains("an agent step without metrics"),
      "the error names the missing metrics: {error}"
    );
    let export_path = logs.join(EXPORT_FILE_NAME);
    assert!(
      error.contains(&export_path.display().to_string()),
      "the error names the export path: {error}"
    );
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_nonzero_exit_fails_the_turn_with_devins_stderr() {
    let root = tempfile::tempdir().unwrap();
    stage_devin(
      root.path(),
      &[("stderr.txt", "Error: Usage limit reached. Try again later.\n"), ("exit_code", "1")],
    );
    let logs = session_run_dir(root.path(), "run-1");
    let run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    assert_eq!(run.result.unwrap().exit_code, Some(1));
    assert_eq!(run.events.len(), 1);
    assert_eq!(run.events[0]["type"], "error");
    assert_eq!(
      run.events[0]["message"],
      "devin exited 1: Error: Usage limit reached. Try again later."
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn the_fake_devin_returns_staged_responses_and_records_each_argv() {
    let root = tempfile::tempdir().unwrap();
    let responses = root.path().join("responses");
    let first = responses.join("1");
    let second = responses.join("2");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(first.join("stderr.txt"), "rate limit\n").unwrap();
    fs::write(first.join("exit_code"), "1").unwrap();
    fs::write(second.join("export.json"), FIXTURE).unwrap();
    fs::write(second.join("answer.txt"), ANSWER).unwrap();
    stage_devin(root.path(), &[]);
    let logs = session_run_dir(root.path(), "run-1");

    let first_run =
      run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
    assert_eq!(first_run.result.unwrap().exit_code, Some(1));
    let second_run =
      run_turn(root.path(), launch(Some(&logs), Some(SESSION_ID)), SessionCgroupConfig::disabled())
        .await;
    assert_eq!(second_run.result.unwrap().exit_code, Some(0));

    assert_eq!(
      recorded_call_argv(root.path(), 1).iter().filter(|arg| arg.starts_with("--resume=")).count(),
      0
    );
    assert!(recorded_call_argv(root.path(), 2).contains(&format!("--resume={SESSION_ID}")));
    assert!(recorded_argv(root.path()).contains(&format!("--resume={SESSION_ID}")));
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn a_devin_launch_joins_the_session_cgroup_of_its_session() {
    use_fake_cgroup_hierarchy();
    let root = tempfile::tempdir().unwrap();
    stage_devin(root.path(), &[("export.json", FIXTURE), ("answer.txt", ANSWER)]);
    let base = root.path().join("user@1001.service");
    let slice = user_slice_dir(&base, AGENTS_SLICE);
    fs::create_dir_all(&slice).unwrap();
    fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
    let session_cgroup = slice.join("charliebot-sess-devincgr");
    fs::create_dir_all(&session_cgroup).unwrap();
    for name in [
      "cgroup.procs",
      "cgroup.threads",
      "cgroup.subtree_control",
      "memory.max",
      "memory.swap.max",
      "pids.max",
    ] {
      fs::write(session_cgroup.join(name), "").unwrap();
    }
    let config = SessionCgroupConfig {
      base_dir: base,
      memory_max_mb: 64,
      swap_max_mb: 0,
      tasks_max: 0,
      enable_cpu_weight: false,
      enable_io_weight: false,
    };
    let cgroup_launch = LaunchArgs {
      log_dir: Some(session_run_dir(root.path(), "run-1")),
      cgroup_session_id: Some("devincgr-session".to_string()),
      ..Default::default()
    };
    let run = run_turn(root.path(), cgroup_launch, config).await;
    run.result.unwrap();
    let pid = run.pid.expect("the spawn recorded the spawned process");
    assert_eq!(
      fs::read_to_string(session_cgroup.join("cgroup.procs")).unwrap().trim(),
      pid.to_string()
    );
  }

  #[test]
  fn a_recovered_capture_finishes_from_the_directory_it_was_launched_with() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(EXPORT_FILE_NAME), FIXTURE).unwrap();
    fs::write(root.path().join(charliebot_store::run_records::STDOUT_LOG_NAME), ANSWER).unwrap();
    fs::write(root.path().join(charliebot_store::run_records::STDERR_LOG_NAME), "").unwrap();
    let mut recovered = cli(launch(Some(root.path()), None));
    let outcome = final_stdout::materialize(&mut recovered, root.path(), Some(0)).unwrap();
    assert_eq!(outcome.guard_error, None);
    assert_eq!(outcome.events, export::turn_events(FIXTURE, ANSWER).unwrap());
  }
}
