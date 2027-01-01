# charliebot-backends: devin driver

The `devin` backend type: the Devin CLI's ACP server on stdio (`devin acp`), with the session in bypass mode so every
tool call runs unattended. A run directory a pre-ACP print-mode process left keeps the old `--print`/`--export` path
so its turn still materializes.

## Option

An option names `type: devin`, an `id`, a `label`, and a `model`: an id that `devin models list` prints after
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

A turn runs the CLI's ACP server with its stdin held open, loads the held session on a resume, sets the session to bypass
mode, and sends each mid-turn message as another `session/prompt` on the same pipe ([devin_cli.rs](devin_cli.rs) builds
the launch and [acp.rs](acp.rs) reads the Devin forms the standard ACP codec does not).

[acp.rs](acp.rs) continues a retryable empty response once per turn on the same session and process. It can also
wait out retryable request limits and near resets of a free model. The log records the limit and wait end, which
survives a restart. The free model cools until reset so new runs leave it alone.
[ACP recovery](../../../../../runtime/agents/src/acp/recovery.rs) limits consecutive waits using the bounds in
[provider_refusal.rs](../../../../../runtime/agents/src/provider_refusal.rs).

When a refusal ends the turn with a retryable reset within those bounds, a manager can wait and resume the same
session. A worker waits only if no other pool member can take the input. Otherwise it fails over immediately to
avoid sending more requests to the same limit ([backend_retry.rs](../../../../../runtime/tasks/src/backend_retry.rs)).
The wait limit does not shorten the cooldown.

### The print-mode capture

A run directory holding `final_stdout.context.json` belongs to a pre-ACP process, and keeps the `--print`/`--export` path
for its whole life, so an in-flight run of the old driver still finishes ([devin_cli.rs](devin_cli.rs),
[export.rs](export.rs)). Its usage counts each input token once. A turn that Devin compacted leaves out the tokens spent
before the compaction, because the export drops the compacted steps. A nonzero exit, or an export that lacks what the
reader needs, fails the turn with a message that says so.

## Subscription quota

The usage panel reads Devin's plan status once per login: one account per distinct `data_home`, labelled by that
directory's final name, or `main` for the host default. A login with no credentials file reports that error and leaves
the other accounts alone. A usage row's account is its option's id. The poll never logs or renders the API key.

The CLI's model catalog marks free models, so the crate keeps no list of model names: a free model is left out of a plan
member reading, and until a status read names the model a rate limit holds both the login's plan pool and the option's
own bucket. Member selection reads only what the panel reads last stored.

A missing quota percentage counts as used up because proto3 can omit a zero value. When a balance is present
and **all** quota percentages are absent, the panel shows just the balance. The response then cannot distinguish
an exhausted personal plan from a balance-billed one. With any percentage present, the panel keeps the daily and
weekly windows alongside the balance ([usage_quota.rs](usage_quota.rs)).

## Where the field names live

`export.rs` is the one file that names the export's fields. Their names come from the CLI binary's strings
(`ATIF-v1.x`), not from a Devin document, so a live export that differs is corrected there.

## Boundary

A devin launch runs in its session cgroup, as every spawned agent does. It does not run under the Landlock boundary
that confines improve rounds, which limits writes and signals: the improve launcher accepts only the member kinds in
`dev/improve/member_kinds.txt`, and `devin` is not one of them.
