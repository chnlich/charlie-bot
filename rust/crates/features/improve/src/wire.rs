//! The internal improve API's wire names: the two route paths, the request fields and the response fields.
//!
//! The route module (`api`) reads the request body through a serde model whose field names are the request keys.
//! The CLI (`cli`) sends the same keys, and its key test in `cli` checks them, so a renamed key fails there.
//! The session field is the same key in the drafts payload, so it comes from the shared field owner. The
//! repository and base-branch fields are the same keys in the delegate payload and the run record, so the
//! store's task-record owner defines them. The child-session field is the same key in the delegate and
//! child-report facts, so the event-field owner in core defines it. The backend field is the session record's key,
//! so the store's metadata owner defines it.

pub use charliebot_cli_common::fields::SESSION_ID;
pub use charliebot_core::event_types::CHILD_SESSION_ID;

/// `improve start`'s route.
pub const START_PATH: &str = "/api/internal/improve";

/// `improve stop`'s route.
pub const STOP_PATH: &str = "/api/internal/improve/stop";

pub const ITERATIONS: &str = "iterations";
pub const WORK_BRANCH: &str = "work_branch";
pub const STATUS: &str = "status";
pub const LOOP_ID: &str = "loop_id";
pub const GOAL_PATH: &str = "goal_path";
pub const PLAN_PATH: &str = "plan_path";
