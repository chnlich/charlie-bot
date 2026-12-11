//! The Codex project-instruction budget. Codex reads each AGENTS.md from the project root down to the cwd and keeps at
//! most `project_doc_max_bytes` bytes across them (32 KiB by default, `DEFAULT_PROJECT_DOC_MAX_BYTES` in
//! `codex-rs/config/src/config_toml.rs`). `read_agents_md` in `codex-rs/core/src/agents_md.rs` truncates the file that
//! crosses the budget, and the turn starts with the cut text. A manager turn's instructions are the session cwd's
//! AGENTS.md, so every launch raises the budget, and a text over the raised budget fails before the run starts.

use anyhow::bail;

/// The `project_doc_max_bytes` of every Codex launch. It also lets a worker run read a repository guide over 32 KiB.
pub const PROJECT_DOC_MAX_BYTES: usize = 1024 * 1024;

/// The config flag that sets the budget.
pub fn config_args() -> [String; 2] {
  ["--config".to_string(), format!("project_doc_max_bytes={PROJECT_DOC_MAX_BYTES}")]
}

/// Fails when the AGENTS.md text of a manager turn exceeds the budget, which Codex would cut it to.
pub fn require_within_budget(instructions: &str) -> anyhow::Result<()> {
  if instructions.len() > PROJECT_DOC_MAX_BYTES {
    bail!(
      "the manager instructions are {} bytes, over the Codex project_doc_max_bytes budget of {PROJECT_DOC_MAX_BYTES} \
       bytes; Codex would truncate the session AGENTS.md to that budget",
      instructions.len()
    );
  }
  Ok(())
}
