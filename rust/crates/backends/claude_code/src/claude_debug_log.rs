//! The Claude Code debug record of a run: the file that `--debug-file` writes in the run's own directory, beside
//! `agent.raw.ndjson`.

use std::path::Path;

/// The debug record's file name in a run directory.
pub const DEBUG_LOG_NAME: &str = "claude_debug.log";

/// The `--debug` filter. `!hooks` leaves out the plugin, LSP and startup lines and keeps the uncategorized `[ERROR]`
/// line that records a broken stream, along with the `[API:timing]` and `[Stall]` lines. An include-only filter such
/// as `hooks` drops the error line, because that line carries no category.
const DEBUG_FILTER_FLAG: &str = "--debug=!hooks";

/// The flags that write the debug record of the run in `run_dir` to `run_dir/claude_debug.log`.
pub fn debug_file_flags(run_dir: &Path) -> Vec<String> {
  vec![
    "--debug-file".to_string(),
    run_dir.join(DEBUG_LOG_NAME).to_string_lossy().into_owned(),
    DEBUG_FILTER_FLAG.to_string(),
  ]
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_agents::transport::cgroup::SessionCgroupConfig;
  use charliebot_registry::backend::{AgentBackend, LaunchArgs};
  use serde_json::json;

  use super::DEBUG_LOG_NAME;
  use crate::backend::ClaudeCodeBackend;

  #[test]
  fn run_command_names_the_debug_record_in_the_run_directory() {
    let mut backend = ClaudeCodeBackend::from_launch(
      None,
      None,
      false,
      false,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("debug-session".to_string()),
        remote_launch: None,
        backend_kwargs: json!({"run_id": "debug-run"}).as_object().unwrap().clone(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let without_run_dir = backend.build_command("prompt").unwrap();
    assert!(!without_run_dir.iter().any(|value| value == "--debug-file"));

    backend.prepare_transport(Path::new("/synthetic/run")).unwrap();
    let command = backend.build_command("prompt").unwrap();
    let record = format!("/synthetic/run/{DEBUG_LOG_NAME}");
    assert!(command.windows(2).any(|pair| pair == ["--debug-file", record.as_str()]));
    assert!(command.iter().any(|value| value == "--debug=!hooks"));
  }
}
