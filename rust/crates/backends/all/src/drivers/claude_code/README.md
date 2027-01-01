# charliebot-backends: claude_code driver

The `cc-claude` backend type (`web/backends/claude_code`): the Claude Code process, its logins (placed through the
agents crate's slot selector by `claude_pool.rs`), launch, lifecycle, environment, event translation, compaction,
mid-turn delivery, and the Claude Code usage source.

The endpoint backends built here (`AnthropicEndpointBackend`) disallow Claude Code's built-in `WebSearch` and mount
the server's `charliebot-web` MCP tool instead, which `features/web_search` serves.

## Configuration

[options.rs](options.rs) holds the option keys. A lookup run (`claude_lookup.rs`) answers a page question: one headless run that can read and can change nothing. Its
transcript is kept, so the usage source counts it.

Claude Code's own subagents stay off: every run kind, one-shot run and compaction disallows the `Agent` tool.
A review run also disallows `Read` of
image and PDF files (`review_non_text_read_rules`) when its option sets `enable_review_image_reads: false`: such a Read
returns a non-text content block, and an endpoint that rejects those blocks needs a review request that carries text
only. The `enable_review_image_reads` key is declared by the `cc-anthropic-compatible` and `cc-openai-compatible`
options and defaults to true; a `cc-claude` option has none, since Anthropic's own API takes image blocks.
A change to `config.star` reaches runs without a restart once the server accepts it. Until then it keeps the previous
configuration ([config_watch](../../../../../app/server/src/config_watch/mod.rs)).

Each `cc-claude` option runs only on the login its `account: <label>` names, one of the labels in `accounts.claude`; a
pool of such options chooses between logins. An entry without `account`, while logins are listed, loads as one hidden
option per login (`<id>-<label>`) plus a pool under the entry's id (`charliebot_core::config`,
`account_expansion`). The config check refuses an unknown label (naming the option id and the label) and an `account`
while no login is listed.

[claude_launch.rs](claude_launch.rs) declares the default auto-compact window (433000) and the reserves used by
[claude_code.rs](claude_code.rs) to compute the usage panel’s reading limits. A `cc-claude` option may set
`context_window` (an integer of at least 100000) for its launches, panel readings and compaction calls.
An option without the key keeps the existing default or
host-exported window. The `cc-anthropic-compatible` type requires the same key; both types use `options::context_window`
for validation and refuse invalid values with an error naming the option. Claude Code clamps a value below 100K to 100K
with a warning, so CharlieBot refuses it at config load.
