//! The server's package list: the runtime registrations, the listed packages in registration order, and the boot-time
//! cron seeding that the list owns.

use std::path::Path;

use charliebot_core::config::CharlieBotConfig;
use charliebot_cron::seed::SeedReport;
use charliebot_registry::{RegisterFn, Registry, RegistryError};

use crate::ui_text_config;

/// Runtime registrations run before the package list, matching the server's pre-recovery ordering.
const RUNTIME: &[(&str, RegisterFn)] = &[
  ("runtime.agents", charliebot_agents::register_runtime),
  ("runtime.usage", charliebot_usage::register),
  ("runtime.session_api", charliebot_session_api::register),
  ("runtime.tasks", charliebot_tasks::register),
  ("runtime.triggers", charliebot_triggers::register),
];

/// The listed packages in registration order.
const PACKAGES: &[(&str, RegisterFn)] = &[
  ("features.user_text_checks", charliebot_user_text_checks::register),
  (charliebot_artifacts::PACKAGE, charliebot_artifacts::register),
  ("features.backup", charliebot_backup::register),
  (charliebot_agents::backend_pool::PACKAGE, charliebot_agents::backend_pool::register),
  ("features.chat_threads", charliebot_chat_threads::register),
  ("features.code_server", charliebot_code_server::register),
  ("features.cron", charliebot_cron::register),
  ("features.diag", charliebot_diag::register),
  ("features.drafts", charliebot_drafts::register),
  ("features.slack", charliebot_chat_threads::platforms::slack::register),
  ("features.github", charliebot_github::register),
  ("features.discord", charliebot_chat_threads::platforms::discord::register),
  ("features.feishu", charliebot_chat_threads::platforms::feishu::register),
  ("features.disk_sweep", charliebot_disk_sweep::register),
  ("features.remote_tree_sweep", charliebot_remote_tree_sweep::register),
  ("features.run_log_compaction", charliebot_run_log_compaction::register),
  ("features.web_reply", charliebot_web_reply::register),
  ("features.host_auth", charliebot_host_auth::register),
  ("features.diff_view", charliebot_diff_view::register),
  ("features.explain", charliebot_explain::register),
  ("features.failure_triage", charliebot_failure_triage::register),
  ("features.improve", charliebot_improve::register),
  ("features.memory", charliebot_memory::register),
  ("features.taste", charliebot_taste::register),
  ("features.terminal", charliebot_terminal::register),
  ("features.trace", charliebot_trace::register),
  ("features.usage", charliebot_usage_page::register),
  ("features.voice", charliebot_voice::register),
  ("features.web_search", charliebot_web_search::register),
  (charliebot_backends::drivers::openai_compatible::PACKAGE, charliebot_backends::drivers::openai_compatible::register),
  (charliebot_backends::drivers::antigravity::PACKAGE, charliebot_backends::drivers::antigravity::register),
  (charliebot_backends::drivers::charlie_code::PACKAGE, charliebot_backends::drivers::charlie_code::register),
  (charliebot_backends::drivers::claude_code::PACKAGE, ui_text_config::register_claude_code),
  (charliebot_backends::drivers::codex::PACKAGE, charliebot_backends::drivers::codex::register),
  (charliebot_backends::drivers::devin::PACKAGE, charliebot_backends::drivers::devin::register),
  (charliebot_backends::drivers::gemini::PACKAGE, charliebot_backends::drivers::gemini::register),
  (
    charliebot_backends::drivers::anthropic_compatible::PACKAGE,
    charliebot_backends::drivers::anthropic_compatible::register,
  ),
  (charliebot_backends::drivers::opencode::PACKAGE, charliebot_backends::drivers::opencode::register),
  ("features.files", charliebot_files::register),
];

/// The registry of every listed package, registered in list order. A failing registration fails the server's
/// startup.
pub fn registry() -> Result<Registry, RegistryError> {
  let mut registry = Registry::new();
  for &(package, register) in RUNTIME {
    registry.register_package(package, register)?;
  }
  for &(package, register) in PACKAGES {
    registry.register_package(package, register)?;
  }
  Ok(registry)
}

/// The boot-time seeding the package list owns: the cron package writes the repo's default cron tasks into
/// `config.d/cron.d/` on every server start, before the store opens. The server's startup calls this after
/// `init_charliebot_home`; a package that must seed before the store opens adds its call here.
pub fn seed_default_cron_tasks(cfg: &CharlieBotConfig, repo_root: &Path) -> Result<Vec<SeedReport>, String> {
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

  /// The boot seeding writes the store's commit gate on a fresh home. The gate names the `charliebot` beside the
  /// running executable, which is the release's own binary on a server.
  #[test]
  #[ignore = "integration"]
  fn seed_memory_store_writes_the_gate_for_the_running_release() {
    let home = tempfile::tempdir().unwrap();
    seed_memory_store(home.path()).unwrap();
    let hook = fs::read_to_string(home.path().join("memory/.git/hooks/pre-commit")).unwrap();
    let charliebot = std::env::current_exe().unwrap().parent().unwrap().join("charliebot");
    assert!(hook.contains(&format!("exec '{}' backend check --staged", charliebot.display())), "{hook}");
  }
}
