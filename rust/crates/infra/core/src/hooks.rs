//! Shared names for agent hook events and the answers that hooks return.

/// The hook event that runs before an agent tool call.
pub const PRE_TOOL_USE_HOOK_EVENT: &str = "PreToolUse";

/// The key of a hook answer's envelope: the object that holds the event name and the event's decision fields.
pub const HOOK_SPECIFIC_OUTPUT_FIELD: &str = "hookSpecificOutput";
/// The key, inside the envelope, that names the hook event the answer belongs to.
pub const HOOK_EVENT_NAME_FIELD: &str = "hookEventName";
/// The key, inside the envelope, of the decision that allows or denies a tool call.
pub const PERMISSION_DECISION_FIELD: &str = "permissionDecision";
/// The key, inside the envelope, of the context that a hook answer adds for the model.
pub const ADDITIONAL_CONTEXT_FIELD: &str = "additionalContext";
/// The hook event that runs after a successful agent tool call.
pub const POST_TOOL_USE_HOOK_EVENT: &str = "PostToolUse";
