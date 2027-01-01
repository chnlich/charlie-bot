//! The hook contract items whose signatures take no feature context: the shared backend-kwarg, token and
//! instructions-file names, the stored-input and idle-arm callbacks, the bound-task record, the WebSocket
//! admission kinds, and the config-notice signature. Naming no `FeatureContext` keeps this module a leaf that
//! `runtime_hooks` re-exports.

use charliebot_core::config::CharlieBotConfig;
use charliebot_store::ChatEvent;
use futures_util::future::BoxFuture;
use std::sync::Arc;

pub type StoredInputHook = Arc<dyn Fn(ChatEvent) -> BoxFuture<'static, ()> + Send + Sync>;

pub type ArmIdleFn = Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// One enabled scheduled task and the session it binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTask {
  pub task: String,
  pub session_id: String,
}

/// The `backend_kwargs` key that carries a lifecycle's extra CLI flags. The Claude lifecycle writes it, and the task
/// layer and the Claude factory read it, so they match this name instead of spelling it.
pub const EXTRA_FLAGS_BACKEND_KWARG: &str = "extra_flags";

/// The `backend_kwargs` key that carries a Claude account's launch object, with its label and config directory. The
/// Claude lifecycle and the idle-compaction build write it, and the Claude factory reads the directory from it. The
/// session-metadata field that keeps the account label is `CLAUDE_ACCOUNT_FIELD`, a separate key with the same spelling.
pub const CLAUDE_ACCOUNT_KWARG: &str = "claude_account";

/// The least access-token life, in seconds, that a keyed round's login must have to start. The server selects the
/// Claude login with it, and the launcher reads it from `IMPROVE_TOKEN_MIN_SECONDS` for its own check. A round that
/// outlives its token, or whose token the login loses mid-round, ends as a token shortage: the pool's next member runs
/// the round, and no member is recorded out.
pub const IMPROVE_TOKEN_MIN_SECONDS: u64 = 14_400;

/// The exit code of the improve launcher when the round's login has less access-token life than
/// [`IMPROVE_TOKEN_MIN_SECONDS`]. The round starts nothing, and the run moves to another member.
pub const IMPROVE_TOKEN_SHORT_EXIT: i32 = 8;

/// The instructions file an agent backend auto-detects in its session cwd. Codex, OpenCode and Charlie Code share
/// this name.
pub const AGENTS_INSTRUCTIONS_FILE_NAME: &str = "AGENTS.md";

/// The instructions file Claude Code auto-detects. Codex reads it as its project-doc fallback when a worktree holds
/// no `AGENTS.md`.
pub const CLAUDE_INSTRUCTIONS_FILE_NAME: &str = "CLAUDE.md";

/// What the server checks before it calls a WebSocket handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSocketAdmission {
  /// The server's own `Origin`, when sent, and the access key as the `token` query parameter.
  AccessKey,
  /// A browser extension's `Origin` alone. The handler admits the peer by the first message, so no credential is part
  /// of the URL.
  Extension,
}

/// A config notice: one line for the operator about a config that loads and needs an edit, or `None`. The server
/// start and `--check-config` print it.
pub type ConfigNoticeFn = fn(&CharlieBotConfig) -> Option<String>;
