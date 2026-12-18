# charliebot-backends: devin driver

The `devin` backend type: the Devin CLI in print mode, run headless with every tool approved
(`--permission-mode=dangerous`), as the `cc-claude` type runs `claude -p` with skipped permissions.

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

The runner calls `prepare_transport` with the run's log directory. The turn then:

1. writes the framed instructions and the message into `devin_prompt.md` there;
2. runs `devin --prompt-file=… --permission-mode=dangerous --respect-workspace-trust false --model=… [--resume=<id>]
   --export=<log dir>/devin_export.json --print`, with no stdin. The CLI 3000.17 refuses print mode in a directory it
   has not trusted, and worker worktrees and session directories are new, so the driver turns that check off. With
   `data_home` set, the process also gets `XDG_DATA_HOME=<data_home>`;
3. on exit 0, reads stdout as the final answer and the export as the events: `session_attached` from `session_id`,
   the steps after the last `user` step or compaction summary, whichever comes later, which are the ones this turn
   added (text, tool calls and tool results), and the usage summed over those steps' `metrics`, with a null cost.
   `input_tokens` is the prompt sum, the cached part included, and `cache_read_input_tokens` is the cached count, as
   the codex translator reports OpenAI-style counts; the ledger splits `input_tokens` using
   `cache_read_input_tokens`, so each input token is counted once. The export also holds the earlier turns, whose
   steps become no events and add no usage.

When a conversation grows long, Devin compacts it: a system step tagged `extra.telemetry` `source: "compaction"`,
`operation: "summary"` replaces the earlier steps, the current turn's `user` step included. The turn then starts
after that summary. The export drops the compacted steps and their `metrics`, so that turn's usage leaves out the
tokens spent before the compaction.

A nonzero exit fails the turn with Devin's stderr. When that stderr carries `"cognition.ai/retryable": true` and
states `reset in N seconds`, `retry_after` returns the duration and its calculated absolute time. The daily-limit form
`reset in H hours M minutes (at <date> UTC)` preserves the stated absolute time for the manager or worker's cooling
record even when the reset is beyond `backend_retry`'s automatic-wait limit. The wait limit decides whether the run
retries; it does not change the cooling time. A missing export,
one without `session_id`, one with neither a `user` step nor a compaction summary, or one whose current-turn agent
step has no `metrics` fails the turn and names the export path.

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
stored. The panel carries the plan's windows only; a member's cooling lives in the shared backend-availability record
that the pool reads for selection.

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
