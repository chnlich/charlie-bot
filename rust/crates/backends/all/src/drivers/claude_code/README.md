# charliebot-backends: claude_code driver

The `cc-claude` backend type (`web/backends/claude_code`): the Claude Code process, its logins (placed through the
agents crate's slot selector by `claude_pool.rs`), launch, lifecycle, environment, event translation, compaction,
mid-turn delivery, and the Claude Code usage source.

The endpoint backends built here (`AnthropicEndpointBackend`) disallow Claude Code's built-in `WebSearch` and mount
the server's `charliebot-web` MCP tool instead, which `features/web_search` serves.

## Configuration

The package registers the `claude_code:` section. `enable_subagents` (default false) gives manager turns, work runs
and improve iterations Claude Code's own subagents (the `Agent` tool): `headless_disallowed_tools` leaves `Agent` off
those run kinds' `--disallowed-tools` value. Review runs, scheduled steps, one-shot runs and compaction always
disallow `Agent`, and the setup check reads the work-run list with the switch on. A review run also disallows `Read` of
image and PDF files (`review_non_text_read_rules`) when its option sets `enable_review_image_reads: false`: such a Read
returns a non-text content block, and an endpoint that rejects those blocks needs a review request that carries text
only. The `enable_review_image_reads` key is declared by the `cc-anthropic-compatible` and `cc-openai-compatible`
options and defaults to true; a `cc-claude` option has none, since Anthropic's own API takes image blocks. The server
re-reads `config.yaml` for each run, so an edit reaches the next run without a restart.

Each `cc-claude` option runs only on the login its `account: <label>` names, one of the labels in `accounts.claude`; a
pool of such options chooses between logins. An entry without `account`, while logins are listed, loads as one hidden
option per login (`<id>-<label>`) plus a priority pool under the entry's id (`charliebot_core::config`,
`account_expansion`). The config check refuses an unknown label (naming the option id and the label) and an `account`
while no login is listed.

A `cc-claude` option may set `context_window` (an integer of at least 100000) to replace the declared auto-compact
window (433000) in the launch environment of its own runs, for every run kind, in the reading limits behind its usage
panel, and in the compaction calls of its sessions. An option without the key keeps the existing default or
host-exported window. The `cc-anthropic-compatible` type requires the same key; both types use `options::context_window`
for validation and refuse invalid values with an error naming the option. Claude Code clamps a value below 100K to 100K
with a warning, so CharlieBot refuses it at config load.

## Public API

| Rust item |
| --- |
| `charliebot_backends::drivers::claude_code` and `charliebot_backends::drivers::claude_code::register` |
| `ClaudeCodeBackend`, `ClaudeCodeBackend::build_command`, and its `AgentBackend` methods |
| `HEADLESS_DISALLOWED_TOOLS`, `DISALLOWED_TOOLS_FLAG`, `INSTRUCTIONS_WRITTEN_EVENT` |
| `claude_config::{ClaudeCodeConfig, enable_subagents, parse_claude_code, dump_claude_code}` |
| `claude_child_env`, `claude_reading_limits`, `claude_reading_limits_from`, and `fallback_notice::ClaudeFallbackDetector` |
| `claude_launch::{AUTO_COMPACT_WINDOW_ENV, AUTOCOMPACT_PCT_OVERRIDE_ENV, MAX_CONTEXT_TOKENS_ENV, SIMPLE_SYSTEM_PROMPT_ENV, AUTO_COMPACT_DEFAULT, COMPACT_OUTPUT_RESERVE, COMPACT_CONTEXT_RESERVE, DISABLE_CONNECTOR_SETTINGS_KEY, FAST_MODE_SETTINGS_KEY, HEADLESS_FORWARDED_ENV, headless_claude_env, insert_request_env}` |
| `claude_lifecycle::EXCLUDE_DYNAMIC_SECTIONS_FLAG`, `ClaudeCliLifecycle`, `ClaudeCodeLifecycle`, `ClaudeCodeLifecycle::new`, and `Default` |
| `event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED` |
| `ClaudeCodeFactory` and its `BackendFactory::build` implementation |
| `options::option_model` |
| `options::{context_window, MIN_CONTEXT_WINDOW}` and `claude_option_reading_limits` |
| `login_dirs::{CLAUDE_CONFIG_DIR_ENV, default_claude_dir, claude_config_dir, config_dir_path}` |
| `claude_code::one_shot_text` implementation, and `charliebot_backends::drivers::claude_code::one_shot_env_from` |
| `charliebot_backends::drivers::claude_code::AnthropicEndpointBackend`, `AnthropicEndpointBackend::new`, and its `AgentBackend` methods |
| `charliebot_backends::drivers::claude_code::claude_model_env` |
