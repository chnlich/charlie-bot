# CharlieBot

CharlieBot is a highly autonomous agent team that runs on your own machine. Give it a goal for
your repository. A lead splits the work among agents that can code in parallel, sends each
implementation through independent review and reports back. You can follow the whole job in
one conversation and step in when a decision needs you.

![The lead reports progress while one worker runs a test and the other is in review](docs/assets/readme/team-desktop.png)

*The team at work in the web app. All [screenshots](dev/readme-screenshots/capture.sh) use fictional data.*

## What a goal looks like

> The export page times out on large projects. Fix it.

The lead reproduces the timeout with 50,000 tasks. The team sets a target of 30 seconds
with exactly the same CSV output. One worker traces the database queries while another
writes a regression test. Each has its own Git worktree.

![Plan comparing a longer timeout with fetching labels in batches](docs/assets/readme/plan-desktop.png)

*The plan explains why a longer timeout would leave the database doing all the same work.*

The first worker fetches labels for 500 tasks at a time. That cuts 50,000 queries to 100.
The export takes four seconds. A separate review run checks row order and tasks without labels
while the test worker checks the query count, so a fast test machine can still catch a regression.

![Status showing the export time, checks still to run and a deployment decision](docs/assets/readme/status-desktop.png)

*Deploy after both checks pass or wait for the weekly release? Status puts that question beside the results.*

For the default implementation task, the reviewer is a separate run that checks the change against
the goal and repairs blocking defects. If `backends.calls.review` names a pool, CharlieBot prefers a
reviewer from another model family.
The team can land the change directly or publish a reviewed branch for you to merge.
[Repository settings and the task](docs/project.md#43-git-isolation-and-landing)
determine which. The lead reports what changed and explains the choices it made for you.

## What makes it different

- **It asks before consequential steps.** If a goal takes more than about eight hours of agent
  work or affects other people, the lead normally asks you or the parent lead to confirm
  what it plans to deliver. It handles reversible choices itself. Unless you’ve already given
  permission, it asks before deleting the only copy of data, spending over budget,
  expanding its permissions, merging into a shared main branch or sending people a message
  in your name. Replies you asked for can go out directly, labeled `[AI auto reply]`.
  It also waits for things only you can do, like confirming a login. See the
  [approval rules](docs/project.md#5-approvals-and-where-the-user-steps-in).
- **Your decisions carry over.** A daily task records choices along with the situation and
  your reasons when known. Later agents follow matching decisions and say which ones they used.
  For example, a preference for weekly releases helps the lead recommend a date.
  It still needs permission to deploy.
- **Memory stays small.** Agents propose durable facts in a staging area. A daily review
  selects what belongs in [memory](docs/project.md#8-memory-and-knowledge), a local Git
  repository with one file per entry.
- **Different agents can work together.** Route work and review to different tools, including
  Claude Code, Codex, Gemini CLI, OpenCode and Devin. A pool can switch agents when quota runs out.
- **Work can start while you’re away.** A schedule can wake a lead to check stalled projects
  or start a new task.

## Quick start

Use Ubuntu 24.04 with a systemd user session, sudo, internet access and at least 16 GiB free.
Allow about 5 GiB for installation. On both the profile and worktree disks, workers need
10 GiB free (`server.min_free_disk_gib`) plus 0.5 GiB per simultaneous start.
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
The starter configuration uses Claude Code for new sessions. To use another backend, edit
`backends` in `~/.charliebot/config.yaml`. If you replace the starter options, point `new_session`,
`cold_read`, `probe` and `judge` under `backends.calls` at your own option or pool IDs.

For updates, see [Running CharlieBot](docs/operations.md#update-a-running-server).

## What you can do with it

<img src="docs/assets/readme/chat-mobile.png" width="320" alt="The export conversation on a phone">

*On your phone, For you shows the lead’s updates and the release question.*

| Task | Where to start |
| --- | --- |
| Follow the work | Switch to Everything for the detailed conversation or Status for what remains. |
| Review a change | Compare plan versions, comment on a passage and inspect code diffs. |
| Ask from chat | Mention the bot in Slack, Discord or Feishu to get a reply in the thread. |
| Automate a routine | Schedule a prompt, a built-in job or a sequence of worker steps. |
| Improve in rounds | Use `charliebot improve start` to repeat changes and checks. |
| Connect tools | Work with GitHub, Linear, Google, web search, voice input and a shared Chrome window. |

A cron task that names the `job_notices` handler passes a training job's failure or idle alert from a Slack
channel to the session that submitted the job, found in the run logs of the last 48 hours. Its `handler_args` are
`channel` (channel id), `bot` (the alert bot's user or bot id), `account` (the login that a post without a mention
names) and `person` (that account's Slack user id). The bot of `slack.bot_token` must be in the channel. A post
without a mention whose job no session can take gets one thread reply that mentions `person`.

## Documentation

- [How it works](docs/project.md) covers roles, review, memory, agent configuration and repository layout.
- [Running CharlieBot](docs/operations.md) covers updates, schedules, storage, integrations and commands.
- [Chat platforms](docs/chat-platforms.md) explains how to connect Slack, Discord and Feishu.
- [Developer guide](rust/README.md) covers the Rust workspace, tests and checks.

## License

[MIT](LICENSE)
