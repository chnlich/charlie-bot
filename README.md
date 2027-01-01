# CharlieBot

CharlieBot is a highly autonomous agent team that runs on your own machine. You give it a goal. Leads plan and split the work, workers carry it out in parallel, and independent reviewers check it and repair each blocking defect. The team lands the result and reports back. Scheduled tasks also find work on their own. You step in at three points: confirm how the team read your goal, handle the few steps that are hard to undo or that only you can do, and look at the result. The team does everything else on its own. For each choice it makes for you, it names the choice and what it rests on.

## How it works

Every conversation is a session, and sessions form a tree. A session that plans and delegates is a lead. A lead delegates to workers and to other leads, so the tree nests as deep as the work needs. A worker with a repository runs in its own git worktree, and one that changes code commits to its own branch. When the worker of an `implement` task (the default type) succeeds, an independent reviewer runs on the same task: it checks the diff, commits only to repair a blocking defect or to resolve a rebase conflict, reports every other finding, and runs `charliebot land`. That call waits for the head's checks, rebases the branch onto the base branch, and writes it there. A head that holds a repair or a resolved conflict gets a new independent review first. Fix rounds are limited, and past the limit the head lands as it stands. The other task types get no reviewer (`charliebot delegate --help`). A scheduled task can start the same kind of work without a message from you.

The team asks you to confirm its reading of a goal only when the work is large (about one worker-day) or its result reaches other people. A host rule that requires a tracking issue makes the team ask for that answer whatever the size. A goal you hand over in one message can also carry approval for its high-consequence steps, until it is delivered or you withdraw it. See [Where you step in](#where-you-step-in).

```mermaid
flowchart TB
  you(["You"])
  cron(["Scheduled task"])

  subgraph team ["Agent team: leads nest, and work starts from you or from a schedule"]
    lead["Lead session"] -- "delegates" --> nested["Nested lead"]
    nested -- "delegates" --> w1["Worker in its own git worktree"]
    nested -- "delegates" --> w2["Worker in its own git worktree"]
    cron -- "starts work" --> lead2["Lead session"]
    lead2 -- "delegates" --> w3["Worker in its own git worktree"]
    w1 -- "result" --> rev["Reviewer checks, lands; fixes get limited re-review"]
    w2 -- "result" --> rev
    w3 -- "result" --> rev2["Reviewer checks, lands; fixes get limited re-review"]
    rev -- "charliebot land" --> base[("Base branch")]
    rev2 -- "charliebot land" --> base
  end

  you -- "1 give a goal and confirm the reading" --> lead
  lead -. "2 asks you only for the few steps hard to undo or only you can do" .-> you
  base -- "3 look at the result" --> you
  lead -. "names each choice it makes for you and what it rests on" .-> you
```

The figure shows the three points where you step in, numbered 1, 2 and 3. Everything between them runs on the team's own reading of the goal.

## Where you step in

- **Confirm the reading.** When the work is large or its result reaches other people, the team writes an understanding page that states its reading and the steps it will take. You confirm it, or correct it, before the work builds on it. Below that threshold the team proceeds on its recommended reading and lists each place where you could choose otherwise.
- **Handle the few steps that are hard to undo or that only you can do.** The team does not take these steps without you:
  - deleting data that has no backup, or sending data out in a way that cannot be undone;
  - sending a message in your name to other people, except an `[AI auto reply]` message that the team may send on its own;
  - any other step that affects other people, even with a credential the team holds;
  - spending beyond your budget, or displacing other people's queued cluster work;
  - widening agent authority: a credential, a standing approval, or a rule that sets which steps need approval;
  - merging into a shared main branch, unless memory grants direct merge for that repository;
  - a step only you can take: a browser login, a sudo password on `/host-auth`, an approval in another system, a credential the team does not hold, or information only you hold;
  - any other step that an active rule names for your approval.
- **Hand over one goal end to end.** A real message that hands one goal to the team approves in advance that goal's high-consequence steps. It does not change which messages in your name wait for you to send them. A withdrawal, in any words, ends the handover for the whole goal.
- **Look at the result.** You review what the team delivered. The Status view lists each item that is waiting on you.

Every other reversible step proceeds at once. For each choice the team makes for you, the reply or report names the choice and what it rests on, and ends the account at its outcome.

Approval rules live in [prompts/master.md](prompts/master.md) (Action Boundaries and E2E Handover) and [skills/plan-approval/SKILL.md](skills/plan-approval/SKILL.md).

## Features

### Orchestration

- Leads at any level plan and delegate to workers in isolated git worktrees. `charliebot land` writes each reviewed change to the base branch.
- Pluggable backends: Claude Code, Anthropic-compatible, OpenAI-compatible, Codex, Gemini CLI, OpenCode, Charlie Code, Antigravity CLI, and Devin.
- Backend routing: `backends.calls` maps each class of work to an option or a pool. A pool takes the best of its members by billing and quota, and a member whose quota runs out cools down until it resets.
- `charliebot improve start` runs an autonomous change, run and verify loop on a task. `charliebot improve stop` ends it after the current iteration.
- Plan registry (`charliebot plan`): HTML plan artifacts with versions, anchored comments, and a present, amend, approve and close lifecycle.
- Delayed triggers (`charliebot session trigger`) watch local and remote PIDs and SLURM jobs. One trigger can watch several targets, and `--cmd` starts a detached command whose wake carries its exit code and log path.

### Scheduled work

- Cron tasks run a prompt file, a handler, or an ordered chain of worker steps (`steps`). `POST /api/cron/tasks/{name}/run` fires one now.
- A new instance starts with the default tasks in `configs/cron.default.yaml`: `memory-curator` (daily at 06:27), `usage-ledger` (hourly), `run_log_compaction` (hourly at :20), `taste-extract` (daily at 05:47), `disk-cleanup` (daily at 03:10), `project-wake` (daily at 09:00), and `host-auth-login-check` (daily at 09:00, once `host_auth.browser_logins` names a login). The server and `charliebot setup` write each missing task file into `config.d/cron.d/` and leave existing files as they are, so an instance seeded from an older default keeps its `proactive-agent` file. A default task whose backend ids the host config lacks is skipped with a warning until the config holds them. Default tasks follow `timezone` of the host configuration (`config.star` or `config.yaml`; see "Host configuration" in `skills/charliebot/SKILL.md`), which defaults to the host zone. A task with `timezone: local` always follows the host zone. An instance that an older version seeded still holds `config.d/cron.d/storage-cool.yaml`; delete that file, because the `cool_storage` handler it names no longer exists and each of its fires fails. `disk-cleanup` removes only the `disk_sweep` classes that the host config's `disk_sweep.classes` names; a host configuration with no `disk_sweep` section runs it and it removes only old release logs, so an existing instance needs that section (see `configs/config.example.yaml`) before disk-cleanup deletes session or run files.
- `prompts/cron/proactive_agent/prompt.md` is not a default task. To run it, add a host cron file with a `cron` expression, `mode: master`, and `prompt_file: prompts/cron/proactive_agent/prompt.md`. The prompt finds its work through the instance's `okr` skill, credentials and memory, and reports its goals as an unread source when the instance has no `okr` skill.
- `dev/cron/tenx_project/prompt.md` is not a default task either. To run it, add a host cron file with a `cron` expression, `mode: master`, and `prompt_file: dev/cron/tenx_project/prompt.md`. Each fire starts at most one project, in its own child session under the task.

### Knowledge

- Memory store: labeled entries with topic and audience scoping, queried mid-session with `charliebot memory query`.
- Taste index: your choice precedents, recorded with `charliebot taste`.
- Skills: repo-shared skills in `skills/`, plus host-specific skills.

### Web UI

- Streaming chat over WebSockets. The sessions sidebar has groups and filters, and sessions can be starred, archived and forked.
- Per-session views: For you shows the replies addressed to you, Everything shows the full transcript, and Status shows the session's Goal, Remaining, Now and Waiting on you items.
- A side-question pane beside the chat asks one question about the session's work; the answer shows its text and token use, and nothing is stored.
- Plans panel with a version switcher and block-anchored comments; HTML artifact viewer; GitHub-style diff viewer.
- A file browser at `/absolute_filepath/` serves directory listings and files on the host.
- Perfetto trace viewer and a built-in web terminal backed by tmux.
- Voice input through online transcription (Gemini, Muse or OpenAI Realtime-compatible backends); a Talk tab opens a live voice session when `voice.talk.trial` is configured.
- Usage panels for external provider quotas and per-session context usage.
- Host login panel (`/host-auth`) for browser logins to hosts and for sudo approvals.
- Access-key authentication.

### Chat platforms

- Slack, Discord and Feishu summon entrypoints on a shared thread core. See [docs/chat-platforms.md](docs/chat-platforms.md) and [docs/discord.md](docs/discord.md).
- Slack auto-reply: a `slack_auto_reply` cron task has the bound session answer or hold Slack messages; `/slack-auto-reply?session=<id>` lists them for your review, and `slack.auto_send_places` names where a reply goes out without your click.

### Integrations

- Web search for agents at `POST /api/web-search/mcp`, an MCP endpoint that grounds searches and resolves redirects to their real URLs.
- Draft cards: a message, or a GitHub pull request, comment or review verdict, that the team drafts in your name waits on its card, except that a message or comment marked `[AI auto reply]` may go out without your click ([prompts/master.md](prompts/master.md), External System Writes). The server sends a draft only through the card's approval endpoint. A verdict waits for your click, or goes out on your own words in the chat.
- `charliebot linear` sends one GraphQL request to Linear with the stored credential; `linear read` sends queries only.
- `charliebot google` sends authenticated Google requests for a configured account.
- code-server proxying for browser VS Code.
- A shared browser: `/browser/connect` pairs a Chrome extension with the agent, which then drives sites in your browser through `charliebot browser`.
- An Anthropic Messages-compatible endpoint, `POST /api/anthropic-proxy/openai-compatible/{backend_id}/v1/messages`, that fronts OpenAI-compatible backends.

### Operations

- Scheduled home backup to the restic repository set in `backup.repository`, with a retention pass after each snapshot. The snapshot holds the memory store with its git history and leaves out `.git` below `sessions/` and `state/`. In place of the live usage ledger files it holds a copy taken at one point in time; the copy needs free space of twice the ledger's size on the home's disk, and a run that cannot make it backs up the rest. A scheduled run that saves a snapshot with a part missing fails, says that the snapshot was saved, names what is missing, and messages the host owner as any failed backup does.
- Disk sweep: the `disk_sweep` handler removes the standing classes that `disk_sweep.classes` names; on an installed release it also sweeps old release logs unless the section names `release_logs` or protects them. Each path is checked for process use and sockets before it is deleted, and an idle-aged path is rechecked against its age; `run_files` ages from its session's close, read once per run, and removes the pre-land check's checkout (`pre-land-tree`) of a closed or archived session without waiting for `days`. Each path gets one record in `$CHARLIEBOT_HOME/disk-sweep/`. The `run_files` class deletes only through the session path removal hook, so a configuration that enables it fails until the hook is registered. `closed_transcripts`, `rebuildable` and `publish` delete through the sweep's own removal, with the same process check. `publish` removes the entries of the publish roots idle for `days` (default 60) and never the `index.html` at a root. A Devin CLI directory (`<data home>/devin/cli`) listed in the roots of `transcripts` or `closed_transcripts` has its conversations deleted by `devin rm`, so `devin` must be on the server's `PATH`; the database file keeps its size and reuses the freed pages.
- Run-log compaction: run logs past a set age are stored compressed in place.

## Screenshots

<p align="center">
  <img src="docs/assets/readme/ui-chat-desktop.png" alt="Desktop Everything view with the sessions sidebar" width="880">
</p>
<p align="center"><i>Desktop: a session's Everything view — earlier turns folded to one line each, then messages and a reply with a table, beside the sessions sidebar, under the context meter and the Claude quota bar. All content is fabricated demo data.</i></p>
<p align="center">
  <img src="docs/assets/readme/ui-status-desktop.png" alt="Desktop Status view with Goal, Now and Waiting on you" width="880">
</p>
<p align="center"><i>Desktop: the same session's Status view — the Goal and Now lines, and a Waiting on you item with its context and its Reply, Explain, Rewrite and Open actions.</i></p>
<p align="center">
  <img src="docs/assets/readme/ui-plans-desktop.png" alt="Plans tab showing an approved plan" width="880">
</p>
<p align="center"><i>Desktop: the plans panel — an approved plan's HTML artifact with its version switcher, a resolved trade-off, and buttons such as Verify and Shorten.</i></p>
<p align="center">
  <img src="docs/assets/readme/ui-chat-mobile.png" alt="Everything view on a phone-width screen" width="320">
</p>
<p align="center"><i>Mobile: the same Everything view at phone width, with a long message held behind Show full text.</i></p>

The screenshots are generated from fabricated demo data by [`dev/readme-screenshots/capture.sh`](dev/readme-screenshots/capture.sh).

## Quick start

Use Ubuntu 24.04 with a systemd user session, sudo, internet access and at least 5 GB free.
Run these commands in one Bash terminal. You can reach the login page without an agent account.

Install the build tools and Rust, then build the server and CLI.

```bash
sudo apt-get update
sudo apt-get install -y git curl build-essential tzdata
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.0
. "$HOME/.cargo/env"
git clone https://github.com/chnlich/charlie-bot.git
cd charlie-bot
(cd rust && cargo build --release --locked -p charliebot-server -p charliebot-cli)
```

Install the build as the current release so setup can find it.

```bash
sha=$(git rev-parse HEAD)
releases="$HOME/tools/charliebot-releases"
mkdir -p "$releases/$sha"
cp rust/target/release/charliebot rust/target/release/charliebot-server "$releases/$sha/"
ln -s charliebot-server "$releases/$sha/charliebot-prod"
ln -s "$sha" "$releases/current"
./scripts/setup.sh
```

Without an access key, the server starts with login switched off. Replace `YOUR_ACCESS_KEY`
with a long, random string of letters and digits before you paste this block.

```bash
cat >> "$HOME/.charliebot/credentials.yaml" <<'YAML'
charliebot:
  access_key: "YOUR_ACCESS_KEY"
YAML
./scripts/start-server.sh
```

Leave the server running in that terminal. Open [http://127.0.0.1:18498/](http://127.0.0.1:18498/)
on the same machine and enter your key.

Before you send a task, install Claude Code and sign in with `claude` as the same Linux user.
The starter configuration uses Claude Code for every agent. To use another backend, edit
`backends` in `~/.charliebot/config.yaml`; `backends.calls` names the starter's option ids, so a
user who replaces the options also points `new_session`, `cold_read`, `probe` and `judge` at
their own option or pool ids.

### Update a running server

Keep the server running. You need `gh` signed in to GitHub, a current version of Node.js
and Chrome. Set `backends.calls.probe` to a working backend for the switch checks.

From the repository at the latest commit on `main`, run `scripts/release.sh "$(git rev-parse HEAD)"`.
It prints the `scripts/switch-server.sh` command to run next. The first switch stops for
approval because there’s no previous switch record. See the headers of [release.sh](scripts/release.sh),
[switch-server.sh](scripts/switch-server.sh) and [prior-check.sh](scripts/switch/prior-check.sh)
for the checks and approval process.

## CLI

The Rust `charliebot` binary is the only CLI, and it ships beside `charliebot-server` in the same
release. By workflow:

**Delegation and planning**

- `charliebot delegate` — delegate a task to a worker agent in its own worktree
- `charliebot land` — wait for the reviewed head's checks, then rebase it onto the base branch and write it there; a work run's own call is refused
- `charliebot improve start` / `improve stop` — start, or stop after the current iteration, an autonomous improvement loop on this session
- `charliebot plan` — present, amend, approve, close, diff, and list a session's plans
- `charliebot session` — create sessions, page the task tree, send a message to another session (`send`), archive, retry, cancel, and set a task's approver; `session trigger` schedules a delayed trigger, `session trigger cancel` cancels one, and `session pending-triggers` lists them

**Pages, replies and status**

- `charliebot artifact` — check a page's genre and cold read, or wrap a content fragment into a genre page
- `charliebot files` — probe a file link before you rely on it
- `charliebot publish` — publish an artifact to the URL that readers beyond your devices open
- `charliebot web` — record a web reply, print a session's For-you layer, or set, confirm and show a session's status

**Knowledge**

- `charliebot memory` — query and lint the memory store; `add` stages a capture for curation
- `charliebot taste` — add, query, mark, index and list candidates for the user's choice precedents

**Chat platforms**

- `charliebot slack` — reply to, ack or draft a message in the Slack thread a session was summoned from, and download its files
- `charliebot discord` — reply to or read the Discord thread a session was summoned from, and check the bot setup
- `charliebot feishu` — reply to, read or download from the Feishu thread a session was summoned from, check the app setup, and run the user-token verbs

**Other integrations**

- `charliebot github` — `draft` prepares a pull request, an issue comment or a review verdict (`--review approve|request-changes --commit SHA`) as a draft card that goes out only through the card's approval endpoint (an `[AI auto reply]` comment may go without your click), and `--asked-by EVENT` sends a verdict that you gave in the chat; `listen` has the session follow a pull request
- `charliebot google` — send one authenticated Google request, list the account table, and run the consent steps
- `charliebot linear` — send one GraphQL request to Linear (`request`), or a query that cannot write (`read`)
- `charliebot voice` — transcribe an audio clip through the online transcription backend
- `charliebot browser` — drive a site in the shared Chrome window: open it, read it, click, type, and wait for you
- `charliebot git-read` — read a repository (log, show, blame, diff, grep, ls-tree), writing no file and starting no other program

**Operations**

- `charliebot backend` — resolve the option a call class picks (`resolve`), or run one option once (`run`)
- `charliebot host-auth` — request and list sudo approvals
- `charliebot triage` — scan a window of failed runs and error logs, and print one JSON row per failure signature
- `charliebot disk-sweep list` — print the disk-sweep candidates, the guard that keeps each path, and the action for each; it removes nothing, and it refuses a `run_files` configuration until the session path removal hook is registered
- `charliebot closed-task-roots` — print each local root whose task sessions are all closed; it removes nothing
- `charliebot gc-trash` — inspect and purge the quarantined worktree trash
- `charliebot backup restore` — restore one snapshot of the profile home into an empty directory; repeatable `--path` limits the restore to home-relative files and directories (`--path usage` brings back the usage ledger)

`charliebot --help` also lists hooks and script helpers that this page leaves
out.

## Repository layout

The main entries:

- `.github/` — the CI workflows: the Rust jobs, the frontend suite, the release build and the PR-contract check
- `AGENTS.md` — the repository guide for agents working in this checkout
- `LICENSE` — the MIT license
- `README.md` — this file
- `configs/` — example configuration and the repository's default cron tasks
- `dev/` — repository maintenance: git hooks, leak and style checks, the remote build runner, the browser and live harnesses, and the improve cron prompts
- `docs/` — the project specification, the design documents and supplementary assets
- `hooks/` — `hooks/turn_end.json`, the list of checks that run in process at the end of a turn
- `prompts/` — the agent prompt definitions and page templates
- `rust/` — the server and CLI workspace; see [rust/README.md](rust/README.md)
- `scripts/` — operator scripts: release install and switch, server launcher, setup, skill sync, and the charlie-code preflight
- `skills/` — repo-shared agent skills
- `web/` — the frontend: Jinja2 templates, static assets, the page packages under `web/features` and `web/backends`, and the `node --test` suites under `web/tests`

## Documentation

- [docs/project.md](docs/project.md) — the project specification: how the team, its sessions and its landing work
- [docs/registry.md](docs/registry.md) — how packages register routes, pages and services
- [docs/store-api.md](docs/store-api.md) — the session store's API
- [docs/chat-platforms.md](docs/chat-platforms.md) and [docs/discord.md](docs/discord.md) — the chat platform integrations
- [docs/networking.md](docs/networking.md) — the proxy and TLS setup around the server
- [rust/README.md](rust/README.md) — the developer guide for the Rust workspace

## License

MIT — see [LICENSE](LICENSE).
