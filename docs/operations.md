# Running CharlieBot

Start with the [installation instructions](../README.md#quick-start). The profile directory
is `$CHARLIEBOT_HOME`, normally `~/.charliebot`. See [configuration and secrets](project.md#13-configuration-and-secrets)
for settings and [networking](networking.md) for a proxy and TLS.

## Update a running server

Leave the server running. Have `gh` signed in to GitHub, and Git, curl, `jq`, Node.js,
Chrome or Chromium, tmux, `ss`, `pgrep` and `flock` available. The starter configuration already sets
`backends.calls.probe` for the switch checks. If your configuration lacks it, set it to a working backend.

Run these commands in one Bash terminal in the runtime clone, the checkout the server runs from
(`charlie-bot` after Quick start). Keep it clean, on `main`, and don't pull: `release.sh` needs a
checkout at the new `origin/main`, while a failed switch returns to whatever commit the runtime
clone has checked out, so the release gets its own checkout. `release.sh` waits for CI to pass.

```bash
git fetch origin
sha=$(git rev-parse origin/main)
git worktree add --detach ../charlie-bot-release "$sha"
CHARLIEBOT_REPO_ROOT="$PWD" ../charlie-bot-release/scripts/release.sh "$sha"
git worktree remove ../charlie-bot-release
```

Once the release is installed, switch to it. For the first update after Quick start, skip this
command and follow the list below.

```bash
./scripts/switch-server.sh rust "$sha"
```

The first update after Quick start differs in three ways:

- The release you built by hand has no checksum file, so a failed switch couldn't return to
  it. Before you switch, record the checksums while `current` still points to that release.

  ```bash
  (cd "$HOME/tools/charliebot-releases/current" && sha256sum charliebot charliebot-server > sha256sums.txt)
  ```

- The server runs outside tmux. Open an idle tmux shell pane for the new server, run
  `tmux display-message -p '#{pane_id}'` in it, and give that ID to `--pane` (here `%0`).

  ```bash
  ./scripts/switch-server.sh rust "$sha" --pane %0
  ```

- That switch stops for approval because there's no previous switch record. After approving
  the restart, run it again with the approval flag.

  ```bash
  ./scripts/switch-server.sh rust "$sha" --pane %0 --approve-unaccounted-runs
  ```

See the headers of [release.sh](../scripts/release.sh),
[switch-server.sh](../scripts/switch-server.sh) and [prior-check.sh](../scripts/switch/prior-check.sh)
for the checks and approval process.

## Scheduled tasks

Give each task a file at `config.d/cron.d/<name>.yaml` under the profile. The filename supplies
the task name. Set `cron` and choose one of `prompt_file`, `handler` or `steps`. For example,
after configuring [backup](#backup), schedule it at 02:15 in `config.d/cron.d/backup.yaml`.

```yaml
cron: "15 2 * * *"
handler: backup
enabled: true
```

A handler runs a built-in job. Worker steps run in order and stop on failure. With a prompt
file, set `mode: master` to send the prompt to the bound session. Otherwise the session
receives the task name and decides when to delegate. To request a run now, use
`POST /api/cron/tasks/{name}/run`. See [the scheduler](../rust/crates/features/cron/README.md).

### Default tasks

Setup and server startup add missing files from [the defaults](../configs/cron.default.yaml)
and preserve existing files. Times follow the profile’s `timezone`, which defaults to the
host zone. Set a task’s `timezone: local` to follow the host even if the profile differs.

| Task | When | Purpose |
| --- | --- | --- |
| `usage-ledger` | Hourly at :00 | Update usage records. |
| `run_log_compaction` | Hourly at :20 | Compress older run logs. |
| `disk-cleanup` | 03:10 daily | Remove eligible files. |
| `taste-extract` | 05:47 daily | Record decisions for later agents. |
| `memory-curator` | 06:27 daily | Select and review proposed memory entries. |
| `project-wake` | 09:00 daily | Alert leads to stalled project work. |
| `host-auth-login-check` | 09:00 daily | Check browser logins once `host_auth.browser_logins` lists one. |

If a default needs backend IDs absent from your configuration, startup warns and skips
that file. Add the missing options and restart. See [task seeding](../rust/crates/features/cron/src/seed.rs).

The opt-in `session_files` handler moves the work files of sessions closed a configured number
of days to an encrypted restic copy. Conversations, run records, artifacts, uploads, secrets and
files that an open session names or a page links stay. To use it, set the `session_files` config
section and add a scheduled task with `handler: session_files`; no default task runs it.
[Storage maintenance](project.md#13-configuration-and-secrets) has the settings and the
`session-files` commands.

On upgrades, remove an obsolete `storage-cool.yaml` that calls the retired `cool_storage`
handler. An older `proactive-agent` file can still run. For optional schedules, use
`mode: master` with a `cron` expression and one of these paths as `prompt_file`.

- [`prompts/cron/proactive_agent/prompt.md`](../prompts/cron/proactive_agent/prompt.md) looks for
  work using the host’s skills, credentials and memory. Without the `okr` skill, check the report for goals it could not read.
- [`dev/cron/tenx_project/prompt.md`](../dev/cron/tenx_project/prompt.md) can start one improvement
  project per run in its own session.

## Backup

Install restic and set `backup.repository` and `backup.password_file` for an initialized repository.
Add the schedule above. The [backup handler](../rust/crates/features/cron/src/backup.rs)
runs retention after the snapshot. It includes memory history and excludes `credentials.yaml`, `credentials/`
and Git directories under `sessions/` and `state/`. Keep a separate way to recover credentials.

Leave twice the size of each database (the usage ledger and `state.sqlite3`) free on its filesystem
for a consistent copy. If a copy
fails, the rest of the snapshot can still succeed. The job reports failure, names the omission
and attempts to notify the host owner. When restic cannot read some source files, the snapshot is
saved without them and retention still runs, but the job fails naming the unreadable paths; make
those paths readable and run the job again, since that snapshot lacks them. Check the report
before choosing a snapshot.

To recover the latest snapshot, create an empty directory and use its path as the target.

```bash
charliebot backup restore --snapshot latest --target /path/to/empty-directory
```

Repeat `--path` to select parts of the profile, for example `--path usage` for the usage ledger or
`--path state.backup.sqlite3` for the state database: the snapshot holds each database as its
`*.backup.sqlite3` copy, and the restore renames it into the live file's place (`state.sqlite3`,
`usage/ledger.sqlite3`).

## Disk cleanup

Preview candidates and reasons for keeping files with `charliebot disk-sweep list`.
Check `disk_sweep.classes` and `disk_sweep.protected` before enabling deletion.
Installed releases sweep old release logs even without a section unless you override
`release_logs` or protect the paths. The [starter configuration](../configs/config.example.yaml)
also enables `run_files`. It keeps run files for 30 days after session closure but can remove
the `pre-land-tree` checkout as soon as a session closes or is archived.

Optional classes include `closed_transcripts`, `rebuildable` and `publish`. The `publish` class removes
published entries after 60 idle days by default and preserves each root’s `index.html`.
For Devin transcript roots, keep `devin` on the server’s `PATH`. Removing conversations
frees space for reuse inside the database, so the file can stay the same size.

Check `$CHARLIEBOT_HOME/disk-sweep/` for decisions about individual paths. The sweep checks process and socket use before deletion. If the session removal hook
is unavailable, both the preview and cleanup refuse `run_files`. See [retention settings](../rust/crates/features/disk_sweep/src/config.rs)
and [deletion checks](../rust/crates/features/disk_sweep/src/sweep.rs).

## Log compaction

Keep `run_log_compaction` scheduled. The [handler](../rust/crates/features/cron/src/run_log_compaction.rs)
compresses eligible logs in place with Zstandard 24 hours after a run ends. Use
`charliebot session conclusion` to read a saved result even after log cleanup.

## Connections to outside services

- Follow [chat setup](chat-platforms.md) or the [Discord guide](discord.md) to allow mentions.
  For Slack auto-replies, bind a session to a task with `handler: slack_auto_reply`. Review answered and held
  messages at `/slack-auto-reply?session=<id>`. Check `slack.auto_send_places` before enabling it.
- Review drafts before sending messages or GitHub comments in your name. Read the
  [approval rules](project.md#5-approvals-and-where-the-user-steps-in) for automatic replies,
  pull requests and review verdicts.
- Configure [web search](../rust/crates/features/web_search/README.md) for agents at
  `POST /api/web-search/mcp`. Search results include sources and flag unresolved redirects.
  The [Messages proxy](../rust/crates/backends/all/src/drivers/openai_compatible/anthropic_proxy.rs)
  accepts `POST /api/anthropic-proxy/openai-compatible/{backend_id}/v1/messages` for OpenAI-compatible backends.
- Pair the shared Chrome extension at `/browser/connect`. For browser-based VS Code, see
  `code_server` in the example configuration. [Interface settings](project.md#12-user-interface)
  cover voice input, files and the terminal.

### Training job alerts

A scheduled task with the [`job_notices` handler](../rust/crates/features/chat_threads/src/platforms/slack/job_notices/mod.rs)
reads a Slack channel and wakes the session that submitted a training job's alert — the worker's parent when
the worker has ended — or the fallback session when no session can take it. Set `slack.bot_token`, put that
bot in the channel with permission to read its history, and add `config.d/cron.d/job-notices.yaml` with your
own IDs.

```yaml
cron: "*/5 * * * *"
handler: job_notices
enabled: true
handler_args:
  channel: C0123456789      # channel ID
  bot: U0123456789          # user or bot ID of the alert bot
  account: jdoe             # login that a post without a mention names
  person: U9876543210       # Slack user ID of that account's owner
  fallback: <session id>    # session that takes the alerts no submitter can
```

Only posts by `bot` that mention `person` or name `account` count, in the alert shapes that
[the parser](../rust/crates/features/chat_threads/src/platforms/slack/job_notices/post.rs) reads: failure
summaries, one-job warning lines (idle GPUs, waste with a kill time, low efficiency, and later rules in the
same shape), and stop notices or stop lists that carry a reason. The first run starts at the present and
skips older posts. The submitting session is found by `Run ID: <cluster>-<id>` or
`run <cluster>-<id> is in your queue` in run logs written since 48 hours before the oldest alert in the batch.
A job no run names is then searched in the sessions' launch and trigger records written in the 48 hours up to
the post: a launch's command or a trigger's message names the job by its run id, or by its job-file name when
no record in the window carries the run id. The handler wakes the sole matching session if it can still take
a turn; a job whose only session is an ended worker goes to the worker's parent when the parent can take a
turn. A job with no session, several sessions, or a session that cannot take a turn — an ended worker whose
parent cannot take one included — goes to the fallback session once per post, with the reason
and the candidate sessions when there are several; the jobs a failure post counts but does not list go there
too. The handler posts nothing itself: when the fallback session cannot take a turn the run fails and the
position holds, so the next run retries the post.

## Command overview

The CLI ships beside the server. After a Quick start install, add it to your shell’s search path.

```bash
export PATH="$HOME/tools/charliebot-releases/current:$PATH"
charliebot --help
```

Use `charliebot <command> --help` for options. Some commands need a running session.
For example, `host-auth sudo-request` registers a request for that session at `/host-auth`.

| Use | Commands under `charliebot` |
| --- | --- |
| Assign and deliver | `delegate` creates a task; `delegate --when <CMD>` starts it when the command exits 0. The reviewer uses `land` for [delivery](project.md#43-git-isolation-and-landing). |
| Repeat work | `improve start` begins a loop. `improve stop` ends it after the current iteration. |
| Manage sessions | `session` shows the tree, sends messages, retries or cancels work and archives sessions. |
| Wait for work | `session trigger` watches local or remote processes, Slurm jobs, logins or a pull request’s tests, or launches a command with `--cmd`. Inspect `session pending-triggers` or use `session trigger cancel`. |
| Review pages | `plan` manages versions and approvals. `artifact` checks pages, `files` probes links and `publish` shares artifacts. |
| Read progress | `web` records replies and reads or updates session status. |
| Recall decisions | `taste query` finds earlier choices. `memory query` reads facts and `memory add` stages a proposal. |
| Work in threads | `slack`, `discord` and `feishu` reply in connected threads. |
| Follow pull requests | `github listen` follows a pull request. `github draft` prepares a draft for approval. |
| Query services | `google` sends authenticated requests. `linear request` sends GraphQL and `linear read` limits it to queries. |
| Use local tools | `voice` transcribes audio, `browser` controls paired Chrome and `git-read` inspects a repository. |
| Check routing | `backend resolve` shows the target for a call. `backend run` tries an option. |
| Diagnose failures | `host-auth` manages sudo requests. `triage scan` groups failures by signature. |
| Track token use | `usage capture` records this host’s usage logs and `usage scan` looks for waste. `usage rebuild-runs` splits Claude Code run records into per-call rows and `usage restore-runs` undoes it. `usage backfill-calls` and `usage backfill-1h` fill missing model call counts and 1-hour cache-write splits. |
| Manage storage | `disk-sweep list` and `closed-task-roots` inspect candidates. `gc-trash` manages quarantined worktrees. `backup restore` recovers files. `session-files list` previews the move of long-closed sessions' work files and `session-files restore` brings them back. `state check` audits the state database against the session files; run it to verify they agree. `state copy` writes back the file copies a newer release's database owes, for a return to files. `switch-server.sh` runs it; by hand, run it after stopping the server and before starting the older release. |
