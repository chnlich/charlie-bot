//! The session route paths, response field names and websocket frame names that other crates use. The routers,
//! `ROUTE_PATTERNS`, the paginated responses and the websocket use these consts too, so each one is spelled once. A
//! `{session_id}` parameter is filled by the caller.

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The session collection: `GET` lists the active sessions, `POST` creates one.
pub const SESSIONS_PATH: &str = "/api/sessions/";
pub const SESSION_TREE_PATH: &str = "/api/sessions/tree";
pub use charliebot_cli_common::route::SESSION_PATH;
pub const SESSION_BOOTSTRAP_PATH: &str = "/api/sessions/{session_id}/bootstrap";
pub const SESSION_EVENTS_PATH: &str = "/api/sessions/{session_id}/events";
pub const SESSION_EVENTS_JSONL_PATH: &str = "/api/sessions/{session_id}/events.jsonl";
/// The events route's optional query parameter that narrows the answer to the messages the dialog shows. Its one value
/// is `EVENTS_FROM_USER`; a request without the parameter gets the page of every message.
pub const EVENTS_FROM_QUERY: &str = "from";
pub const EVENTS_FROM_USER: &str = "user";
pub const SESSION_GROUP_PATH: &str = "/api/sessions/{session_id}/group";
pub const SESSION_RUNS_PATH: &str = "/api/sessions/{session_id}/runs";
pub const SESSION_PENDING_TRIGGERS_PATH: &str = "/api/sessions/{session_id}/pending-triggers";

/// The fixed session collection routes. A router registers them before the routes whose first segment is a session id.
pub const SESSIONS_ARCHIVED_PATH: &str = "/api/sessions/archived";
pub const SESSIONS_STARRED_PATH: &str = "/api/sessions/starred";
pub const SESSIONS_GROUPS_PATH: &str = "/api/sessions/groups";
pub const SESSIONS_GROUPS_RENAME_PATH: &str = "/api/sessions/groups/rename";
pub const SESSIONS_GROUPS_DELETE_PATH: &str = "/api/sessions/groups/delete";
pub const SESSIONS_STATUS_PATH: &str = "/api/sessions/status";
pub const SESSIONS_SEARCH_PATH: &str = "/api/sessions/search";
/// The search route's query keys that `session find` sends: the text, the phase, and the switch that answers with a
/// [`FindAnswer`] whose title phase matches goals as well as names.
pub const SESSIONS_SEARCH_TEXT_QUERY: &str = "q";
pub const SESSIONS_SEARCH_PHASE_QUERY: &str = "phase";
pub const SESSIONS_SEARCH_TITLES_PHASE: &str = "titles";
pub const SESSIONS_SEARCH_FIND_QUERY: &str = "find";
/// How long the server searches chat text for a [`FindAnswer`]. It then answers with what it has.
pub const FIND_CHAT_SEARCH_LIMIT: Duration = Duration::from_secs(15);

/// Why a [`FindAnswer`] lacks some or all chat text.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ChatLeftOut {
  /// Another chat-text search was reading, so this one read nothing.
  Busy,
  /// The time limit ended the search after `searched` of the `total` open sessions' chat files.
  TimeLimit { searched: usize, total: usize },
}

/// One session of a [`FindAnswer`].
#[derive(Debug, Serialize, Deserialize)]
pub struct FindMatch {
  pub id: String,
  pub name: String,
  /// `running`, `idle` or `archived`.
  pub state: String,
  pub created_at: String,
  /// One line: the goal of a name or goal match, or the chat text around a chat-text match. Empty when there is none.
  pub text: String,
}

/// The search route's answer under [`SESSIONS_SEARCH_FIND_QUERY`].
#[derive(Debug, Serialize, Deserialize)]
pub struct FindAnswer {
  /// The best matches, best first, at most as many as `find` prints.
  pub matches: Vec<FindMatch>,
  /// How many sessions matched, the ones left out of `matches` included.
  pub total: usize,
  /// The search stopped at its cap, so more sessions than `total` may match.
  pub more: bool,
  /// Set when the chat-text search did not cover every open session.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub left_out: Option<ChatLeftOut>,
}

/// The per-session routes: a write, a read, a fork or a detail, each with its `{session_id}` parameter.
pub const SESSION_BACKEND_PATH: &str = "/api/sessions/{session_id}/backend";
pub const SESSION_READ_PATH: &str = "/api/sessions/{session_id}/read";
pub const SESSION_VIEW_PATH: &str = "/api/sessions/{session_id}/view";
pub const SESSION_STAR_PATH: &str = "/api/sessions/{session_id}/star";
pub const SESSION_UNSTAR_PATH: &str = "/api/sessions/{session_id}/unstar";
pub const SESSION_ROUND_RATE_PATH: &str = "/api/sessions/{session_id}/rounds/{round_id}/rate";
pub const SESSION_PERMANENT_PATH: &str = "/api/sessions/{session_id}/permanent";
pub const SESSION_FORK_PATH: &str = "/api/sessions/{session_id}/fork";
pub const SESSION_ELONE_PATH: &str = "/api/sessions/{session_id}/elone";
pub const SESSION_USAGE_PATH: &str = "/api/sessions/{session_id}/usage";
pub const SESSION_TRANSCRIPT_PATH: &str = "/api/sessions/{session_id}/transcript";
pub const SESSION_TASK_INPUTS_PENDING_PATH: &str = "/api/sessions/{session_id}/task-inputs/pending";
pub const SESSION_EFFECTIVE_PROMPT_PATH: &str = "/api/sessions/{session_id}/effective-prompt";

/// The session-tree query's keys: the parent to root the page at, the archived switch and the keyset cursor.
/// `SESSION_TREE_PATH`'s route reads them and the CLI sends them, so each is spelled once. The page size is
/// `charliebot_cli_common::fields::LIMIT`, which the session read routes and the CLI share.
pub const SESSION_TREE_PARENT_ID_QUERY: &str = "parent_id";
pub const SESSION_TREE_INCLUDE_ARCHIVED_QUERY: &str = "include_archived";
pub const SESSION_TREE_CURSOR_QUERY: &str = "cursor";

/// The fields that page a session response: the flag that older history remains, the cursor for the next older page,
/// and the ordinal of the page's oldest message. The events route, the bootstrap payload and the sessions list write
/// them, and the CLI's dialog reader reads them, so each is spelled once.
pub const HAS_MORE_FIELD: &str = "has_more";
pub const NEXT_BEFORE_FIELD: &str = "next_before";
pub const OLDEST_MESSAGE_ORDINAL_FIELD: &str = "oldest_message_ordinal";

/// The session ids a comma-separated `ids` query value names, trimmed, without empty entries, each once in first-seen
/// order.
pub fn parse_session_ids(raw: &str) -> Vec<String> {
  let mut seen = HashSet::new();
  let mut ids = Vec::new();
  let non_empty_ids = raw.split(',').map(str::trim).filter(|id| !id.is_empty());
  for id in non_empty_ids {
    if seen.insert(id) {
      ids.push(id.to_string());
    }
  }
  ids
}

/// The replay websocket's last catch-up frame, in its `type` field: every event before it has been sent. A client that
/// replays an earlier stretch of the session holds its frames until this one arrives.
pub const CATCHUP_COMPLETE_FRAME: &str = "catchup_complete";

/// The web protocol this server speaks: the calls, answer shapes and socket frames the page's JavaScript uses. A release
/// that changes what an already-loaded page cannot work with raises it by one. The chat page renders it, and its socket
/// handshake names it; a page on another protocol reloads to the current code, and a page on this one keeps its code.
///
/// 2: the catch-up replay crosses the socket as one gzip-compressed binary batch instead of text frames.
pub const WEB_PROTOCOL: u32 = 2;
