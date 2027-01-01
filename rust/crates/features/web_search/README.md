# charliebot-web-search

The web search an agent runs through the server: `POST /api/web-search/mcp`, an MCP streamable-HTTP endpoint with one
tool, `web_search`.

The endpoint backends (`cc-anthropic-compatible` and `cc-openai-compatible`) disallow Claude Code's built-in
`WebSearch`, because their endpoint either refuses it or answers without a search. Their session command mounts this
endpoint instead with `--mcp-config`, under the server name `charliebot-web`. The mount's header carries
`Bearer ${CHARLIEBOT_RUN_TOKEN}`, which Claude Code expands from the run's environment, so no token travels in an
argument. The endpoint sits under the server's access gate.

## The search

A `tools/call` with a query runs one Google `generateContent` request with the `google_search` tool, on the model and
`api_base` of the `backends.calls.web_search` option, authenticated with the `api_key` of the credential that option
names. The tool result is the candidate's text followed by one line per grounding source, with each Google redirect URL
resolved to its real URL ([search.rs](src/search.rs)). A URL that does not resolve keeps its redirect URL and the
failure text.

An unset `backends.calls.web_search` key, a credential the profile lacks, a non-200 answer and an answer without a
candidate are each a tool error (`isError: true`) whose text names the key, the credential or the status code and the
start of the upstream body.

## The MCP surface

[mcp.rs](src/mcp.rs) answers the MCP methods. A method it does not serve must answer method-not-found (`-32601`),
because Claude Code sends `server/discover` before `initialize` and falls back on that answer.
