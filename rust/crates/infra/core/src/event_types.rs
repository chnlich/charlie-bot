//! Canonical wire names for events, tools and log lines, shared by their writers and readers.

use serde_json::{Map, Value};

pub const ASSISTANT: &str = "assistant";
pub const USER: &str = "user";
pub const INPUT_DELIVERED: &str = "input_delivered";
pub const ERROR: &str = "error";
pub const RESULT: &str = "result";
pub const SYSTEM: &str = "system";
/// The field an `assistant` event sets to true when its text belongs directly after the text of the `assistant` row
/// before it, with nothing of the turn between them: the two rows are one answer. A reader treats an absent field as a
/// text of its own. The ACP codec writes it, and `continued_text` reads it.
pub const CONTINUES_TEXT: &str = "continues_text";
/// The message role of a turn's separator row. The transcript fold gives it to the row that `master_done` and `run_end`
/// render as. Readers that split a page at turns match this value.
pub const SEPARATOR_ROLE: &str = "separator";
pub const TOOL_USE: &str = "tool_use";
pub const TOOL_RESULT: &str = "tool_result";
/// The id that pairs a `tool_result` block with the `tool_use` block it answers.
pub const TOOL_USE_ID: &str = "tool_use_id";
/// The field a top-level `tool_result` event names its tool in; a `tool_use` block names it in `name`.
pub const TOOL_NAME: &str = "tool_name";
/// The hook event field that holds a tool call's arguments as an object. The Claude, Codex and Devin hook events carry
/// the shell command in it, and the read-budget hook reads the file path from it.
pub const TOOL_INPUT: &str = "tool_input";
/// The tool_use id whose subagent transcript line an event belongs to; an event without it belongs to the turn.
pub const PARENT_TOOL_USE_ID: &str = "parent_tool_use_id";
/// The field a `tool_result` block or a `result` event sets when what it reports failed. A reader treats an absent
/// field as no error, so a writer states only the failure.
pub const IS_ERROR: &str = "is_error";
/// The field of a rate-limit wait's log line that states when the refused member recovers, as an ISO 8601 time.
pub const COOLS_UNTIL: &str = "cools_until";
/// The field a Claude Code assistant event sets to true when its message is a synthetic API error, such as a failed
/// login. A reader treats an absent field as no API error.
pub const IS_API_ERROR_MESSAGE: &str = "is_api_error_message";
/// The `input` key of a file tool call: the path a `Read`, `Edit` or `Write` tool names.
pub const TOOL_INPUT_FILE_PATH: &str = "file_path";
/// The `input` key of a `NotebookEdit` call: the path of the notebook it edits, where a file tool names `file_path`.
pub const TOOL_INPUT_NOTEBOOK_PATH: &str = "notebook_path";
/// The tool name of a shell call in the events log that the Claude Code, Codex and charlie_code backends write. Devin's
/// events carry `exec` and Antigravity's `run_command` for the same call. Hook matchers, tool-input readers and the
/// store's tool rows name the shell tool through it.
pub const SHELL_TOOL: &str = "Bash";
/// The Devin tool that runs a shell command. Its hook events carry no `cwd`, so the hook reads the project directory.
pub const DEVIN_SHELL_TOOL: &str = "exec";
/// The Antigravity tool that runs a shell command.
pub const ANTIGRAVITY_SHELL_TOOL: &str = "run_command";
/// The Devin tool that writes a whole file. Its `tool_input` names the file through `TOOL_INPUT_FILE_PATH`.
pub const DEVIN_WRITE_TOOL: &str = "write";
/// The Devin tool that replaces a string in a file. Its `tool_input` names the file through `TOOL_INPUT_FILE_PATH`.
pub const DEVIN_EDIT_TOOL: &str = "edit";
/// The Claude Code tool that reads a file. The read-budget hook measures its `file.content` and a read-only one-shot
/// disallows it.
pub const READ_TOOL: &str = "Read";
/// The Claude Code tool that writes a whole file. Its output echoes the written content, which the model never
/// reads, so the read-budget hook never withholds it.
pub const WRITE_TOOL: &str = "Write";
/// The Claude Code tool that replaces a string in a file. Its input names the file through `TOOL_INPUT_FILE_PATH`.
pub const EDIT_TOOL: &str = "Edit";
/// The Claude Code tool that applies several string replacements in one call. Its output echoes the written
/// content, like `WRITE_TOOL`.
pub const MULTI_EDIT_TOOL: &str = "MultiEdit";
/// The Claude Code tool that edits a notebook. Its output echoes the written content, like `WRITE_TOOL`.
pub const NOTEBOOK_EDIT_TOOL: &str = "NotebookEdit";
/// The Codex tool that applies a patch. Its hook input carries the patch text in `command`, and the guards read each
/// file header in that text.
pub const APPLY_PATCH_TOOL: &str = "apply_patch";
/// The Claude Code tool that lists files matching a pattern.
pub const GLOB_TOOL: &str = "Glob";
/// The Claude Code tool that searches file contents for a pattern.
pub const GREP_TOOL: &str = "Grep";
/// The Claude Code tool that loads a skill's instructions by name.
pub const SKILL_TOOL: &str = "Skill";
/// The JSON pointer to the content blocks of an event's message: the array a `user` or `assistant` event carries.
pub const MESSAGE_CONTENT_POINTER: &str = "/message/content";
/// The JSON pointer to the model id of an event's message, which an `assistant` event carries.
pub const MESSAGE_MODEL_POINTER: &str = "/message/model";
/// The JSON pointer to the token counts of an event's message, which an `assistant` event carries.
pub const MESSAGE_USAGE_POINTER: &str = "/message/usage";
/// The `type` of a live stream frame, which changes the pending draft message. The aggregator and the socket
/// replay emit it, and the stream coalescer and the projection read it.
pub const STREAM_FRAME: &str = "stream";
/// The committed message's flag that the page already holds its content from the stream frames, so the message frame
/// carries none of it.
pub const MESSAGE_CONTENT_STREAMED: &str = "content_streamed";
/// The `result` text an assistant message ended with: a `result` event marks the message that holds the answer's
/// last text, so a reader can tell each finished answer of a turn that holds several.
pub const ANSWER: &str = "answer";
/// An event's ordinal in its session's event log: the message view and the stream frames carry it, and the fork and
/// requests name the event they act on with it.
pub const EVENT_INDEX: &str = "event_index";
pub const MASTER_DONE: &str = "master_done";
pub const ASSISTANT_ERROR: &str = "assistant_error";
pub const QUOTA_EXHAUSTED: &str = "quota_exhausted";
pub const CLAUDE_ACCOUNT_LOGIN_REQUIRED: &str = "claude_account_login_required";
pub const STILL_THINKING: &str = "still_thinking";
pub const THINKING_SECONDS: &str = "thinking_seconds";
pub const INPUT_EVENT_ID: &str = "input_event_id";
pub const INPUT_EVENT_IDS: &str = "input_event_ids";
/// The task-input event's attachment list: the file records the operator attached to the message.
pub const UPLOADED_FILES: &str = "uploaded_files";
/// The task-input event's input kind, such as `voice`.
pub const INPUT_MODE: &str = "input_mode";
pub const TASK_DELEGATED: &str = "task_delegated";
/// The pool id a delegation's child runs under, written only when the child's session backend is a pool.
pub const POOL: &str = "pool";
pub const DELEGATE_INVOCATION: &str = "delegate_invocation";
pub const WORKER_SUMMARY: &str = "worker_summary";
pub const COMPLETE: &str = "complete";
pub const HANDLER_RESULT: &str = "handler_result";
pub const HANDLER_STATUS_OK: &str = "ok";
pub const HANDLER_STATUS_ERROR: &str = "error";
pub const SCHEDULED_TRIGGER: &str = "scheduled_trigger";
pub const SCHEDULED_RUN_SKIPPED: &str = "scheduled_run_skipped";
pub const SESSION_ATTACHED: &str = "session_attached";
pub const AGENT_MESSAGE: &str = "agent_message";
pub const IMPROVE_ITERATION_COMPLETED: &str = "improve_iteration_completed";
pub const IMPROVE_FAILED: &str = "improve_failed";
/// The id of one pending input: a task's queued message that a wake admits.
pub const INPUT_ID: &str = "input_id";
/// The session an `agent_message` came from.
pub const FROM_SESSION: &str = "from_session";
/// The display name of the session an `agent_message` came from.
pub const FROM_SESSION_NAME: &str = "from_session_name";
/// The key of an input admitted without a wake (`no_wake: true`): it starts no turn, and the session's next turn
/// claims it. `charliebot_tasks::dispatch::deferred_delivery` writes and reads it.
pub const NO_WAKE: &str = "no_wake";
/// The key of an `agent_message` block that marks the message as a nudge and names the event it nudges.
pub const NUDGE_OF: &str = "nudge_of";
/// The key of a thread platform block that holds the id of the message that mentioned the bot. The platform package
/// writes it, and the shared thread reader reads it.
pub const MENTION_ID: &str = "mention_id";
/// The key of a message's platform block that names the sender's role as the server decided it.
pub const SENDER_ROLE: &str = "sender_role";
/// The key of a platform block that names the platform user id of the message's author. The turn rule reads it: a block
/// without it, or with another id than the operator's, is not the operator's input.
pub const SENDER_USER_ID: &str = "sender_user_id";
/// The key of a platform block that names the bot that posted the message.
pub const BOT_ID: &str = "bot_id";
/// The `sender_role` of the operator's own message.
pub const OPERATOR_SENDER_ROLE: &str = "operator";
pub const WEB_REPLY: &str = "web_reply";
pub const WEB_REPLY_NOTICE: &str = "web_reply_notice";
/// The role of a reply a chat thread received. Its `platform` names the platform and its `content` is the reply.
pub const THREAD_REPLY_ROLE: &str = "thread_reply";
/// The name of a thread reply's cold-read check. A `cold_read_check` event carries it.
pub const THREAD_REPLY_CHECK: &str = "thread_reply";
pub const SLACK_REPLY: &str = "slack_reply";
pub const DISCORD_REPLY: &str = "discord_reply";
pub const FEISHU_REPLY: &str = "feishu_reply";
/// Each platform's audit record of a thread ack. An ack advances the session's read point over the
/// message ids it names.
pub const SLACK_ACK: &str = "slack_ack";
pub const DISCORD_ACK: &str = "discord_ack";
pub const FEISHU_ACK: &str = "feishu_ack";
pub const WEB_STATUS: &str = "web_status";
/// The stored user event's list of Waiting on you item ids that a complete page answer closed. Only the server
/// writes it; a client-sent value is a core-field collision.
pub const ANSWERED_ITEMS: &str = "answered_items";
/// The session field that turns the status checks of a turn's end off when it is `false`. A session created with it
/// false owes no status set or confirm; its web reply check still applies. Unset, the checks apply.
pub const STATUS_CHECKS: &str = "status_checks";
pub const WEB_STATUS_SUBTREE: &str = "web_status_subtree";
/// The key on a `web_status` event that lists the status fields the write changed. The web reply package writes the
/// list, and the turn text and the audit read it.
pub const WEB_STATUS_CHANGED: &str = "web_status_changed";
/// A confirmation through `charliebot web status confirm` that the stored status needs no change this turn. The
/// event records that the turn ran a status command; the For-you view hides it.
pub const WEB_STATUS_CONFIRMED: &str = "web_status_confirmed";
/// One run of the turn-end hook list: every entry's result, in list order. A block's reason is shown in an agent_message
/// whose `TURN_HOOKS_ID` names this event.
pub const TURN_HOOKS: &str = "turn_hooks";
/// The key on an agent_message that shows a block's reason: the id of the `turn_hooks` event that recorded the block.
pub const TURN_HOOKS_ID: &str = "turn_hooks_id";
/// One `charliebot session send` as its sender's log records it: `to_session`, `to_session_name` and `text`. It is no
/// input and no message of the chat.
pub const MESSAGE_SENT: &str = "message_sent";
/// The keys of a `message_sent` event.
pub const TO_SESSION: &str = "to_session";
pub const TO_SESSION_NAME: &str = "to_session_name";
pub const WEB_ASK_CHECK: &str = "web_ask_check";
pub const WEB_REPLY_CHECK: &str = "web_reply_check";
/// A command-side cold read or web reply wording hold.
/// The legacy `web_ask_check` and `web_reply_check` records keep their names; every reader maps them to `ask` and
/// `reply` through the web reply package's `cold_read_record_name`.
pub const COLD_READ_CHECK: &str = "cold_read_check";
pub const CONTEXT_COMPACTED: &str = "context_compacted";
pub const CONTEXT_COMPACT_FAILED: &str = "context_compact_failed";
pub const RESUME_CONTEXT_DROPPED: &str = "resume_context_dropped";
/// A resume dropped because no session anchor was found. Chat logs written before the snapshot reason keep it.
pub const RESUME_REASON_ANCHOR_MISSING: &str = "anchor_missing";
/// A worker's resume dropped because the previous run's prompt snapshot is gone, so the run starts from the chat.
pub const RESUME_REASON_PROMPT_SNAPSHOT_MISSING: &str = "prompt_snapshot_missing";
pub const RESUME_REASON_TRANSCRIPT_MISSING: &str = "transcript_missing";
pub const COMPACT_BOUNDARY: &str = "compact_boundary";
pub const COMMAND_PROGRESS: &str = "command_progress";
pub const HANG_DIAGNOSTICS: &str = "hang_diagnostics";
pub const TASK_STARTED: &str = "task_started";
pub const TASK_PROGRESS: &str = "task_progress";
pub const TASK_NOTIFICATION: &str = "task_notification";
pub const COMPACT_METADATA: &str = "compact_metadata";
pub const COMPACT_PRE_TOKENS: &str = "pre_tokens";
pub const COMPACT_POST_TOKENS: &str = "post_tokens";
/// The `system` event's `status` subtype field naming how a compaction ended; a failed compaction carries `failed`.
pub const COMPACT_RESULT: &str = "compact_result";
/// The `system` event's `status` subtype field carrying a failed compaction's error text.
pub const COMPACT_ERROR: &str = "compact_error";
pub const CONTEXT_READING: &str = "context_reading";
pub const CONTEXT_TOKENS: &str = "context_tokens";
pub const CONTEXT_FULL: &str = "context_full";
pub const CONTEXT_COMPACT_AT: &str = "context_compact_at";
pub const CLONE_START: &str = "clone_start";
/// The agent registered a message or publication. Its card carries the full body, and the operator approves it unless
/// its body starts with `[AI auto reply]`.
pub const DRAFT_REGISTERED: &str = "draft_registered";
/// A send went out, by the operator's click, by an agent's `[AI auto reply]` send, or by an agent's send of a review
/// verdict that the operator's own words give. Only the operator's click wakes the session that registered the draft.
pub const DRAFT_SENT: &str = "draft_sent";
/// A send failed. `outcome` reads `rejected` or `unknown`. The auto-reply handler sends again a draft that it registered
/// and that is still unsent, within its send window; no other path sends a failed draft again by itself.
pub const DRAFT_FAILED: &str = "draft_failed";
/// An unsent draft was withdrawn, so no caller can send it. `actor` names who withdrew it, and no session wakes.
pub const DRAFT_WITHDRAWN: &str = "draft_withdrawn";
/// A send held a draft for the operator's click and changed its text: `body` is what the card now shows and sends.
pub const DRAFT_HELD: &str = "draft_held";
/// A Slack message to the operator got no AI reply draft. `reason` reads `sensitive`, `external`, `no_reply` or
/// `undecided` (no decision could be written within an hour). The event sits in the cron-bound session's log, and its
/// `ts` names the thread parent of a burst that ends in a thread, else the burst's last message.
pub const AUTO_REPLY_SKIPPED: &str = "auto_reply_skipped";
/// The operator marked a Slack message to the operator as done on the auto-reply list. Its key is the `channel` and the
/// `ts` of the burst's last message, so each burst has its own mark.
pub const AUTO_REPLY_SEEN: &str = "auto_reply_seen";
/// The handler found a draft that Slack can no longer send: its message is gone or changed, or the operator answered
/// its burst. No run reads Slack for that draft again. The page does not show it, so the open draft keeps its label.
/// Its key is the `channel` and the `ts` of the draft's burst's last message.
pub const AUTO_REPLY_HELD: &str = "auto_reply_held";
pub const RUNNING_CHANGED: &str = "running_changed";
pub const UNREAD_CHANGED: &str = "unread_changed";
pub const SESSION_RENAMED: &str = "session_renamed";
pub const SESSION_GROUP_CHANGED: &str = "session_group_changed";
pub const TASK_TREE_CHANGED: &str = "task_tree_changed";
pub const TASK_CREATED: &str = "task_created";
pub const TASK_CLOSE_REQUESTED: &str = "task_close_requested";
/// The run that owns a `task_close_requested` fact. Only that run acts on the request, and a later run's start voids
/// it, so the writer and every reader name the field here.
pub const OWNER_RUN_ID: &str = "owner_run_id";
/// The results a task's work produced, as references such as `run:<id>` or `landed:<branch>@<sha>`. The close request,
/// the close and child-report facts, and every reader name the field here.
pub const RESULT_REFS: &str = "result_refs";
/// The run that an event, a run record or a delivered input names. Each writer and reader of those names the field here.
pub const RUN_ID: &str = "run_id";
/// The runs whose work a task's close reports. The close request, the close fact and every reader name the field here.
pub const RUN_IDS: &str = "run_ids";
/// The caller's id for one write. A write that repeats an id is the same request, so each request event, route body and
/// delegation payload that carries the id names the field here.
pub const REQUEST_ID: &str = "request_id";
/// The outcome a sequence reports for the task it closed. The close fact carries it, and the child report reads it in
/// place of the close outcome.
pub const SEQUENCE_OUTCOME: &str = "sequence_outcome";
pub const TASK_CLOSED: &str = "task_closed";
pub const TASK_REOPENED: &str = "task_reopened";
/// A task moved to another parent. The moved task's chat events carry it; the chat renders nothing for it.
pub const TASK_REPARENTED: &str = "task_reparented";
pub const RUN_STOP_REQUESTED: &str = "run_stop_requested";
/// The field that a run's stop response and run detail row carry: whether a stop was requested for the run. The stop
/// route and the run detail write it, and every reader names it here. It is not the `RUN_STOP_REQUESTED` event.
pub const STOP_REQUESTED: &str = "stop_requested";
pub const RUN_FINISHED: &str = "run_finished";
pub const RUN_LAUNCH_WITHHELD: &str = "run_launch_withheld";
pub const CHILD_REPORT: &str = "child_report";
/// The event types that a task's turn takes as input: a user message, an agent message, a scheduled trigger and a child
/// report. The admission of an input accepts only these types, and the turn-end check reads the turn's inputs as these.
pub const INPUT_EVENT_TYPES: [&str; 4] = [USER, AGENT_MESSAGE, SCHEDULED_TRIGGER, CHILD_REPORT];
/// The `task_delegated` and `child_report` facts' field holding the id of the child session they name. The delegate
/// route and the report builder write it, and the tree, the report composer and the session routes read it here.
pub const CHILD_SESSION_ID: &str = "child_session_id";
/// The `child_report` fact's field holding the id of the child's event that the report refers to. The report builder
/// writes it, and the tree's delivered-report set reads it here.
pub const CHILD_EVENT_ID: &str = "child_event_id";
pub const PROMPT_CHANGED: &str = "prompt_changed";
pub const TASK_IMPORTED: &str = "task_imported";
pub const RUN_HEADER: &str = "run_header";
/// The run header's display label for the backend that ran.
pub const BACKEND_LABEL: &str = "backend_label";
/// The run header's reference to the run's launch prompt file.
pub const LAUNCH_PROMPT_REF: &str = "launch_prompt_ref";
/// The run header's reference to the task spec file the run works from.
pub const TASK_SPEC_REF: &str = "task_spec_ref";
/// The run header's flag for a run that never started: a failed state with no recorded start. The worker transcript
/// writes it, and the message aggregator renders the launch failure from it.
pub const LAUNCH_FAILED: &str = "launch_failed";
pub const RUN_END: &str = "run_end";
/// The run's wall-clock length in seconds, in the `run_end` event that the worker transcript writes and the message
/// aggregator renders as [`THINKING_SECONDS`].
pub const RUN_DURATION_SECONDS: &str = "duration_seconds";
pub const RUN_ERROR: &str = "run_error";
pub const RUN_DELIVERY: &str = "run_delivery";
pub const TASK_INPUT_ACKNOWLEDGED: &str = "task_input_acknowledged";
/// The pending-input ids a task-inputs acknowledgement names: the request body carries the ids the caller asks to
/// acknowledge, and the [`TASK_INPUT_ACKNOWLEDGED`] event and the response carry only those that were still pending.
pub const INPUT_IDS: &str = "input_ids";
/// The event a session records when the listener of a place leaves it: the place moved to another session or was
/// removed. Its [`INPUT_IDS`] are the waiting inputs that left with it, so they are no longer pending here.
pub const LISTENER_MOVED: &str = "listener_moved";
/// True on a session's second copy of an input that left it by a move and came back with its place. The input is
/// pending there again, and the chat view draws only the first copy.
pub const RETURNED_INPUT: &str = "returned_input";
/// The platform of the place a `listener_moved` event names (`slack`, `discord`, `feishu`, `github`).
pub const LISTENER_PLATFORM: &str = "platform";
/// The place key a `listener_moved` event names, as the listener file is named.
pub const LISTENER_PLACE: &str = "place";
/// The session a `listener_moved` event moved the place to, or null when the place left with no new session.
pub const TO_SESSION_ID: &str = "to_session_id";
/// The `subtype` of the `system` event a listener writes into the session that holds the place: the place attached,
/// or it moved here. Its fields name the kind, the place label and the place's scope, and a move names its origin.
pub const LISTENER_SUBTYPE: &str = "listener";
/// The kind of a listener event: one of the `LISTENER_*` kind names below.
pub const LISTENER_KIND: &str = "kind";
/// The place label a listener event names, as the listener file stores it.
pub const LISTENER_LABEL: &str = "label";
/// Whether a listener event's place is a whole channel (`channel`) or one thread of it (`thread`).
pub const LISTENER_SCOPE: &str = "scope";
/// The count a listener event names: the waiting messages a move carried, or the ones a removal withdrew.
pub const LISTENER_COUNT: &str = "count";
/// The name of the session a `listener_moved` event moved the place to, or null when no session takes it.
pub const LISTENER_TO_SESSION_NAME: &str = "to_session_name";
/// The session a record was carried from: the session a `moved_here` listener event took the place from, and the
/// parent that a reparented task's subtree rule came from.
pub const FROM_SESSION_ID: &str = "from_session_id";
/// The name of the session a `moved_here` listener event took the place from.
pub const LISTENER_FROM_SESSION_NAME: &str = "from_session_name";
/// The place attached to a session that held none, or whose previous place it replaced.
pub const LISTENER_ATTACHED: &str = "attached";
/// The place moved here from the session that held it, carrying the waiting messages named in `count`.
pub const LISTENER_MOVED_HERE: &str = "moved_here";
/// The place moved from this session to another (`to_session_id`).
pub const LISTENER_MOVED_AWAY: &str = "moved_away";
/// The place left this session with no new session: the session listened to nothing.
pub const LISTENER_REMOVED: &str = "removed";
/// The `listener_moved` kind of a pull request that GitHub answers does not exist.
pub const LISTENER_NOT_FOUND: &str = "not_found";
/// The session attached another place, so the place it held left it.
pub const LISTENER_SWITCHED: &str = "switched";
pub const TASK_TRIGGERED: &str = "task_triggered";
pub const THINKING: &str = "thinking";
/// The `type` of a Codex rollout record that wraps one event of the thread in its `payload`.
pub const CODEX_EVENT_MSG: &str = "event_msg";
/// The `codex exec --json` event that carries one finished item. The codex translator and the usage waste scan both
/// read it, and both read the item names below from the same log.
pub const CODEX_ITEM_COMPLETED: &str = "item.completed";
/// The item `type` of a shell command the model ran.
pub const CODEX_COMMAND_EXECUTION: &str = "command_execution";
/// The field of a command item that holds what the command wrote.
pub const CODEX_AGGREGATED_OUTPUT: &str = "aggregated_output";
/// The item `type` of a set of file edits.
pub const CODEX_FILE_CHANGE: &str = "file_change";
/// The item `type` of a call to an MCP server's tool.
pub const CODEX_MCP_TOOL_CALL: &str = "mcp_tool_call";
pub const RATE_LIMIT_EVENT: &str = "rate_limit_event";
pub const RATE_LIMIT_INFO: &str = "rate_limit_info";
/// The `rate_limit_info` field naming the account's state for the window: a rejection, a warning, or an allowed run.
pub const RATE_LIMIT_STATUS: &str = "status";
/// The [`RATE_LIMIT_STATUS`] value of a window whose account may not run until the window resets.
pub const RATE_LIMIT_STATUS_REJECTED: &str = "rejected";
/// The [`RATE_LIMIT_STATUS`] value of a window near exhaustion that still lets the run continue.
pub const RATE_LIMIT_STATUS_ALLOWED_WARNING: &str = "allowed_warning";
/// The `rate_limit_info` field naming the quota window the status came from, such as `five_hour`.
pub const RATE_LIMIT_TYPE: &str = "rateLimitType";
/// The `rate_limit_info` flag that is true while the run draws on the overage past its rejected window.
pub const RATE_LIMIT_IS_USING_OVERAGE: &str = "isUsingOverage";
/// The `rate_limit_info` field holding the epoch seconds a rejected window resets at.
pub const RATE_LIMIT_RESETS_AT: &str = "resetsAt";
pub const BACKEND_SWITCHED: &str = "backend_switched";
pub const QUOTA_FAILOVER: &str = "quota_failover";
/// The `quota_failover` field naming why the backend changed.
pub const QUOTA_FAILOVER_REASON: &str = "reason";
/// The `quota_failover` field naming the `backends.pools` entry that moved the work to another member.
pub const QUOTA_FAILOVER_SET: &str = "set";
/// The `quota_failover` field carrying the instant the member that failed recovers its quota, empty when the change
/// names none.
pub const QUOTA_FAILOVER_RECOVERS_AT: &str = "recovers_at";
/// The `quota_failover` field carrying the handoff summary state of the run the change started: a mid-turn retry, or
/// a manager turn that starts on the member the pool switched to.
pub const QUOTA_FAILOVER_SUMMARY: &str = "summary";
/// The [`QUOTA_FAILOVER_SUMMARY`] value of a run whose handoff summary was assembled.
pub const QUOTA_SUMMARY_OK: &str = "ok";
/// The [`QUOTA_FAILOVER_SUMMARY`] value that opens an unassembled summary; the reason follows a colon and a space.
pub const QUOTA_SUMMARY_UNAVAILABLE: &str = "unavailable";
/// The reason of a change forced by a spent quota.
pub const QUOTA_REASON_QUOTA_ERROR: &str = "quota_error";
/// The reason of a change forced by a member that refused authentication or model access.
pub const QUOTA_REASON_ACCESS_REFUSED: &str = "access_refused";
/// The reason of a change away from a member whose call outlived its time cap.
pub const QUOTA_REASON_TIMEOUT: &str = "timeout";
/// The reason of a change away from a pool member whose iteration failed for a reason other than its quota.
pub const QUOTA_REASON_ITERATION_FAILURE: &str = "iteration_failure";
/// The reason of a turn-start change away from a member near exhaustion.
pub const QUOTA_REASON_NEAR_EXHAUSTION: &str = "near_exhaustion";
/// The reason of a turn-start change back to a subscription that reset.
pub const QUOTA_REASON_SUBSCRIPTION_RESET: &str = "subscription_reset";
/// The reason of a turn-start change back to a pay-as-you-go member that the pool lists earlier.
pub const QUOTA_REASON_EARLIER_MEMBER_AVAILABLE: &str = "earlier_member_available";
pub const MODEL_FALLBACK_NOTICE: &str = "model_fallback_notice";
/// The configured model in a `model_fallback_notice` payload.
pub const CONFIGURED_MODEL: &str = "configured_model";
/// The models the backend served instead, in the same payload.
pub const SERVED_MODELS: &str = "served_models";
/// The reason the backend fell back, in the same payload; absent when the backend did not report one.
pub const FALLBACK_NOTICE_REASON: &str = "reason";
/// Whether the fallback is a subagent's, in the same payload; absent for the main conversation.
pub const FALLBACK_NOTICE_SUBAGENT: &str = "subagent";
pub const BACKEND_OVERLAY_INACTIVE: &str = "backend_overlay_inactive";
pub const OVERLAY_REASON_UNREADABLE: &str = "unreadable";
pub const BACKEND_OVERLAY_UNDECLARED: &str = "backend_overlay_undeclared";
pub const USAGE_INPUT_TOKENS: &str = "input_tokens";
pub const USAGE_OUTPUT_TOKENS: &str = "output_tokens";
pub const USAGE_CACHE_READ_INPUT_TOKENS: &str = "cache_read_input_tokens";
pub const USAGE_CACHE_CREATION_INPUT_TOKENS: &str = "cache_creation_input_tokens";
/// The usage object's split of its cache writes by duration. It holds `ephemeral_1h_input_tokens` and
/// `ephemeral_5m_input_tokens`.
pub const USAGE_CACHE_CREATION: &str = "cache_creation";
pub const USAGE_EPHEMERAL_1H_INPUT_TOKENS: &str = "ephemeral_1h_input_tokens";
/// The share of the input tokens that the provider served from its cache.
pub const USAGE_CACHED_INPUT_TOKENS: &str = "cached_input_tokens";
pub const RESULT_TOTAL_COST_USD: &str = "total_cost_usd";
/// The HTTP status of the API call behind an event's failure: a Claude Code `result` event and an `assistant`
/// API-error message both carry it. The Claude relay's lost-login check, the backend pool's temporary-failure check
/// and the improve loop's blocker judgment read it.
pub const API_ERROR_STATUS: &str = "api_error_status";
/// The native session a result event names: the backend's own session id, such as Claude Code's session or a Codex
/// thread. Its `total_cost_usd` is that session's running total, so the usage fold counts only the increase.
pub const NATIVE_SESSION_ID: &str = "session_id";
/// The `modelUsage` entry field that says how the model's cost was priced.
pub const COST_BASIS: &str = "costBasis";
/// The [`COST_BASIS`] value of a model whose cost the backend cannot price.
pub const COST_BASIS_UNKNOWN: &str = "unknown";
/// The session usage field that names a cost error: a native session's cumulative reading fell.
pub const TOTAL_COST_ERROR: &str = "total_cost_error";
/// The per-model usage table, keyed by model name, that a result event or a cost-state row carries.
pub const MODEL_USAGE: &str = "modelUsage";
/// The result event's context snapshot: the model, its context limit and the token counts at the result.
pub const CONTEXT_SNAPSHOT: &str = "context_snapshot";

/// The server's ready log event: the startup path logs it once the ready-phase services have started, and the
/// recovery check's digest drops it as a timing-only line.
pub const SERVER_READY_EVENT: &str = "server_ready";
/// One startup segment's log event: the startup clock logs one per segment, and the recovery check's digest drops it
/// as a timing-only line.
pub const STARTUP_SEGMENT_EVENT: &str = "startup_segment";
/// The log event of a task-tree recovery pass that ran to its end, with the milliseconds and reads of each phase. The
/// recovery check's digest drops it as a timing-only line, and `scripts/release/startup-lab.sh` reads its fields.
pub const TASK_TREE_RECOVERY_PHASES_EVENT: &str = "task_tree_recovery_phases";
/// The log event of one run that recovery reattaches. The server switch's scripts under `scripts/switch/` wait for this
/// line by name.
pub const TASK_RECOVERY_RESUME_EVENT: &str = "task_recovery_resume";
/// The log event a request handler writes when its error escapes: the internal-error response, the websocket gate's
/// refusal and the SSE relay's failed step all log it.
pub const REQUEST_EXCEPTION_EVENT: &str = "Exception in ASGI application";
/// The log event of a stop step that outlasts its slow-step mark: the HTTP drain, the socket close and each service stop.
pub const STOP_STEP_SLOW_EVENT: &str = "stop_step_slow";
/// The log event of a compaction notice from a run's transcript: the store's compaction handler and the task worker
/// both log it.
pub const CC_CONTEXT_COMPACTED_EVENT: &str = "cc_context_compacted";
/// The log event of a failed compaction notice: the store's compaction handler and the task worker both log it.
pub const CC_CONTEXT_COMPACT_FAILED_EVENT: &str = "cc_context_compact_failed";
/// The log event a hot-reloaded `config.yaml` writes when its reload fails: the server's state, the feature context
/// and each feature's own config cache log it.
pub const CONFIG_RELOAD_FAILED_EVENT: &str = "config_reload_failed";
/// The log event a hot-reloaded `credentials.yaml` writes when its reload fails: the server's state, the feature
/// context and each feature's own credentials cache log it.
pub const CREDENTIALS_RELOAD_FAILED_EVENT: &str = "credentials_reload_failed";
/// The log event a spawned background task writes when its future fails: thread entry tasks and runtime background
/// work use it.
pub const BACKGROUND_TASK_FAILED_EVENT: &str = "background_task_failed";
/// The log event a backend's termination writes when the child outlives the kill grace, or when terminating a child
/// whose spawn step failed fails. The runner's graceful shutdown passes the same name as its reason, and its timeout
/// log writes it.
pub const BACKEND_TERMINATE_TIMEOUT_EVENT: &str = "backend_terminate_timeout";

/// Stored event types that the store folds and the usage fold name. Each one is handled or ignored by name, so a replay
/// logs nothing for it; a stored type that no constant here names is logged once per replay pass.
pub const AI_TITLE: &str = "ai-title";
pub const ATIS_LATCH: &str = "atis-latch";
pub const ATTACHMENT: &str = "attachment";
pub const COMMAND: &str = "command";
pub const COMMAND_LIFECYCLE: &str = "command_lifecycle";
pub const CONTEXT: &str = "context";
pub const CONTINUATION_RAN: &str = "continuation_ran";
pub const COST_STATE: &str = "cost-state";
pub const FEATURE_EVENT: &str = "feature_event";
pub const FILE_HISTORY_SNAPSHOT: &str = "file-history-snapshot";
pub const FILE_WRITE: &str = "file_write";
pub const IMPROVE_COMPLETED: &str = "improve_completed";
pub const IMPROVE_STOPPED: &str = "improve_stopped";
pub const LAST_PROMPT: &str = "last-prompt";
pub const MODE: &str = "mode";
pub const OBSERVATION: &str = "observation";
pub const PERMISSION_MODE: &str = "permission-mode";
pub const POLICY_TABLE_CHANGED: &str = "policy_table_changed";
pub const PR_LINK: &str = "pr-link";
pub const QUEUE_OPERATION: &str = "queue-operation";
pub const SESSION: &str = "session";
pub const THOUGHT: &str = "thought";
pub const TOOL_PROGRESS: &str = "tool_progress";
/// Stored system subtypes that the store folds and the usage fold name. Like the types above, each is handled or
/// ignored by name.
pub const API_RETRY: &str = "api_retry";
pub const CODE_CHANGE_PUBLISHED: &str = "code_change_published";
pub const COMMANDS_CHANGED: &str = "commands_changed";
pub const HOOK_PROGRESS: &str = "hook_progress";
pub const HOOK_RESPONSE: &str = "hook_response";
pub const HOOK_STARTED: &str = "hook_started";
pub const INFORMATIONAL: &str = "informational";
pub const MODEL_CONSENT_FALLBACK: &str = "model_consent_fallback";
pub const MODEL_REFUSAL_FALLBACK: &str = "model_refusal_fallback";
pub const NOTIFICATION: &str = "notification";
pub const PER_TURN_EFFORT_CHANGED: &str = "per_turn_effort_changed";
pub const PERMISSION_DENIED: &str = "permission_denied";
pub const TASK_UPDATED: &str = "task_updated";
pub const TUI_MENU_DISMISSED: &str = "tui_menu_dismissed";
pub const TURN_DURATION: &str = "turn_duration";
pub const VCS_STATE_CHANGED: &str = "vcs_state_changed";

/// Field reads shared by `serde_json::Value` and the store's compact parsed events, so the
/// event-type helpers and the message aggregator read either form in place.
pub trait EventFields: Sized {
  /// The value of an object field, or `None` when this is not an object with that key.
  fn field(&self, key: &str) -> Option<&Self>;

  /// The string content of the value, or `None` for other forms.
  fn as_str_field(&self) -> Option<&str>;

  /// Whether the value is a string.
  fn is_str(&self) -> bool {
    self.as_str_field().is_some()
  }

  /// Whether the value is an object.
  fn is_object(&self) -> bool;

  /// Whether this is an object holding `key`.
  fn has_field(&self, key: &str) -> bool {
    self.is_object() && self.field(key).is_some()
  }

  /// The string items of an array value; other forms have none.
  fn string_items(&self) -> Vec<&str>;

  /// Whether the value is JSON `null`.
  fn is_null(&self) -> bool;

  /// The boolean, or `None` for other forms.
  fn as_bool_field(&self) -> Option<bool>;

  /// The number as an `i64`, or `None` for other forms.
  fn as_i64_field(&self) -> Option<i64>;

  /// The number as a `u64`, or `None` for other forms.
  fn as_u64_field(&self) -> Option<u64>;

  /// The number as an `f64`, or `None` for other forms.
  fn as_f64_field(&self) -> Option<f64>;

  /// The items of an array value, or `None` for other forms.
  fn array_items(&self) -> Option<&[Self]>;

  /// The field count of an object value, or `None` for other forms.
  fn object_len(&self) -> Option<usize>;

  /// An owned `serde_json::Value` copy of this value, for output that must own its JSON.
  fn to_owned_value(&self) -> Value;
}

impl EventFields for Value {
  fn field(&self, key: &str) -> Option<&Self> {
    self.get(key)
  }

  fn as_str_field(&self) -> Option<&str> {
    self.as_str()
  }

  fn is_object(&self) -> bool {
    self.is_object()
  }

  fn string_items(&self) -> Vec<&str> {
    self
      .as_array()
      .map(|items| items.iter().filter_map(Value::as_str).collect())
      .unwrap_or_default()
  }

  fn is_null(&self) -> bool {
    self.is_null()
  }

  fn as_bool_field(&self) -> Option<bool> {
    self.as_bool()
  }

  fn as_i64_field(&self) -> Option<i64> {
    self.as_i64()
  }

  fn as_u64_field(&self) -> Option<u64> {
    self.as_u64()
  }

  fn as_f64_field(&self) -> Option<f64> {
    self.as_f64()
  }

  fn array_items(&self) -> Option<&[Self]> {
    self.as_array().map(Vec::as_slice)
  }

  fn object_len(&self) -> Option<usize> {
    self.as_object().map(Map::len)
  }

  fn to_owned_value(&self) -> Value {
    self.clone()
  }
}

/// The truth value of a JSON value: `None`, `False`, zero, and empty strings, arrays and objects are false.
pub fn is_truthy(value: &impl EventFields) -> bool {
  if value.is_null() {
    return false;
  }
  if let Some(flag) = value.as_bool_field() {
    return flag;
  }
  if let Some(number) = value.as_f64_field() {
    return number != 0.0;
  }
  if let Some(text) = value.as_str_field() {
    return !text.is_empty();
  }
  if let Some(items) = value.array_items() {
    return !items.is_empty();
  }
  value.object_len().is_some_and(|len| len > 0)
}

/// Return whether an event is a real user message rather than a tool-result echo.
pub fn is_real_user_message(event: &impl EventFields) -> bool {
  event.field("type").and_then(EventFields::as_str_field) == Some(USER)
    && event.field("content").is_some_and(EventFields::is_str)
}

pub const SUMMON_BACKLOG_PREFIX: &str =
  "Thread messages posted before this mention that no session had read:\n";

/// Whether `line` opens with a Slack user id as its sender label, such as `U0123ABC: `.
fn starts_with_slack_sender_label(line: &str) -> bool {
  line.split_once(": ").and_then(|(label, _)| label.strip_prefix('U')).is_some_and(|id| {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
  })
}

/// The `request_id` prefix `scripts/switch-server.sh` puts, with the session's id and a mark of the use, on the message
/// of its probe turn.
pub const SWITCH_PROBE_REQUEST_PREFIX: &str = "switch-server-probe:";

/// The `request_id` prefix `scripts/switch/chat-check.mjs` puts, with the session's id and a mark of the use, on the
/// message it sends.
pub const SWITCH_CHAT_CHECK_REQUEST_PREFIX: &str = "switch-chat-check:";

/// Whether `request_id` is a switch check's message to this session: `prefix`, the session's own id, then nothing or
/// `:` and the mark of one use of the session.
pub fn is_switch_check_request(request_id: &str, prefix: &str, session_id: &str) -> bool {
  request_id
    .strip_prefix(prefix)
    .and_then(|rest| rest.strip_prefix(session_id))
    .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// A draft body that starts with this prefix may be sent by its agent run, and a message that starts with it is not
/// the operator's own text.
pub const AI_AUTO_REPLY_PREFIX: &str = "[AI auto reply]";

/// `text` without its leading [`AI_AUTO_REPLY_PREFIX`], or `text` itself when it has none.
pub fn without_ai_auto_reply_prefix(mut text: &str) -> &str {
  // A remaining prefix would still authorize an agent to retry the held draft.
  while let Some(rest) = text.strip_prefix(AI_AUTO_REPLY_PREFIX) {
    text = rest.trim_start();
  }
  text
}

/// Whether `text` is an auto reply that an agent wrote, not the account holder's own text.
pub fn is_auto_reply(text: &str) -> bool {
  text.trim_start().starts_with(AI_AUTO_REPLY_PREFIX)
}

/// The operator's own text for taste and memory extraction. The server's switch probe is not the operator's. A summon whose text after the backlog still has a Slack
/// sender label line yields `None`: stored events with unindented backlogs can leave a colleague's lines there.
pub fn operator_message_text(event: &impl EventFields) -> Option<&str> {
  let mut text = event.field("content")?.as_str_field()?;
  let request_id = event.field(REQUEST_ID).and_then(EventFields::as_str_field);
  if request_id.is_some_and(|id| id.starts_with(SWITCH_PROBE_REQUEST_PREFIX)) {
    return None;
  }
  if !is_real_user_message(event) {
    if !is_platform_summon(event)
      || !THREAD_PLATFORM_KEYS.iter().any(|key| {
        event.field(key).is_some_and(|block| {
          !block.has_field(NUDGE_OF)
            && block.field(SENDER_ROLE).and_then(EventFields::as_str_field)
              == Some(OPERATOR_SENDER_ROLE)
        })
      })
    {
      return None;
    }
    if let Some(backlog) = text.strip_prefix(SUMMON_BACKLOG_PREFIX) {
      text = backlog.split_once("\n\n")?.1;
      if text.lines().any(starts_with_slack_sender_label) {
        return None;
      }
    }
  }
  (!is_auto_reply(text)).then_some(text)
}

/// The platform block key of a Slack message. The Slack listener also uses it as the platform's name.
pub const SLACK_PLATFORM_KEY: &str = "slack";

/// The platform block key of a Discord message. The Discord listener also uses it as the platform's name.
pub const DISCORD_PLATFORM_KEY: &str = "discord";

/// The platform block key of a Feishu message. The Feishu listener also uses it as the platform's name.
pub const FEISHU_PLATFORM_KEY: &str = "feishu";

/// The thread platforms that can summon a session. Each platform listener writes its summon block under its
/// platform key.
pub const THREAD_PLATFORM_KEYS: &[&str] =
  &[SLACK_PLATFORM_KEY, DISCORD_PLATFORM_KEY, FEISHU_PLATFORM_KEY];

/// The platform block key of a message that a listened GitHub pull request delivered.
pub const GITHUB_PLATFORM_KEY: &str = "github";

/// The block keys of every message that arrives from an outside platform, which the page draws as an arriving message.
/// GitHub is one of them and no thread platform: its messages summon nothing and ask for no reply.
pub const ARRIVAL_PLATFORM_KEYS: &[&str] =
  &[SLACK_PLATFORM_KEY, DISCORD_PLATFORM_KEY, FEISHU_PLATFORM_KEY, GITHUB_PLATFORM_KEY];

/// Return whether an event is a thread platform summon: an `agent_message` whose `slack`, `discord` or `feishu` block
/// has no `nudge_of`. A nudge wakes a session on a thread it already joined and repeats no request.
pub fn is_platform_summon(event: &impl EventFields) -> bool {
  carries_block_of(event, THREAD_PLATFORM_KEYS)
}

/// Return whether an event is a message that an outside platform delivered: a thread platform summon or a GitHub
/// message.
pub fn is_platform_arrival(event: &impl EventFields) -> bool {
  carries_block_of(event, ARRIVAL_PLATFORM_KEYS)
}

fn carries_block_of(event: &impl EventFields, keys: &[&str]) -> bool {
  event.field("type").and_then(EventFields::as_str_field) == Some(AGENT_MESSAGE)
    && keys.iter().any(|key| {
      event.field(key).is_some_and(|block| block.is_object() && !block.has_field(NUDGE_OF))
    })
}

/// Return whether a chat message is one the dialog shows: a real user message or a thread platform summon. The
/// server's events route and the CLI's dialog both select with this rule.
///
/// An event names its kind in `type`; a rendered message, as the events route returns it, names it in `role`. The kind
/// is read from `type` and falls back to `role`. Messages of other kinds return before any copy is made.
pub fn is_user_or_summon_message(message: &Value) -> bool {
  let Some(kind) = message.get("type").or_else(|| message.get("role")).and_then(Value::as_str)
  else {
    return false;
  };
  if kind != USER && kind != AGENT_MESSAGE {
    return false;
  }
  let mut event = message.clone();
  event["type"] = Value::String(kind.to_owned());
  is_real_user_message(&event) || is_platform_arrival(&event)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn operator_text_excludes_other_senders_nudges_and_automatic_replies() {
    assert_eq!(operator_message_text(&json!({"type":"user","content":"yes"})), Some("yes"));
    let quoted = json!({"type":"user","content":"U0123ABC: quoted"});
    assert_eq!(operator_message_text(&quoted), Some("U0123ABC: quoted"));
    assert_eq!(operator_message_text(&json!({"type":"user","content":" [AI auto reply]"})), None);
    for key in ["slack", "discord", "feishu"] {
      let mut event = json!({"type":"agent_message", (key): {}, "content":"yes"});
      assert_eq!(operator_message_text(&event), None);
      for role in ["colleague", "bot", "other"] {
        event[key]["sender_role"] = json!(role);
        assert_eq!(operator_message_text(&event), None);
      }
      event[key]["sender_role"] = json!("operator");
      assert_eq!(operator_message_text(&event), Some("yes"));
      for history in ["A: old", "A: old\ncontinued\nB: older"] {
        let prefix = format!("{SUMMON_BACKLOG_PREFIX}{history}\n\n");
        event["content"] = json!(format!("{prefix}first\n\nsecond"));
        assert_eq!(operator_message_text(&event), Some("first\n\nsecond"));
        event["content"] = json!(format!("{prefix}  [AI auto reply] yes"));
        assert_eq!(operator_message_text(&event), None);
      }
      // An unindented backlog with a blank line inside a message leaves a colleague's line after the cut.
      event["content"] =
        json!(format!("{SUMMON_BACKLOG_PREFIX}A: old\n\nU0123ABC: colleague text\n\nyes"));
      assert_eq!(operator_message_text(&event), None);
      event["content"] = json!(["yes"]);
      assert_eq!(operator_message_text(&event), None);
      event["content"] = json!("yes");
      event[key]["nudge_of"] = json!("prior");
      assert_eq!(operator_message_text(&event), None);
    }
  }

  #[test]
  fn user_or_summon_message_matches_real_user_and_platform_summons() {
    // Real user messages, as events and as rendered messages
    assert!(is_user_or_summon_message(&json!({"type": "user", "content": "hello"})));
    assert!(is_user_or_summon_message(&json!({"role": "user", "content": "hello"})));

    // Tool-result echoes in user role are NOT real user messages
    assert!(!is_user_or_summon_message(&json!({
      "type": "user",
      "content": [{"type": "tool_result", "tool_use_id": "toolu_1"}]
    })));

    // Assistant and tool messages are NOT user messages
    assert!(!is_user_or_summon_message(
      &json!({"type": "assistant", "role": "assistant", "content": "I did it"})
    ));
    assert!(!is_user_or_summon_message(
      &json!({"type": "tool", "role": "tool", "content": "output"})
    ));

    // Platform summons, as events and as rendered messages
    assert!(is_user_or_summon_message(&json!({
      "type": "agent_message",
      "content": "summon text",
      "slack": {"event_id": "Ev123"}
    })));
    assert!(is_user_or_summon_message(&json!({
      "role": "agent_message",
      "content": "summon text",
      "slack": {"event_id": "Ev123"}
    })));
    assert!(is_user_or_summon_message(&json!({
      "type": "agent_message",
      "content": "discord summon",
      "discord": {"channel_id": "ch1"}
    })));
    assert!(is_user_or_summon_message(&json!({
      "type": "agent_message",
      "content": "feishu summon",
      "feishu": {"message_id": "om_123"}
    })));

    // Platform nudge is NOT a summon
    assert!(!is_user_or_summon_message(&json!({
      "type": "agent_message",
      "content": "nudge",
      "slack": {"event_id": "Ev123", "nudge_of": "parent_msg"}
    })));

    // A non-object or a kind-less message is not selected
    assert!(!is_user_or_summon_message(&json!("user")));
    assert!(!is_user_or_summon_message(&json!({"content": "hello"})));
  }
}
