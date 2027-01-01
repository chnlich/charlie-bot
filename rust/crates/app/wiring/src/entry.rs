//! The server's registration list: the runtime registrations, then the listed packages, in registration order. Each entry
//! names its package by label and runs the package's `register`, which lists the package's page parts after the earlier
//! packages'. A package that serves the session routes, the task objects or the trigger manager captures a late cell.

use std::path::Path;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::repo_root::RepoRoot;
use charliebot_cron::seed::SeedReport;
use charliebot_memory::MemoryEntries;
use charliebot_services::{HookError, RuntimeHooks};

use crate::objects::LateObjects;
use crate::ui_text_config;

/// The hooks with every registration run, and the late cells the registrations captured.
pub struct Wired {
  pub hooks: Arc<RuntimeHooks>,
  pub late: LateObjects,
}

/// The frozen hooks of every registration, for the CLI processes that read the config and never serve a route.
pub fn hooks() -> Result<Arc<RuntimeHooks>, HookError> {
  Ok(register_all()?.hooks)
}

/// Runs every registration in the server's order and freezes the hooks for read-only sharing.
pub fn register_all() -> Result<Wired, HookError> {
  let late = LateObjects::default();
  let mut hooks = RuntimeHooks::new();
  let hooks_ref = &mut hooks;
  package(hooks_ref, "runtime.agents", charliebot_agents::register)?;
  package(hooks_ref, "runtime.session_api", |hooks| {
    charliebot_session_api::register(hooks, &late.handles)
  })?;
  package(hooks_ref, "runtime.tasks", |hooks| charliebot_tasks::register(hooks, &late.tasks))?;
  package(hooks_ref, "runtime.triggers", |hooks| {
    charliebot_triggers::register(hooks, &late.triggers)
  })?;
  package(hooks_ref, charliebot_artifacts::PACKAGE, |hooks| {
    charliebot_artifacts::register(hooks, &late.tasks)
  })?;
  package(
    hooks_ref,
    charliebot_agents::backend_pool::PACKAGE,
    charliebot_agents::backend_pool::register,
  )?;
  package(hooks_ref, charliebot_browser::PACKAGE, charliebot_browser::register)?;
  package(hooks_ref, "features.chat_threads", |hooks| {
    charliebot_chat_threads::register(hooks, &late.handles)?;
    charliebot_chat_threads::platforms::slack::auto_reply::handler::register(hooks, &late.tasks)
  })?;
  package(hooks_ref, "features.code_server", charliebot_code_server::register)?;
  package(hooks_ref, "features.cron", |hooks| charliebot_cron::register(hooks, &late.tasks))?;
  package(hooks_ref, "features.diag", charliebot_diag::register)?;
  package(hooks_ref, "features.drafts", |hooks| charliebot_drafts::register(hooks, &late.tasks))?;
  package(hooks_ref, "features.slack_auto_reply", |hooks| {
    charliebot_slack_auto_reply::register(hooks, &late.tasks)
  })?;
  package(hooks_ref, "features.slack", |hooks| {
    charliebot_chat_threads::platforms::slack::register(hooks, &late.handles)
  })?;
  package(hooks_ref, "features.github", |hooks| charliebot_github::register(hooks, &late.handles))?;
  package(hooks_ref, "features.discord", |hooks| {
    charliebot_chat_threads::platforms::discord::register(hooks, &late.handles)
  })?;
  package(hooks_ref, "features.feishu", |hooks| {
    charliebot_chat_threads::platforms::feishu::register(hooks, &late.handles)
  })?;
  package(hooks_ref, "features.disk_sweep", charliebot_disk_sweep::register)?;
  package(hooks_ref, "features.web_reply", |hooks| {
    charliebot_web_reply::register(hooks)?;
    charliebot_web_reply::project_wake::register(hooks, &late.triggers)
  })?;
  package(hooks_ref, "features.host_auth", |hooks| {
    charliebot_host_auth::register(hooks, &late.tasks)
  })?;
  package(hooks_ref, "features.diff_view", charliebot_diff_view::register)?;
  package(hooks_ref, "features.english", |hooks| charliebot_english::register(hooks, &late.tasks))?;
  package(hooks_ref, "features.side_question", |hooks| {
    charliebot_side_question::register(hooks, &late.tasks)
  })?;
  package(hooks_ref, "features.failure_triage", charliebot_failure_triage::register)?;
  package(hooks_ref, "features.improve", |hooks| charliebot_improve::register(hooks, &late.tasks))?;
  package(hooks_ref, "features.memory", |hooks| {
    charliebot_memory::register(hooks)?;
    hooks.register_memory_entries(Arc::new(MemoryEntries))
  })?;
  package(hooks_ref, "features.taste", charliebot_taste::register)?;
  package(hooks_ref, "features.terminal", charliebot_terminal::register)?;
  package(hooks_ref, "features.trace", charliebot_trace::register)?;
  package(hooks_ref, "features.usage", |hooks| {
    charliebot_usage_page::register(hooks)?;
    // The removal the disk sweep's `run_files` class performs. The usage package owns the capture it checks first.
    hooks.session_path_removal(charliebot_usage_page::run_files::remove_session_path)
  })?;
  package(hooks_ref, "features.voice", |hooks| charliebot_voice::register(hooks, &late.tasks))?;
  package(hooks_ref, "features.talk", charliebot_talk_page::register)?;
  package(hooks_ref, "features.web_search", charliebot_web_search::register)?;
  package(
    hooks_ref,
    charliebot_backends::drivers::openai_compatible::PACKAGE,
    charliebot_backends::drivers::openai_compatible::register,
  )?;
  package(
    hooks_ref,
    charliebot_backends::drivers::antigravity::PACKAGE,
    charliebot_backends::drivers::antigravity::register,
  )?;
  package(
    hooks_ref,
    charliebot_backends::drivers::charlie_code::PACKAGE,
    charliebot_backends::drivers::charlie_code::register,
  )?;
  package(hooks_ref, charliebot_backends::drivers::claude_code::PACKAGE, |hooks| {
    ui_text_config::register_claude_code(hooks, &late.claude)
  })?;
  package(
    hooks_ref,
    charliebot_backends::drivers::codex::PACKAGE,
    charliebot_backends::drivers::codex::register,
  )?;
  package(
    hooks_ref,
    charliebot_backends::drivers::devin::PACKAGE,
    charliebot_backends::drivers::devin::register,
  )?;
  package(
    hooks_ref,
    charliebot_backends::drivers::gemini::PACKAGE,
    charliebot_backends::drivers::gemini::register,
  )?;
  package(
    hooks_ref,
    charliebot_backends::drivers::anthropic_compatible::PACKAGE,
    charliebot_backends::drivers::anthropic_compatible::register,
  )?;
  package(
    hooks_ref,
    charliebot_backends::drivers::opencode::PACKAGE,
    charliebot_backends::drivers::opencode::register,
  )?;
  package(hooks_ref, "features.files", charliebot_files::register)?;
  Ok(Wired { hooks: Arc::new(hooks), late })
}

/// The run of one package's registration, which lists the package's page parts after the earlier packages'.
fn package(
  hooks: &mut RuntimeHooks,
  label: &'static str,
  register: impl FnOnce(&mut RuntimeHooks) -> Result<(), HookError>,
) -> Result<(), HookError> {
  register(hooks)?;
  hooks.add_page_package(label)
}

/// The boot-time seeding the package list owns: the cron package writes the repo's default cron tasks into
/// `config.d/cron.d/` on every server start, before the store opens. The server's startup calls this after
/// `init_charliebot_home`; a package that must seed before the store opens adds its call here.
pub fn seed_default_cron_tasks(
  cfg: &CharlieBotConfig,
  repo_root: &RepoRoot,
) -> Result<Vec<SeedReport>, String> {
  charliebot_cron::seed::seed_default_cron_tasks(cfg, repo_root, false)
}

/// The memory store's boot seeding: its scaffold and commit gate, written on every server start, so the gate names the
/// running release's `charliebot`. A failure stops the server's startup.
pub fn seed_memory_store(home: &Path) -> Result<(), String> {
  charliebot_memory::seed_at_boot(home).map_err(|error| format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use charliebot_disk_sweep::standing::deadline::{Deadline, SystemClock};
  use charliebot_disk_sweep::sweep::{SweepMode, SweepRoots, run_sweep};
  use charliebot_usage_page::ledger::{UsageLedger, default_ledger_path};
  use chrono::Utc;
  use tokio::runtime::Builder;

  /// The boot seeding writes the store's commit gate on a fresh home. The gate names the `charliebot` beside the
  /// running executable, which is the release's own binary on a server.
  #[test]
  #[ignore = "integration"]
  fn seed_memory_store_writes_the_gate_for_the_running_release() {
    let home = tempfile::tempdir().unwrap();
    seed_memory_store(home.path()).unwrap();
    let hook = fs::read_to_string(home.path().join("memory/.git/hooks/pre-commit")).unwrap();
    let charliebot = std::env::current_exe().unwrap().parent().unwrap().join("charliebot");
    assert!(
      hook.contains(&format!("exec '{}' backend check --staged", charliebot.display())),
      "{hook}"
    );
  }

  /// The server's start removes the empty session cgroups of ended sessions before recovery, so the wired registrations
  /// must carry the `session_cgroups` pre-recovery step.
  #[test]
  fn the_wired_server_registers_the_session_cgroup_sweep_before_recovery() {
    let wired = register_all().expect("the listed packages register");
    let steps = wired.hooks.pre_recovery_step_names();
    assert!(steps.contains(&"session_cgroups"), "pre-recovery steps: {steps:?}");
  }

  /// The sweep the server's `disk_sweep` handler builds, over a config that enables `run_files`, passes the hook check:
  /// the registrations carry the session-path remover, so the selection runs instead of refusing before any scan.
  #[test]
  fn the_wired_server_sweep_selects_run_files_past_the_hook_check() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
      home.path().join("config.yaml"),
      "disk_sweep:\n  run_deadline_seconds: 300\n  protected: []\n  classes:\n    run_files: {}\n",
    )
    .unwrap();
    fs::create_dir(home.path().join("sessions")).unwrap();
    let wired = register_all().expect("the listed packages register");
    let cfg = wired.hooks.load_config(home.path()).expect("the config loads");
    let roots = SweepRoots::from_config(&cfg);
    let deadline = Deadline::start(Arc::new(SystemClock), roots.disk_sweep.run_deadline_seconds);
    let remove_worktree = wired.hooks.worktree_remover().unwrap();
    let session_remove = wired.hooks.session_path_remover();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let result = runtime.block_on(run_sweep(
      roots,
      SweepMode::List,
      Utc::now(),
      deadline,
      remove_worktree,
      session_remove,
    ));
    // The hook check runs before any path is scanned. A later failure, such as a dangling unit link under the host's
    // `/etc/systemd`, is the guard's own record check and is not the hook check this test pins.
    match result {
      Ok(report) => assert_eq!(report.stopped, None),
      Err(error) => assert!(!format!("{error:#}").contains("not registered"), "{error:#}"),
    }
  }

  /// The paths a guard of the registered removal hook keeps are kept paths of a successful sweep, counted per guard.
  #[test]
  fn the_wired_disk_sweep_counts_each_removal_guard_as_kept_and_succeeds() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
      home.path().join("config.yaml"),
      "disk_sweep:\n  run_deadline_seconds: 300\n  protected: []\n  classes:\n    run_files: {}\n",
    )
    .unwrap();
    let session = home.path().join("sessions").join("closed");
    fs::create_dir_all(session.join("data")).unwrap();
    fs::write(session.join("metadata.json"), "{}").unwrap();
    fs::write(
      session.join("data").join("chat_events.jsonl"),
      "{\"type\":\"task_closed\",\"timestamp\":\"2020-01-01T00:00:00+00:00\"}\n",
    )
    .unwrap();
    let ended = r#"{"id":"r","session_id":"closed","ended_at":"2020-01-01T00:00:00+00:00"}"#;
    let runs = [
      ("no-record", None, true),
      ("not-ended", Some(r#"{"id":"r","session_id":"closed"}"#), true),
      ("no-conclusion", Some(ended), false),
      ("uncaptured", Some(ended), true),
    ];
    let mut kept_files = Vec::new();
    for (name, record, has_conclusion) in runs {
      let run = session.join("data").join("runs").join(name);
      fs::create_dir_all(&run).unwrap();
      if let Some(record) = record {
        fs::write(run.join("metadata.json"), record).unwrap();
      }
      if has_conclusion {
        fs::write(run.join("conclusion.md"), "Done.").unwrap();
      }
      fs::write(run.join("agent.raw.ndjson"), "{}\n").unwrap();
      kept_files.push(run.join("agent.raw.ndjson"));
    }
    // The capture's ledger, with nothing captured in it.
    UsageLedger::open(default_ledger_path(home.path())).unwrap().close().unwrap();

    let wired = register_all().expect("the listed packages register");
    let cfg = wired.hooks.load_config(home.path()).expect("the config loads");
    let mut roots = SweepRoots::from_config(&cfg);
    // The guards read the units and crontab of these places, so the test does not depend on the build host's.
    roots.host_services.user_home = home.path().join("user");
    roots.host_services.etc_dir = home.path().join("etc");
    roots.host_services.crontab_command = "true".to_string();
    let deadline = Deadline::start(Arc::new(SystemClock), roots.disk_sweep.run_deadline_seconds);
    let remove_worktree = wired.hooks.worktree_remover().unwrap();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let report = runtime
      .block_on(run_sweep(
        roots,
        SweepMode::Apply,
        Utc::now(),
        deadline,
        remove_worktree,
        wired.hooks.session_path_remover(),
      ))
      .unwrap();
    // The handler returns success when the report has no failure and no stop.
    assert_eq!(report.stopped, None);
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let summary = report.apply_summary();

    for code in ["no-run-record", "run-not-ended", "no-conclusion", "usage-not-captured"] {
      assert!(summary.contains(&format!("skipped\t{code}\t1\n")), "{summary}");
    }
    assert!(summary.contains("deleted=0\tfreed=0\tkept=4\tfailed=0"), "{summary}");
    assert!(kept_files.iter().all(|file| file.is_file()));
  }
}
