//! Names of server log events that one crate writes and another finds again by reading the server logs.

/// A handler task's fire that failed. The failure scan leaves these lines out of its log rows.
pub const HANDLER_TASK_ERROR: &str = "handler_task_error";
/// A due scheduled fire that launched. The failure scan reads these lines to find fires that left no result.
pub const SCHEDULED_FIRE_DELIVERED: &str = "scheduled_fire_delivered";
