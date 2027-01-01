//! Field names of the session and run records that the store and the state database both read.

/// The session metadata field that names the scheduled task that started the session.
pub const SCHEDULED_TASK: &str = "scheduled_task";
/// The session metadata field that names the session this one was copied from.
pub const PARENT_SESSION_ID: &str = "parent_session_id";
/// The session metadata field that names the session that replaced this one.
pub const SUCCESSOR_SESSION_ID: &str = "successor_session_id";
/// The session metadata field that names the task-tree parent.
pub const TASK_PARENT_ID_FIELD: &str = "task_parent_id";
/// The run record field under which a retry names the run it retries.
pub const RETRY_OF_RUN_ID_FIELD: &str = "retry_of_run_id";
