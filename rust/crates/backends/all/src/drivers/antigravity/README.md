# charliebot-backends: antigravity driver

The `antigravity` backend type: `agy acp`, which runs each turn over the Agent Client Protocol. The turn's output is
translated from the raw log, and each message that arrives mid-turn is a further `session/prompt` on the same session.

## Logins

An `antigravity` option runs on the default `~/.gemini` login unless its `account` names an `accounts.antigravity`
entry. That entry's `config_dir` is the login's gemini dir: the spawn adds `--gemini-dir <dir>` and
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`, so the login's OAuth token stays a file under `<dir>/antigravity-cli/` and the
foreground-cap hook is ensured in `<dir>/config/hooks.json`. The label `main` and the dir `~/.gemini` are reserved for
the default login, which takes no flag and no env. The lifecycle is the shared
`charliebot_backends::shared::gated_run_lifecycle`.

## Subscription quota

The usage source runs `agy usage --json` during a quota poll, once per login that a subscription option names, and maps
each configured subscription model of that login to exactly one group. `agy usage` takes no `--gemini-dir`, so an extra
login's poll runs under a per-poll scratch HOME whose `.gemini` symlinks to its gemini dir — the real HOME is never
touched and no token is copied. An extra login without its token file fails the poll before the spawn. The panel
combines those groups' five-hour and weekly windows per login. A model that matches no group or more than one group
makes the poll fail with the model named in the account error, and any post-success poll error shows beside the cached
reading as a status row until the next success. Member readings use only the last successful CLI response and the
shared quota rule; member selection does not spawn the CLI.

On restart, the panel shows each login’s saved windows immediately. Before the first selection, CharlieBot matches
models to saved group names and uses the original sample time. A model with no unique match has no reading until a
successful poll replaces the saved readings. The usual reset rules apply throughout.

When `agy` refuses a turn because quota ran out, CharlieBot holds that login's model group until the reset
stated in the refusal. If the refusal gives no reset time, the default hold is 30 minutes.
