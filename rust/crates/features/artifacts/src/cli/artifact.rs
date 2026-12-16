//! The `charliebot artifact` verbs.
//!
//! `check` runs a genre's mechanical assertions, prints one line per outcome, and — once every assertion passed and
//! `--assertions-only` was not given — prints the rule-text hint of each marked block (`rule_text_judge`), then runs the
//! cold read. The cold read follows the session's profile. A manager
//! session starts the taste-match check of the page's open decisions and delegates a cold-read child over
//! `/api/internal/delegate`, then prints the started lines. A worker session or one with no session identity runs the
//! probe in the foreground, records the read in the page's session, and prints the report body; a record the server
//! refuses for an ended run keeps the read for the rerun (`kept_read`). A `waiting` page has no cold read here:
//! `web status set` runs it with the item, so `check` skips that step and prints a note. `wrap` assembles a genre page
//! and can pre-render its math.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_agents::cli_host::{CliHost, LazyHost};
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::{event_types, paths, text_repr, timefmt};
use charliebot_store::layout;
use charliebot_store::metadata::{
  COLD_READ_FIELD, COLD_READ_GENRE_FIELD, COLD_READ_PAGE_PATH_FIELD, COLD_READ_TRIGGER_FIELD, TASK_TYPE_FIELD,
  TaskProfile, TaskType,
};
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_reread;
use charliebot_tasks::routes as task_routes;
use charliebot_tasks::{cold_read_shorthand, reader_vocabulary};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde_json::{Value, json};

use super::kept_read::{self, ProbeResult};
use crate::{artifact_check, rule_text_judge, taste_gate};

#[derive(Parser)]
#[command(name = "artifact", about = "Artifact checks")]
struct ArtifactCli {
  #[command(subcommand)]
  command: ArtifactCommand,
}

#[derive(Subcommand)]
enum ArtifactCommand {
  /// Run a genre's assertions and applicable read on a local file
  ///
  /// A check whose read is refused its record because its run has ended (a check run by a trigger job after the
  /// worker's turn ended) prints the report, keeps the read, and exits 1. Rerun the same check in the woken turn: it
  /// records the kept read without a cold read.
  Check(CheckArgs),
  /// Assemble a genre page from a content fragment
  Wrap(super::wrap::WrapArgs),
}

#[derive(Args)]
struct CheckArgs {
  /// Artifact path as an ordinary filesystem path (absolute or cwd-relative)
  file: String,
  /// Genre the page claims to follow
  #[arg(long, value_enum)]
  genre: artifact_check::Genre,
  /// Chat message that triggered the page (question 6 verbatim). Required unless --assertions-only, except for a
  /// waiting page, whose cold read runs at `web status set`
  #[arg(long)]
  trigger: Option<String>,
  /// Run the assertions alone, skipping the cold read
  #[arg(long)]
  assertions_only: bool,
}

/// The process inputs a check reads besides its arguments. These are the profile home, the cwd that may name a
/// session, the server-written session variable, and the checkout whose `prompts/` the assertions and the probe read.
struct CheckInputs {
  pub home: PathBuf,
  pub cwd: PathBuf,
  pub session_env: Option<String>,
  pub repo_root: PathBuf,
}

/// One check's printed bytes and exit code.
struct CheckOutput {
  pub stdout: String,
  pub exit: i32,
}

/// A check that finished, or one whose cold read failed after the assertion lines were printed.
enum CheckOutcome {
  Done(CheckOutput),
  Failed { stdout: String, exit: CliExit },
}

/// The `charliebot artifact` entry point: parse the arguments and run one verb. Parser errors print and exit on
/// their own (argparse-compatible: help 0, usage error 2).
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let command = with_infer_long_args(ArtifactCli::command());
  let argv = std::iter::once(OsString::from("charliebot artifact")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli = ArtifactCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");
  match cli.command {
    ArtifactCommand::Check(args) => match check(&args, host)? {
      // The assertion lines print before a later failure.
      CheckOutcome::Failed { stdout, exit } => {
        print!("{stdout}");
        flush_stdout()?;
        Err(exit)
      }
      CheckOutcome::Done(output) => {
        print!("{}", output.stdout);
        flush_stdout()?;
        std::process::exit(output.exit);
      }
    },
    ArtifactCommand::Wrap(wrap_args) => {
      print!("{}", super::wrap::run(&wrap_args, args)?);
      flush_stdout()
    }
  }
}

fn flush_stdout() -> Result<(), CliExit> {
  use std::io::Write as _;
  std::io::stdout().flush().map_err(|error| CliExit::error(error.to_string()))
}

impl CheckInputs {
  /// The running process's inputs.
  fn from_process(host: &CliHost) -> Result<CheckInputs, CliExit> {
    let cwd = std::env::current_dir().map_err(|error| CliExit::error(error.to_string()))?;
    Ok(CheckInputs {
      home: host.cfg.charliebot_home.clone(),
      cwd,
      session_env: std::env::var(charliebot_core::run_token::SESSION_ID_ENV).ok().filter(|value| !value.is_empty()),
      repo_root: host.repo_root.clone(),
    })
  }
}

/// The printed note in place of a waiting page's cold read, which `web status set` runs with the item.
const WAITING_COLD_READ_NOTE: &str = "cold read not run: a waiting page's cold read runs at `charliebot web status set`, which reads the item with its page\n";

/// Whether a check of these arguments runs the cold read here. A waiting page's cold read runs at `web status set`.
fn runs_cold_read(args: &CheckArgs) -> bool {
  !args.assertions_only && args.genre != artifact_check::Genre::Waiting
}

/// The assertion lines, then the cold read the session's shape selects.
fn check(args: &CheckArgs, lazy_host: &LazyHost) -> Result<CheckOutcome, CliExit> {
  if args.trigger.is_none() && runs_cold_read(args) {
    return Err(CliExit::usage(format!("--genre {} requires --trigger unless --assertions-only is given", args.genre)));
  }
  let artifact = resolve_path(Path::new(&args.file))?;
  if !artifact.is_file() {
    return Err(CliExit::error(format!("artifact not found: {}", args.file)));
  }
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let inputs = CheckInputs::from_process(host)?;
  let mut ask_judge = |block: &str| rule_text_judge::ask_judge(host, block);
  close_renderer_after(check_with_host(args, &artifact, host, &inputs, &mut ask_judge))
}

/// Closes the process's headless renderer when a check returns, on every path. A check that passed fails when the close
/// fails; a check that failed keeps its own error, and the close error is logged.
fn close_renderer_after(outcome: Result<CheckOutcome, CliExit>) -> Result<CheckOutcome, CliExit> {
  let Err(error) = crate::headless_render::close_renderer() else {
    return outcome;
  };
  match outcome {
    Ok(CheckOutcome::Done(output)) if output.exit == 0 => {
      Ok(CheckOutcome::Failed { stdout: output.stdout, exit: CliExit::error(format!("{error:#}")) })
    }
    other => {
      tracing::error!(error = format!("{error:#}"), "headless_renderer_close_failed_after_check");
      other
    }
  }
}

/// The check of `artifact`: its assertions, then, unless `--assertions-only`, the rule-text hint and the cold read. The
/// judge `ask_judge` answers each marked rule-text block of the page.
fn check_with_host(
  args: &CheckArgs,
  artifact: &Path,
  host: &CliHost,
  inputs: &CheckInputs,
  ask_judge: &mut dyn FnMut(&str) -> anyhow::Result<String>,
) -> Result<CheckOutcome, CliExit> {
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("could not start the assertion runtime: {error}")))?;
  let outcomes = runtime
    .block_on(artifact_check::run_assertions(
      args.genre,
      artifact.to_path_buf(),
      &host.cfg,
      inputs.repo_root.clone(),
      None,
      &host.registry,
    ))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;

  let mut stdout = String::new();
  let mut failed = 0;
  for outcome in &outcomes {
    if outcome.passed {
      stdout.push_str(&format!("ok {}", outcome.name));
      if !outcome.detail.is_empty() {
        stdout.push(' ');
        stdout.push_str(&outcome.detail);
      }
    } else {
      failed += 1;
      stdout.push_str(&format!("FAIL {}: {}", outcome.name, outcome.detail));
    }
    stdout.push('\n');
  }
  if failed > 0 {
    return Ok(CheckOutcome::Done(CheckOutput { stdout, exit: 1 }));
  }
  if args.assertions_only {
    return Ok(CheckOutcome::Done(CheckOutput { stdout, exit: 0 }));
  }
  match rule_text_judge::hint_for_file(artifact, ask_judge) {
    Ok(hint) => stdout.push_str(&hint),
    Err(error) => return Ok(CheckOutcome::Failed { stdout, exit: CliExit::error(format!("{error:#}")) }),
  }

  if let Some(session_id) = session_identity(&host.cfg, inputs) {
    let profile = match session_profile(&host.cfg, &session_id) {
      Ok(profile) => profile,
      Err(exit) => return Ok(CheckOutcome::Failed { stdout, exit }),
    };
    if profile == TaskProfile::Manager.as_str() {
      return match delegate_manager_checks(host, args, artifact, &session_id, inputs) {
        Ok(line) => {
          stdout.push_str(&line);
          Ok(CheckOutcome::Done(CheckOutput { stdout, exit: 0 }))
        }
        Err(exit) => Ok(CheckOutcome::Failed { stdout, exit }),
      };
    }
  }
  if !runs_cold_read(args) {
    stdout.push_str(WAITING_COLD_READ_NOTE);
    return Ok(CheckOutcome::Done(CheckOutput { stdout, exit: 0 }));
  }
  let trigger = args.trigger.as_deref().expect("a check that runs the cold read requires --trigger");
  let home = &host.cfg.charliebot_home;
  let genre = args.genre.as_str();
  let result = match kept_read::read_or_kept(home, artifact, genre, trigger, || {
    read_until_readable(|budget| run_probe(&runtime, host, artifact, trigger, budget))
  }) {
    Ok(result) => result,
    Err(exit) => return Ok(CheckOutcome::Failed { stdout, exit }),
  };
  let recorded = kept_read::record(home, artifact, genre, trigger, &result);
  Ok(finish_read(stdout, artifact, &result, recorded))
}

/// The finished read's report, after the assertion lines. The report prints even when the record fails, and a failed
/// record fails the check.
fn finish_read(mut stdout: String, artifact: &Path, read: &ProbeResult, recorded: Result<(), CliExit>) -> CheckOutcome {
  stdout.push_str(&cold_read::format_report(
    &paths::display(artifact),
    &read.page_sha256,
    &read.attempts,
    match &read.backend_id {
      Some(backend_id) => cold_read::ColdReadOutcome::Answered {
        backend_id,
        answer: read.answer.as_deref().expect("an answered probe carries its answer"),
      },
      None => cold_read::ColdReadOutcome::AllFailed,
    },
  ));
  stdout.push('\n');
  match recorded {
    Ok(()) => CheckOutcome::Done(CheckOutput { stdout, exit: if read.backend_id.is_some() { 0 } else { 1 } }),
    Err(exit) => CheckOutcome::Failed { stdout, exit },
  }
}

/// `Path(...).resolve()`: an absolute path, with an existing path's symlinks resolved.
fn resolve_path(path: &Path) -> Result<PathBuf, CliExit> {
  match std::fs::canonicalize(path) {
    Ok(resolved) => Ok(resolved),
    Err(_) => std::path::absolute(path).map_err(|error| CliExit::error(error.to_string())),
  }
}

/// The server-written variable, else the cwd's name when the cwd is a session directory.
fn session_identity(config: &CharlieBotConfig, inputs: &CheckInputs) -> Option<String> {
  if let Some(session) = &inputs.session_env {
    return Some(session.clone());
  }
  let cwd = resolve_path(&inputs.cwd).ok()?;
  let sessions_dir = resolve_path(&config.sessions_dir()).ok()?;
  if cwd.parent() != Some(sessions_dir.as_path()) {
    return None;
  }
  cwd.file_name().map(|name| name.to_string_lossy().into_owned())
}

/// The requesting session's `profile` from its metadata.
pub(super) fn session_profile(config: &CharlieBotConfig, session_id: &str) -> Result<String, CliExit> {
  let path = layout::metadata_path(&config.sessions_dir().join(session_id));
  let unreadable = |detail: String| {
    CliExit::error(format!("cannot read the requesting session's profile from {}: {detail}", paths::display(&path)))
  };
  let metadata =
    charliebot_store::metadata::read_metadata_value(&path).map_err(|error| unreadable(error.to_string()))?;
  match metadata.get("profile") {
    Some(Value::String(profile)) => Ok(profile.clone()),
    _ => Err(unreadable("the metadata carries no profile".to_string())),
  }
}

/// The manager's background checks of a page, started in one turn: the taste-match check when the page has an open
/// fork or a settled line, then the cold read. The returned lines name the taste check that started or was reused, then
/// the cold read, or the note that a waiting page's cold read runs elsewhere.
fn delegate_manager_checks(
  host: &CliHost,
  args: &CheckArgs,
  artifact: &Path,
  session_id: &str,
  inputs: &CheckInputs,
) -> Result<String, CliExit> {
  let mut started = String::new();
  let open_forks = taste_gate::open_fork_questions(artifact).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let settled_lines = taste_gate::settled_lines(artifact).map_err(|error| CliExit::error(format!("{error:#}")))?;
  if !open_forks.is_empty() || !settled_lines.is_empty() {
    let taste = host.registry.taste_hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
    let line = taste
      .spawn_taste_check(&*host.registry, &inputs.repo_root, &inputs.home, session_id, artifact)
      .map_err(|error| CliExit::error(format!("{error:#}")))?;
    started.push_str(&line);
  }
  if runs_cold_read(args) {
    started.push_str(&delegate_cold_read(args, artifact, session_id, inputs)?);
  } else {
    started.push_str(WAITING_COLD_READ_NOTE);
  }
  Ok(started)
}

/// The spec of a cold read of `artifact`. It declares no output file: a cold read delivers its conclusion, not a file.
fn cold_read_description(artifact: &Path) -> String {
  format!("cold read of {}\n\n## Expected Outputs\n- (none)\n", paths::display(artifact))
}

/// The POST of the cold-read child, returning the started line.
fn delegate_cold_read(
  args: &CheckArgs,
  artifact: &Path,
  session_id: &str,
  inputs: &CheckInputs,
) -> Result<String, CliExit> {
  let page_bytes = std::fs::read(artifact).map_err(|error| CliExit::error(error.to_string()))?;
  let digest = text_repr::sha256_bytes_hex(&page_bytes);
  let timestamp = format!("{}Z", timefmt::compact_utc(time::OffsetDateTime::now_utc()));
  let request_id = format!("cold-read:{session_id}:{}:{timestamp}", &digest[..12]);
  let description = cold_read_description(artifact);
  let payload = json!({
    (SESSION_ID): session_id,
    (task_routes::DELEGATE_DESCRIPTION_FIELD): description,
    (TASK_TYPE_FIELD): TaskType::ColdRead.as_str(),
    (COLD_READ_FIELD): {
      (COLD_READ_PAGE_PATH_FIELD): paths::display(artifact),
      (COLD_READ_GENRE_FIELD): args.genre.as_str(),
      (COLD_READ_TRIGGER_FIELD): args.trigger,
    },
    (event_types::REQUEST_ID): request_id,
  });
  let home = inputs.home.clone();
  let parent = session_id.to_string();
  let readback_description = description.clone();
  let readback_request_id = request_id.clone();
  let readback = move || {
    Ok(charliebot_store::task_child::find_local_task_child(
      &home,
      &parent,
      &readback_description,
      Some(TaskType::ColdRead.as_str()),
      Some(&readback_request_id),
    ))
  };
  let result = client::post(task_routes::DELEGATE_PATH, payload, Some(Box::new(readback)), &[])?;
  let child = result
    .get("session_id")
    .and_then(Value::as_str)
    .ok_or_else(|| CliExit::error("the delegate response carries no session_id"))?;
  let run = result
    .get(event_types::RUN_ID)
    .and_then(Value::as_str)
    .ok_or_else(|| CliExit::error("the delegate response carries no run_id"))?;
  Ok(format!("cold read started: session {child} run {run}\n"))
}

/// Reads the page with `read` until its answer reads, at most `READER_FAULT_TRIES` times, and within the cold read's
/// total limit. A reader fault is a fault of the reader's format, so it is read again and never fails the page. After
/// the last read it is an error that names the fault; the page gets no verdict then.
fn read_until_readable(
  read: impl FnMut(&cold_read_reread::ReadBudget) -> Result<ProbeResult, CliExit>,
) -> Result<ProbeResult, CliExit> {
  cold_read_reread::read_until_readable(
    cold_read::COLD_READ_TOTAL_TIMEOUT,
    read,
    |probe| probe.answer.as_deref().and_then(cold_read_reread::reader_fault),
    |tries, reason| {
      CliExit::error(format!(
        "cold-read reader fault after {tries} reads: {reason}; the page got no verdict, so run the check again"
      ))
    },
  )
}

/// The page text and the eight questions to the light backends in rotation order.
fn run_probe(
  runtime: &tokio::runtime::Runtime,
  host: &CliHost,
  artifact: &Path,
  trigger: &str,
  budget: &cold_read_reread::ReadBudget,
) -> Result<ProbeResult, CliExit> {
  let (system_prompt, questions) =
    cold_read::load_texts(&host.repo_root).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let page_bytes = std::fs::read(artifact).map_err(|error| CliExit::error(error.to_string()))?;
  let page_sha256 = cold_read::page_sha256(&page_bytes);
  let page_text =
    String::from_utf8(page_bytes).map_err(|error| CliExit::error(format!("the artifact is not UTF-8: {error}")))?;
  let rule = cold_read_shorthand::page_rule(&host.registry, &host.cfg.charliebot_home, &host.repo_root, &page_text)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let vocabulary = reader_vocabulary::probe_block(&host.repo_root, &host.cfg.ui)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let prompt = cold_read::probe_input(&page_text, &vocabulary, &rule, &questions, trigger)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let probe = runtime
    .block_on(cold_read::run_probe_within(host, &prompt, &system_prompt, budget))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  Ok(ProbeResult { attempts: probe.attempts, backend_id: probe.backend_id, answer: probe.answer, page_sha256 })
}

#[cfg(test)]
#[path = "artifact_check_tests.rs"]
mod artifact_check_tests;

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::fs;
  use std::os::unix::fs::PermissionsExt;
  use std::sync::{Arc, Mutex};

  use charliebot_tasks::cold_read_reread::READER_FAULT_TRIES;

  use super::*;
  use crate::test_support::{StubTasteHooks, plan_page, repo_root};
  use charliebot_agents::backend_pool::BackendPool;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::child_env::AgentBaseEnvironment;
  use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
  use charliebot_store::Store;

  /// The agent base environment the CLI's composition root builds, so a spawn from this host resolves `gh` to the
  /// wrapper.
  fn agent_base(home: &Path, repo_root: &Path) -> AgentBaseEnvironment {
    let server_bin_dir = home.join("release");
    fs::create_dir_all(&server_bin_dir).unwrap();
    let cli = server_bin_dir.join("charliebot");
    fs::write(&cli, "test fixture; this file is not run\n").unwrap();
    let mut permissions = fs::metadata(&cli).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&cli, permissions).unwrap();
    charliebot_agents::agent_environment::agent_base_environment(
      &server_bin_dir,
      &charliebot_agents::gh_wrapper::dir_under(repo_root),
      &charliebot_agents::ssh_guard::dir_under(repo_root),
    )
    .unwrap()
  }

  /// The pages whose taste-match check the test hooks were asked to start. Each test reads only its own page, so the
  /// tests share the list safely.
  static TASTE_STARTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

  /// Taste hooks that record each page a taste-match check starts for. Every other hook is the artifacts stub's.
  struct RecordingTasteHooks;

  impl TasteHooks for RecordingTasteHooks {
    fn check_citations(&self, html: &str, home: &Path) -> anyhow::Result<(bool, String)> {
      StubTasteHooks.check_citations(html, home)
    }

    fn precedent_ids_in(&self, text: &str) -> std::collections::BTreeSet<String> {
      StubTasteHooks.precedent_ids_in(text)
    }

    fn check_shorthand_texts(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<Vec<String>> {
      Ok(Vec::new())
    }

    fn check_shorthand_page(&self, _page: &Path, _home: &Path) -> anyhow::Result<Option<String>> {
      Ok(None)
    }

    fn library_ids_in(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<std::collections::BTreeSet<String>> {
      Ok(std::collections::BTreeSet::new())
    }

    fn spawn_taste_check(
      &self,
      source: &dyn PageForksSource,
      repo_root: &Path,
      home: &Path,
      session_id: &str,
      page: &Path,
    ) -> anyhow::Result<String> {
      TASTE_STARTS.lock().unwrap().push(page.to_path_buf());
      StubTasteHooks.spawn_taste_check(source, repo_root, home, session_id, page)
    }

    fn check_delivery_page(
      &self,
      source: &dyn PageForksSource,
      store: Option<&Store>,
      home: &Path,
      session_id: &str,
      page: &Path,
    ) -> anyhow::Result<Option<String>> {
      StubTasteHooks.check_delivery_page(source, store, home, session_id, page)
    }

    fn check_delivery_text(
      &self,
      source: &dyn PageForksSource,
      store: Option<&Store>,
      home: &Path,
      session_id: &str,
      text: &str,
    ) -> anyhow::Result<Option<String>> {
      StubTasteHooks.check_delivery_text(source, store, home, session_id, text)
    }
  }

  fn register_recording_taste(registry: &mut RuntimeHooks) -> Result<(), charliebot_services::HookError> {
    registry.register_taste_hooks(Arc::new(RecordingTasteHooks))
  }

  fn taste_check_started_for(page: &Path) -> bool {
    TASTE_STARTS.lock().unwrap().iter().any(|started| started == page)
  }

  /// The judge of a check that must make no judge call.
  pub(super) fn no_judge(_block: &str) -> anyhow::Result<String> {
    panic!("the check made a judge call it must not make")
  }

  pub(super) fn test_host(home: &Path, repo_root: &Path) -> CliHost {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.user_text_checks", charliebot_user_text_checks::register).unwrap();
    registry.install_package("tests.taste", register_recording_taste).unwrap();
    registry.install_package(crate::PACKAGE, crate::register).unwrap();
    let cfg = registry.load_config(home).unwrap();
    let registry = Arc::new(registry);
    CliHost {
      cfg,
      registry: Arc::clone(&registry),
      repo_root: repo_root.to_path_buf(),
      base_env: agent_base(home, repo_root),
      pool: Arc::new(BackendPool::new(
        Arc::clone(&registry),
        Arc::new(charliebot_agents::quota_ledger::QuotaLedger::open(home)),
        Arc::new(charliebot_agents::slot_reservation::ReservationTable::new(true)),
        Arc::new(charliebot_agents::slot_selector::RotationPositions::default()),
      )),
    }
  }

  #[test]
  #[ignore = "integration"]
  fn test_cli_assertions_only_passes_a_page_over_the_height_target() {
    // The fake Chrome is the chrome-stub helper. Inject its measured height so no renderer runs.
    let home = tempfile::tempdir().unwrap();
    let chrome = crate::test_support::chrome_program(home.path(), json!([{"exit": 0}]));
    let marker = r#"{"height":2600,"top":[{"label":"5 · div.fork","px":812}]}"#;
    crate::headless_render::set_test_height(&chrome, marker);
    std::fs::write(home.path().join("config.yaml"), format!("headless_chrome_bin: {}\n", chrome.display())).unwrap();
    let artifact = home.path().join("page.html");
    let waiting_page = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/waiting_page.html");
    std::fs::copy(waiting_page, &artifact).unwrap();
    let args = CheckArgs {
      file: artifact.display().to_string(),
      genre: artifact_check::Genre::Waiting,
      trigger: None,
      assertions_only: true,
    };
    let host = test_host(home.path(), &repo_root());
    let inputs = CheckInputs {
      home: home.path().to_path_buf(),
      cwd: home.path().to_path_buf(),
      session_env: None,
      repo_root: repo_root(),
    };

    let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut no_judge).unwrap() else {
      panic!("the check finished");
    };

    assert_eq!(output.exit, 0, "{}", output.stdout);
    assert!(
      output.stdout.contains(concat!(
        "ok page-height 2600 px: 600 px over the 2000 px soft target; fold secondary material if open blocks remain ",
        "(tallest open: 5 · div.fork 812 px)"
      )),
      "{}",
      output.stdout
    );
  }

  #[test]
  #[ignore = "integration"]
  fn the_artifact_check_fail_line_shows_each_user_text_hit_and_its_fix() {
    let home = tempfile::tempdir().unwrap();
    let chrome = crate::test_support::chrome_program(home.path(), json!([{"exit": 0}]));
    crate::headless_render::set_test_height(&chrome, "2600");
    let mut config = format!("headless_chrome_bin: {}\n", chrome.display());
    config.push_str("user_text_checks:\n  internal_id_patterns: ['zz\\d{3}']\n");
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let artifact = home.path().join("page.html");
    std::fs::write(&artifact, plan_page("The internal id is zz123.")).unwrap();
    let args = CheckArgs {
      file: artifact.display().to_string(),
      genre: artifact_check::Genre::Plan,
      trigger: None,
      assertions_only: true,
    };
    let host = test_host(home.path(), &repo_root());
    let inputs = CheckInputs {
      home: home.path().to_path_buf(),
      cwd: home.path().to_path_buf(),
      session_env: None,
      repo_root: repo_root(),
    };

    let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut no_judge).unwrap() else {
      panic!("the assertions finish without a cold read");
    };

    assert_eq!(output.exit, 1, "{}", output.stdout);
    let line = output
      .stdout
      .lines()
      .find(|line| line.starts_with("FAIL tracker-id-nearby:"))
      .expect("the CLI prints the tracker-id failure");
    assert!(line.contains(r#"snippet "zz123""#), "{line}");
    assert!(line.contains(r#"block "The internal id is zz123.""#), "{line}");
    assert!(line.contains("or write the Linear id right next to it"), "{line}");
  }

  #[test]
  fn a_manager_or_worker_profile_is_read_from_the_session_metadata() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("sessions").join("sess-1");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(layout::metadata_path(&session), json!({ "id": "sess-1", "profile": "manager" }).to_string())
      .unwrap();
    let host = test_host(home.path(), &repo_root());
    assert_eq!(session_profile(&host.cfg, "sess-1").unwrap(), "manager");
  }

  #[test]
  fn the_session_identity_falls_back_to_a_cwd_named_by_the_sessions_dir() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("sessions").join("sess-2");
    std::fs::create_dir_all(&session).unwrap();
    let host = test_host(home.path(), &repo_root());
    let inputs = CheckInputs {
      home: home.path().to_path_buf(),
      cwd: session.clone(),
      session_env: None,
      repo_root: home.path().to_path_buf(),
    };
    assert_eq!(session_identity(&host.cfg, &inputs).as_deref(), Some("sess-2"));
    let outside = CheckInputs { cwd: home.path().to_path_buf(), ..inputs };
    assert_eq!(session_identity(&host.cfg, &outside), None);
  }

  #[test]
  fn a_waiting_check_needs_no_trigger_because_its_cold_read_runs_at_status_set() {
    let home = tempfile::tempdir().unwrap();
    let artifact = home.path().join("waiting_page.html");
    fs::write(&artifact, "<p>Pick.</p>").unwrap();
    let args = CheckArgs {
      file: artifact.display().to_string(),
      genre: artifact_check::Genre::Waiting,
      trigger: None,
      assertions_only: false,
    };
    // The host is composed only past the trigger check, so a host factory that fails proves no usage refusal came first.
    let lazy_host = LazyHost::new(|| anyhow::bail!("the host was composed"));
    let exit = check(&args, &lazy_host).err().expect("the check reaches the host");
    assert_eq!(exit.code, 1);
    assert!(exit.body["error"].as_str().unwrap().contains("the host was composed"), "{}", exit.body);
  }

  /// A read whose answer is `answer`, answered by beta.
  fn canned_read(answer: &str) -> ProbeResult {
    ProbeResult {
      attempts: Vec::new(),
      backend_id: Some("beta".to_string()),
      answer: Some(answer.to_string()),
      page_sha256: "digest".to_string(),
    }
  }

  /// A cold-read answer whose question 5 is `question_5`, and whose other seven questions are answered.
  fn answer_with_question_5(question_5: &str) -> String {
    [
      "(1) The page is a plan.",
      "(2) confirmed.",
      "(3) none",
      "(4) none",
      question_5,
      "(6) Yes.",
      "(7) none",
      "(8) none",
    ]
    .join("\n")
  }

  #[test]
  fn a_reader_fault_is_read_again_and_a_readable_answer_ends_the_check() {
    let fault = answer_with_question_5("(5) The page used two terms I had to look up.");
    let readable = answer_with_question_5("(5) none");
    let mut answers = vec![fault.clone(), fault, readable.clone()].into_iter();
    let mut reads = 0;
    let probe = read_until_readable(|_| {
      reads += 1;
      Ok(canned_read(&answers.next().expect("one answer per read")))
    })
    .expect("the third read reads");
    assert_eq!(reads, 3);
    assert_eq!(probe.answer.as_deref(), Some(readable.as_str()));
  }

  #[test]
  fn reader_faults_on_every_read_end_the_check_with_an_error_that_names_the_fault() {
    let fault = answer_with_question_5("(5) The page used two terms I had to look up.");
    let mut reads = 0;
    let exit = read_until_readable(|_| {
      reads += 1;
      Ok(canned_read(&fault))
    })
    .err()
    .expect("the last reader fault ends the check");
    assert_eq!(reads, READER_FAULT_TRIES);
    assert_eq!(exit.code, 1);
    let error = exit.body["error"].as_str().unwrap();
    assert!(error.starts_with("cold-read reader fault after 3 reads: answer 5 is not a list"), "{error}");
    assert!(!error.contains("FAIL"), "a reader fault is never a page FAIL: {error}");
  }

  #[test]
  fn a_page_with_five_re_read_points_is_read_once_and_its_count_is_advisory() {
    let five_points = answer_with_question_5("(5) - a\n- b\n- c\n- d\n- e");
    let mut reads = 0;
    let probe = read_until_readable(|_| {
      reads += 1;
      Ok(canned_read(&five_points))
    })
    .expect("a readable answer reads");
    assert_eq!(reads, 1);
    assert_eq!(cold_read_reread::judge(probe.answer.as_deref().unwrap()).lines(), ["re-read points: 5"]);
  }

  /// A manager session's profile, so the check reads the session as a manager's and starts its checks.
  fn write_manager_session(home: &Path, session: &str) {
    let dir = home.join("sessions").join(session);
    fs::create_dir_all(&dir).unwrap();
    fs::write(layout::metadata_path(&dir), json!({ "id": session, "profile": "manager" }).to_string()).unwrap();
  }

  /// A waiting page of the fixture, in a fresh home with a fake Chrome that measures it, and the manager session's
  /// check inputs.
  fn waiting_check_setup(home: &Path, assertions_only: bool) -> (CheckArgs, PathBuf, CliHost, CheckInputs) {
    let chrome = crate::test_support::chrome_program(home, json!([{"exit": 0}]));
    let marker = r#"{"height":2600,"top":[{"label":"5 · div.fork","px":812}]}"#;
    crate::headless_render::set_test_height(&chrome, marker);
    std::fs::write(home.join("config.yaml"), format!("headless_chrome_bin: {}\n", chrome.display())).unwrap();
    let artifact = home.join("waiting_page.html");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/waiting_page.html");
    std::fs::copy(fixture, &artifact).unwrap();
    write_manager_session(home, "sess-w");
    let args = CheckArgs {
      file: artifact.display().to_string(),
      genre: artifact_check::Genre::Waiting,
      trigger: None,
      assertions_only,
    };
    let host = test_host(home, &repo_root());
    let inputs = CheckInputs {
      home: home.to_path_buf(),
      cwd: home.to_path_buf(),
      session_env: Some("sess-w".to_owned()),
      repo_root: repo_root(),
    };
    (args, artifact, host, inputs)
  }

  /// Appends one marked rule-text block to the end of the page's `main`.
  fn with_marked_block(artifact: &Path) {
    let page = fs::read_to_string(artifact).unwrap();
    let block = "<p data-rule-text>Each rule uses the fewest words that keep its behavior.</p>";
    fs::write(artifact, page.replacen("</main>", &format!("{block}</main>"), 1)).unwrap();
  }

  /// The hint label of the block that `with_marked_block` appends: its first eight words.
  const MARKED_BLOCK_LABEL: &str = "\"Each rule uses the fewest words that keep\"";

  #[test]
  #[ignore = "integration"]
  fn a_rule_text_hint_prints_the_named_words_and_changes_no_other_output() {
    let home = tempfile::tempdir().unwrap();
    let (args, artifact, host, inputs) = waiting_check_setup(home.path(), false);
    with_marked_block(&artifact);
    let mut name_words = |_: &str| -> anyhow::Result<String> { Ok("WORDS: keep | its".to_owned()) };
    let CheckOutcome::Done(named) = check_with_host(&args, &artifact, &host, &inputs, &mut name_words).unwrap() else {
      panic!("the check finished");
    };
    let mut name_none = |_: &str| -> anyhow::Result<String> { Ok("WORDS: none".to_owned()) };
    let CheckOutcome::Done(silent) = check_with_host(&args, &artifact, &host, &inputs, &mut name_none).unwrap() else {
      panic!("the check finished");
    };

    let hint = format!(
      "rule text hint: {MARKED_BLOCK_LABEL} can lose: keep | its; the author decides which of them carry behavior\n"
    );
    assert!(named.stdout.contains(&hint), "{}", named.stdout);
    assert!(!silent.stdout.contains("rule text hint"), "{}", silent.stdout);
    assert_eq!(named.exit, silent.exit);
    assert_eq!(named.stdout.replace(&hint, ""), silent.stdout);
  }

  #[test]
  #[ignore = "integration"]
  fn the_judge_is_asked_only_by_a_full_check_of_a_page_with_a_marked_block() {
    let plain_home = tempfile::tempdir().unwrap();
    let (args, artifact, host, inputs) = waiting_check_setup(plain_home.path(), false);
    let calls = Cell::new(0);
    let mut count = |_: &str| -> anyhow::Result<String> {
      calls.set(calls.get() + 1);
      Ok("WORDS: none".to_owned())
    };
    check_with_host(&args, &artifact, &host, &inputs, &mut count).unwrap();
    assert_eq!(calls.get(), 0, "a page without a marked block makes no judge call");

    let quick_home = tempfile::tempdir().unwrap();
    let (args, artifact, host, inputs) = waiting_check_setup(quick_home.path(), true);
    with_marked_block(&artifact);
    let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut no_judge).unwrap() else {
      panic!("the check finished");
    };
    assert_eq!(output.exit, 0, "{}", output.stdout);
  }

  #[test]
  #[ignore = "integration"]
  fn an_unset_rule_text_judge_prints_the_block_as_not_judged_and_the_check_continues() {
    let home = tempfile::tempdir().unwrap();
    let (args, artifact, host, inputs) = waiting_check_setup(home.path(), false);
    with_marked_block(&artifact);
    let mut ask_judge = |block: &str| rule_text_judge::ask_judge(&host, block);

    let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut ask_judge).unwrap() else {
      panic!("the check finished");
    };

    assert_eq!(output.exit, 0, "{}", output.stdout);
    let not_judged = format!(
      "rule text hint: not judged: {MARKED_BLOCK_LABEL} (no rule_text_judge backend resolvable: \
       backends.calls.rule_text_judge is unset)\n"
    );
    assert!(output.stdout.contains(&not_judged), "{}", output.stdout);
    assert!(output.stdout.contains("taste check started"), "{}", output.stdout);
  }

  #[test]
  #[ignore = "integration"]
  fn a_manager_waiting_check_starts_the_taste_check_and_skips_the_cold_read() {
    let home = tempfile::tempdir().unwrap();
    let (args, artifact, host, inputs) = waiting_check_setup(home.path(), false);

    let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut no_judge).unwrap() else {
      panic!("the check finished");
    };

    assert_eq!(output.exit, 0, "{}", output.stdout);
    assert!(output.stdout.contains("taste check started"), "{}", output.stdout);
    assert!(output.stdout.contains(WAITING_COLD_READ_NOTE), "{}", output.stdout);
    assert!(!output.stdout.contains("cold read started"), "{}", output.stdout);
    assert!(taste_check_started_for(&artifact));
  }

  #[test]
  #[ignore = "integration"]
  fn a_waiting_assertions_only_check_starts_no_taste_check() {
    let home = tempfile::tempdir().unwrap();
    let (args, artifact, host, inputs) = waiting_check_setup(home.path(), true);

    let CheckOutcome::Done(output) = check_with_host(&args, &artifact, &host, &inputs, &mut no_judge).unwrap() else {
      panic!("the assertions finish without a cold read");
    };

    assert_eq!(output.exit, 0, "{}", output.stdout);
    assert!(!output.stdout.contains("taste check"), "{}", output.stdout);
    assert!(!taste_check_started_for(&artifact));
  }

  #[test]
  fn a_settled_only_page_starts_the_taste_check() {
    let home = tempfile::tempdir().unwrap();
    let page = home.path().join("plan_settled_v1.html");
    fs::write(
      &page,
      "<!DOCTYPE html><html><body><details id=\"settled\"><ul><li>Which store? 「A」, T1（1-1：test）, \
       「undo」</li></ul></details></body></html>",
    )
    .unwrap();
    let host = test_host(home.path(), &repo_root());
    let args = CheckArgs {
      file: page.display().to_string(),
      genre: artifact_check::Genre::Waiting,
      trigger: None,
      assertions_only: false,
    };
    let inputs = CheckInputs {
      home: home.path().to_path_buf(),
      cwd: home.path().to_path_buf(),
      session_env: Some("sess-s".to_owned()),
      repo_root: repo_root(),
    };

    let started = delegate_manager_checks(&host, &args, &page, "sess-s", &inputs).unwrap();

    assert!(started.contains("taste check started"), "{started}");
    assert!(taste_check_started_for(&page));
  }

  #[test]
  fn a_refused_record_keeps_the_report_on_stdout_and_fails_the_check() {
    let refused = CliExit::error("record refused");
    let page = Path::new("/synthetic/page.html");
    let CheckOutcome::Failed { stdout, exit } =
      finish_read("ok page-height 2600\n".to_string(), page, &canned_read("(1) a plan"), Err(refused))
    else {
      panic!("a refused record fails the check");
    };
    assert!(
      stdout.starts_with("ok page-height 2600\ncold read of /synthetic/page.html\npage sha256 digest\n"),
      "{stdout}"
    );
    assert!(stdout.contains("backend beta\n"), "{stdout}");
    assert_eq!(exit.code, 1);
    assert_eq!(exit.body["error"], json!("record refused"));
  }

  #[test]
  fn a_landed_record_finishes_the_check_with_the_backend_exit() {
    let CheckOutcome::Done(output) =
      finish_read(String::new(), Path::new("/synthetic/page.html"), &canned_read("(1) a plan"), Ok(()))
    else {
      panic!("a landed record finishes the check");
    };
    assert_eq!(output.exit, 0);
  }

  #[test]
  fn cold_read_spec_passes_the_server_validator() {
    let spec = cold_read_description(Path::new("/synthetic/page.html"));
    charliebot_tasks::expected_outputs::validate(&spec, None).unwrap();
  }
}
