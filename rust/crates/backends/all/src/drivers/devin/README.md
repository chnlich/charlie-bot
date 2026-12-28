# charliebot-backends: devin driver

The `devin` backend type: the Devin CLI's ACP server on stdio (`devin acp`), with the session in bypass mode so every
tool call runs unattended. A run directory a pre-ACP print-mode process left keeps the old `--print`/`--export` path
so its turn still materializes.

## Public API

- `charliebot_backends::drivers::devin::{register, register_with_host, PACKAGE, USAGE_SOURCE}`. The type's `factory`, `options`,
  `logins`, `devin_cli` and `export` modules are private.

## Option

An option names `type: devin`, an `id`, a `label`, and a `model`: the SWE-2 id that `devin models list` prints after
login. The id is free: it need not start with `devin-`, and the usage page attributes it to the Devin source through its
config type (`ids_by_config`). The type takes one more optional key, `data_home`, an absolute directory.

`data_home` selects the login. When set, the CLI runs with `XDG_DATA_HOME=<data_home>`, and every credentials read for
the option (the quota panel and the account provider) reads `<data_home>/devin/credentials.toml`. The CLI's session
store moves with it, to `<data_home>/devin/cli/sessions.db`. Unset, the option uses the host user's default login at
`~/.local/share/devin/credentials.toml`, byte for byte as before. An option whose `data_home` is not absolute fails its
load. Options on different logins coexist in one config, each running under its own login, and options that name one
`data_home` share its login. Two `data_home` values that end in one directory name fail the load, as does a `data_home`
named `main` beside an option on the host login: each login's label names its quota account, so the labels must differ.

## One turn

The turn runs `devin --config=<per-launch config> acp --process-model=in-process --model=… [extra flags]` with its
stdin a named pipe the run keeps open. With `data_home` set, the process also gets `XDG_DATA_HOME=<data_home>`.

1. `command` writes the per-launch config (the user's Devin config plus the scan guard, the kill guard and the
   foreground cap's hooks) beside the run's log directory; an ACP turn writes no prompt file.
2. `write_stdin_prompt` runs the ACP handshake on the pipe: `initialize`, then `session/new` — or `session/load` of
   the held session id on a resume — then `session/set_config_option` with `configId: "mode"`, `value: "bypass"`.
   The live `session/load` answer names no session id (it carries `modes` and `configOptions` only), so the held id
   stands for the session; the handshake takes the answer's `sessionId` when one is present. The history a
   `session/load` replays is not this turn's output. The initial prompt then goes as the first
   `session/prompt`, framed with the instructions like every stdin prompt.
3. The output streams to the raw log as JSON-RPC. `acp.rs`'s dialect reads the Devin `session/update` kinds the
   standard codec does not: `tool_call`/`tool_call_update` become flat `tool_use`/`tool_result` events (the tool
   name from `_meta."cognition.ai/inferenceToolName"`, the output cached from `in_progress` updates because the
   `completed` update carries none), and each `usage_update` counts once — Devin reports every inference twice,
   bare and with `_meta."cognition.ai/subagent_context"`, with identical counts. The prompt response's own `usage`
   covers only the final inference, so it does not count. A gated Run's lifecycle names its Run id, and each
   mid-turn message is another `session/prompt` on the same pipe.

A `session/prompt` rejected with `"cognition.ai/errorKind": "empty_response"` and `"cognition.ai/retryable": true`
(the model ended its turn without a response; the JSON-RPC code is not read) is continued once per turn: a system
line reports it, and one `session/prompt` with the text `continue` goes out on the same session and pipe. It is
logged in the input log like every write and records no `input_delivered` of its own. A second such rejection, or a
continuation that fails, fails as below.

Two rate limits are waited out on the same session and process. Both refusals carry
`"cognition.ai/errorKind": "unavailable"` and `"cognition.ai/retryable": true`, and their message names the limit:

- `Reached request rate limit`: the run waits a random time of 1 to 5 minutes (`MAX_WAIT`).
- `Reached free model rate limit` with a stated reset within `MAX_WAIT`: the run waits until that reset plus up to
  1 minute. The wait's log line carries the reset as `cools_until`, and the member cools until then, so new runs leave
  it alone. A longer reset is not waited out.

After the wait, `continue` goes out on the same session. At most `MAX_AUTOMATIC_RETRIES` (3) waits follow one another,
both limits together; an accepted prompt or an answered inference starts the count again. The next such refusal ends
the turn: a run whose pool has another member fails over, and any other run fails with the agent's error. No caller
reruns the input for these refusals, on every run kind. This applies to the ACP turn only.

At the start of each wait the run's log gets one line with the limit and the UTC time it goes on. A message offered
during the wait is held and written after the `continue`. A stop ends the process and with it the wait. The wait's end
derives from the session id, the request id and the time of the refusal, so a restarted server reads the same end from
the raw log; the input log already records a written `continue`, so it goes out once. A waiting turn writes no output,
for at most 6 minutes, far inside the 60-minute silence limit.

A nonzero exit or any other refused `session/prompt` fails the turn with the agent's error. When the error text carries
`"cognition.ai/retryable": true` and states `reset in N seconds`, `retry_after` returns the duration and its
calculated absolute time. The form `reset in H hours M minutes (at [<date>] HH:MM UTC)` preserves the stated
absolute time for the manager or worker's cooling record even when the reset is beyond `backend_retry`'s
automatic-wait limit. A clock with no date names its next occurrence.

Within the wait limit, such a refusal of any other limit is retried: a manager turn waits out the reset and retries on
the same member, and so does a worker run whose pool has no other member (a run pinned to one backend, for example), up
to 3 times. A worker run whose pool has another member does not retry: it cools this member until the reset and fails
over at the first refusal, because each relaunch sends more requests to the limit that refused it. The wait limit does
not change the cooling time.

### The print-mode capture

A run directory holding `final_stdout.context.json` belongs to a pre-ACP process. The rebuilt backend keeps the
print argv (`--prompt-file`, `--permission-mode=dangerous`, `--respect-workspace-trust false`, `--resume`,
`--export`, `--print`), the `FinalStdout` transport and the export reader for its whole life, so an in-flight run
of the old driver still finishes: on exit 0 it reads stdout as the final answer and the export as the events —
`session_attached` from `session_id`, the steps after the last `user` step or compaction summary, whichever comes
later, which are the ones this turn added (text, tool calls and tool results), and the usage summed over those
steps' `metrics`, with a null cost. `input_tokens` is the prompt sum, the cached part included, and
`cache_read_input_tokens` is the cached count, as the codex translator reports OpenAI-style counts; the ledger
splits `input_tokens` using `cache_read_input_tokens`, so each input token is counted once. The export also holds
the earlier turns, whose steps become no events and add no usage.

When a conversation grows long, Devin compacts it: a system step tagged `extra.telemetry` `source: "compaction"`,
`operation: "summary"` replaces the earlier steps, the current turn's `user` step included. The turn then starts
after that summary. The export drops the compacted steps and their `metrics`, so that turn's usage leaves out the
tokens spent before the compaction.

A nonzero exit fails the turn with Devin's stderr. A missing export, one without `session_id`, one with neither a
`user` step nor a compaction summary, or one whose current-turn agent step has no `metrics` fails the turn and
names the export path.

## Subscription quota

The usage panel reads Devin's plan status from `GetUserStatus`, once per login. Each login (one per distinct
`data_home`, labelled by that directory's final name, or `main` for the host default) appears as one account, and its
card shows the plan name that the status reports. A login with no credentials file is logged out: its account reports
that error, and the other logins' accounts read as before. A usage row's account is its option's id, and each option
runs under one login, so each login's usage is the rows of its own options. A personal plan reports daily and weekly
percent windows. A Teams plan (`billingStrategy: BILLING_STRATEGY_QUOTA`) omits
the percent fields and reports `overageBalanceMicros`, a string of micro-dollars: the panel shows that balance in
dollars, and shows the quota windows only when the percent fields are present. The poll never logs or renders the API
key. The quota poll also reads the CLI's model catalog; its `Free` marker excludes those models from a plan member
reading without keeping a model-name list in this crate. Member selection reads only the state those panel reads last
stored. Until a status read names its model, a subscription option also checks its own option bucket, and a rate limit
recorded in that window holds the login's plan pool and the option's own bucket, so the read that names the model free
cannot lift it; once named, a free model's refusal holds its own bucket alone. The panel carries the plan's windows
only; a member's cooling lives in the shared backend-availability record that the pool reads for selection.

proto3 omits a zero value, so an exhausted personal plan may omit its percent fields as well; `plan_windows` reads an
omitted percent as used up. If such a plan also reports an overage balance, the panel shows the balance and no windows,
because the status shape does not tell the two cases apart. No exhausted personal account was observed while writing
this.

## Where the field names live

`export.rs` is the one file that names the export's fields. Their names come from the CLI binary's strings
(`ATIF-v1.x`), not from a Devin document, so a live export that differs is corrected there.

## Boundary

A devin launch runs in its session cgroup, as every spawned agent does. It does not run under the Landlock boundary
that improve rounds apply to `claude`, which limits writes and signals. That boundary wraps the round's agent process
through the improve launcher (`dev/improve/remote-launch.sh`), which a task reaches through its `improve_host` key, and
a devin option has no such key.
