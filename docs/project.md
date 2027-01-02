# CharlieBot Project Specification

CharlieBot is a highly autonomous agent team that runs on your own machine. You give it a goal. Leads plan and split the work, workers carry it out in parallel, and independent reviewers check the work and repair blocking defects on code changes made through the default task type. The team lands the result and reports back. Scheduled tasks also find work on their own. You step in at three points: confirm how the team read your goal, handle the few steps that are hard to undo or that only you can do, and look at the result. The team does everything else on its own. For each choice it makes for you, it names the choice and what it rests on.

This file describes how the parts fit together. Repository paths start at the root unless a section gives a shorter base path.

## 1. Objectives

- The user gives a goal. The team turns it into work: leads plan and split it, workers implement it in isolated git worktrees, reviewers check and land default implementation tasks, and the team reports back.
- Leads nest. A lead delegates to workers and to other leads, and a scheduled task can start a lead without a message from the user.
- The user takes part at three points (section 5): confirming the reading of a goal, approving the few high-consequence steps, and reviewing the result.
- A profile runs on one host. Several profiles can run side by side, each with its own port (section 3.1).

## 2. Technical Stack

The Rust server uses axum and Tokio. Its entry point is `rust/crates/app/server/src/main.rs`, and the CLI starts in `rust/crates/app/cli/src/main.rs`. The server hosts the JavaScript frontend (`rust/crates/infra/compat/src/static_files.rs`). `dev/build-css.sh` builds the Tailwind stylesheet.

Backend drivers connect the team to agent tools (section 9). [Chat platforms](chat-platforms.md) explains how Slack, Discord and Feishu threads reach sessions.

## 3. Home Directory and Repository Layout

### 3.1 Profile Home

`$CHARLIEBOT_HOME` holds one profile's config, credentials, memory and sessions. Unset, it is `~/.charliebot`. A set value must be an absolute path or start with `~`; a relative path is rejected. See `rust/crates/infra/core/src/home.rs` for path rules and `rust/crates/infra/core/src/home_init.rs` for initialization. Give each profile a distinct `server.port`.

Under the profile, `sessions/<session_id>/data/` holds the conversation and its subdirectory `runs/<run_id>/` holds evidence for one run. Use `charliebot session conclusion` to read a saved result even after log removal. See `rust/crates/runtime/store/src/layout.rs` and `rust/crates/runtime/store/src/run_conclusion.rs`.

`state.sqlite3` at the profile root holds one row per session and per run — each record's file bytes plus the facts its chat log states — and one row per input, request and lifecycle fact of the chat log. A startup import fills them and a live writer keeps them current; the session files stay the source for a record, so a file that changed since its mark wins over its row. The server sets a damaged database aside under a UTC-stamped name and rebuilds it from the files, reporting once to the operator; damage found while it runs stops writes to the database until the next start. See `rust/crates/runtime/state-db/src/lib.rs`, `rust/crates/runtime/store/src/state_sync.rs` and `state_live.rs`.

Keep the required `run_log_compaction` handler scheduled. It compresses logs to Zstandard once a run has been over for 24 hours (`rust/crates/features/cron/src/run_log_compaction.rs`).

### 3.2 Worktrees

Set `paths.workspace_dirs` to the roots where CharlieBot looks for repositories and `paths.worktree_dir` to the location for isolated task checkouts (default `~/worktrees`). See `rust/crates/infra/core/src/config.rs`.

A task can keep its checkout across work and review. Automatic cleanup targets completed tasks, leaving blocked or failed work available for investigation. Set `keep_worktree` to retain a checkout after delivery (`rust/crates/runtime/tasks/src/execution.rs`).

### 3.3 Repository Layout

| Path | What you’ll find |
| --- | --- |
| `README.md`, `LICENSE`, `AGENTS.md` | Introduction and installation, MIT license and contributor rules |
| `docs/` | Project specification, [operations guide](operations.md), design documents and images |
| `rust/` | [Server and CLI workspace](../rust/README.md) |
| `web/` | Templates, static assets, feature and backend packages, and browser tests |
| `prompts/`, `skills/` | Agent instructions, page templates and shared skills |
| `hooks/turn_end.json` | Checks at the end of a turn |
| `configs/`, `scripts/` | Example configuration, default schedules, setup, skill sync and release scripts |
| `dev/`, `.github/workflows/` | Maintenance tools, remote runner, improvement prompts and CI workflows |

## 4. Roles and the Task Tree

### 4.1 Roles

A **lead** owns a goal and delegates parts to workers or other leads (`prompts/master.md`, `prompts/task_manager.md`). A **worker** carries out one task and commits repository changes on its task branch (`prompts/worker.md`).

Only the default task type, `implement`, gets an independent **reviewer** after successful work. The reviewer checks the change, commits repairs for blocking defects or conflict resolutions, reports other findings and handles delivery. See `rust/crates/runtime/tasks/src/spawner_prompt.rs` and `rust/crates/runtime/tasks/src/review_text.rs`.

A lead can start an improvement loop with `charliebot improve start` to repeat changes and verification (`rust/crates/features/improve/src/api.rs`). Scheduled work can use a prompt file, a handler or ordered worker `steps` (`rust/crates/features/cron/src/config.rs`). To send a prompt directly to a lead, set `mode: master` and `prompt_file` in the host schedule. Optional examples include `prompts/cron/proactive_agent/prompt.md` and `dev/cron/tenx_project/prompt.md`.

### 4.2 Sessions and Task Tree

A session holds the conversation for one node in the tree. A user or schedule can start a root session. Delegation adds a child, and a child's report goes back to its parent. Use `charliebot session tree` to see the relationships.

This example shows implementation tasks in a repository that allows direct landing.

```mermaid
flowchart TB
  you(["You"])
  cron(["Scheduled task"])

  subgraph team ["Agent team"]
    lead["Lead session"] -- "delegates" --> nested["Nested lead"]
    nested -- "delegates" --> w1["Worker in its own git worktree"]
    nested -- "delegates" --> w2["Worker in its own git worktree"]
    cron -- "starts work" --> lead2["Lead session"]
    lead2 -- "delegates" --> w3["Worker in its own git worktree"]
    w1 -- "result" --> rev["Review and land"]
    w2 -- "result" --> rev
    w3 -- "result" --> rev2["Review and land"]
    rev -- "charliebot land" --> base[("Base branch")]
    rev2 -- "charliebot land" --> base
  end

  you -- "Give a goal" --> lead
  lead -. "Ask for decisions or help" .-> you
  base -- "Review the result" --> you
  lead -. "Report choices and reasons" .-> you
```

A run is one execution within that history. Work and review share a task, so a reader can trace a result back to the original request. `rust/crates/infra/core/src/run_kind.rs` defines the run kinds, including the conditions check that evaluates a finished `script-run` against its listed tests.

A project groups a session with a project brief and its descendants (`skills/project/SKILL.md`). The default `project-wake` schedule alerts leads to work stalled for a day at 09:00 in the instance time zone, which defaults to the host zone (`configs/cron.default.yaml`, `rust/crates/features/web_reply/src/project_wake.rs`).

### 4.3 Git Isolation and Landing

A task branch lets workers change the same repository in parallel without moving the base under each other. The files below are relative to `rust/crates/runtime/tasks/src/` unless otherwise indicated.

**Choose the destination.** Dispatch rejects bases retired by `github.retired_branches` and names the replacement (`retired_branches.rs`). If a base check fails to read the repository or takes over 20 seconds, launch still checks the base (`base_branch_check.rs`).

Use `- branch` under `## Delivery` in the task spec to publish the approved branch and leave the base untouched. Setting `github.direct_land_repos` makes that delivery mode automatic outside the listed repositories (`direct_landing.rs`, `branch_delivery.rs`).

**Keep work separate from landing.** An implementation worker can push its own task branch to origin when the spec requires it. A work run's force push needs a grant and a lease, and a grant cannot override the direct landing restriction on the default branch. The push rules for other task types, including queue pushes for quick edits, live in `push_guard.rs`. A work run cannot land its own implementation (`landing_caller.rs`).

**Check what gets published.** Every agent run's pushes to github.com and the texts of writes the agent's `gh` wrapper classifies pass the guard before publication, unless the repository is private or internal. A repository work run receives the guard's hooks through Git configuration entries that outrank the repository's own; every other run receives them at system level, the lowest precedence, so a `core.hooksPath` of the repository's or the user's own replaces the check outside repository work. `git push --no-verify` skips the check in any run, and so does a `gh` command that the wrapper does not classify as a text write, such as `gh gist` create or edit. A text-carrying write that reaches the wrapper without the environment's App token command on a host whose configuration names `github.app_token_command` is refused rather than sent as the host login. A visibility that cannot be read counts as public. The exact value of a credential that the scanner can read for that process refuses the write. A match with the private-name patterns in `$CHARLIEBOT_HOME/skills_leak_patterns.local.txt` only warns, and without that file only credentials are checked. A push from a repository whose own `pre-push` hook is a copy of `dev/git-hooks/pre-push`, as in charlie-bot, is checked by that hook instead: it requires the pattern file and refuses private names too. See `outbound.rs`, `outbound_hooks_env.rs` and `rust/crates/runtime/agents/gh_wrapper/gh`.

**Keep `gh` on the wrapper inside each command.** The agent environment puts the `gh` wrapper and the other guard directories first on PATH, and the spawn refuses a `gh` that resolves elsewhere. A backend's shell tool can still hand each command a different environment — a Devin command's shell carries `~/.local/bin` ahead of the guard directories whatever the shell files say; what puts it there is not proven — so the backends whose shell commands go through `charliebot foreground-call` get the PATH repaired per command: `devin`, `cc-claude`, `cc-anthropic-compatible`, `cc-openai-compatible` and `codex` always, `antigravity` when the launch sets `CHARLIEBOT_SESSION_CGROUP` — its hook is global, so it rewrites a call only in a CharlieBot launch. The wrapper directory's `bash-env` file repeats the repair inside each non-interactive login bash the command starts. `charlie-code`, `gemini` and `opencode` send no shell command through `foreground-call`; there the spawn check and the wrapper's refusal of a text write without the token command are the protection. Inside an agent run a command environment that lost `CHARLIEBOT_GH_WRAPPER` is refused before its shell starts, naming the backend; outside a run the call keeps its PATH. Bash reads `BASH_ENV` only in a non-interactive shell, so `bash -ic` and `bash -ilc` inside a command are not repaired — an open gap that nothing on the host closes. See `rust/crates/runtime/agents/src/gh_wrapper.rs`, `rust/crates/runtime/agents/src/foreground/call.rs` and `rust/crates/runtime/agents/gh_wrapper/bash-env`.

**Review the change.** A clean rebase preserves approval. Other changes to the reviewed head normally require another independent review. After two fix rounds, the head the last reviewer leaves can land even if its latest change has had no further review. A resolved rebase conflict always gets a review and uses a separate allowance of two conflict rounds. A third conflict stops landing. See `land/record.rs`, `land/review_rebase.rs` and `land/rebase_conflict.rs`.

**Check the head before queueing.** The CI gate applies when the base is the default branch, that branch declares a pull request workflow and the proposed head contains the repository's `dev/required-checks.txt` (`land/applicability.rs`). Without the list, `charliebot land` records a successful base update as `landed-no-ci`, and `charliebot land queue pr-merge` merges without waiting for checks.

Unmarked checks are required. A `release-only` job that also runs on pull requests and depends only on required jobs can count as a follow-up check, where a conditional skip passes. A failure shared with the head’s base or the newest main commit with concluded runs can pass. The comparison looks back up to ten main commits (`land/main_verdict.rs`). An externally cancelled job can get one automatic rerun. Missing results can stop delivery even when no test failed. See `land/head_gate.rs` for verdicts, cancellation retries and timeouts.

**Update the base.** The reviewer uses `charliebot land`. The queue serializes base updates so the change can be rebased onto the latest base before publication. A conflict leaves the base untouched (`land.rs`). Release checks on main are separate (section 14).

## 5. Approvals and Where the User Steps In

**Confirm the goal.** The understanding page explains how the lead interpreted the request. It waits for its named approver, the user or a parent lead, when the estimate exceeds about eight worker hours or the result reaches other people. A required tracking issue decision can hold even smaller tasks. Otherwise the lead proceeds and reports which interpretation it chose wherever readings differed (`skills/plan-approval/SKILL.md`).

**Approve consequential steps.** The user decides on deletion of unbacked-up data, irreversible transmissions, actions affecting others, spending beyond budget, displacing queued cluster work, widening agent authority and any step reserved by an active rule. Merging into a shared main branch needs approval unless the pull request meets a direct-merge condition recorded in memory. The team handles other steps it can undo alone (`prompts/master.md`, Action Boundaries).

**Hand over a goal.** An explicit end-to-end handover covers the goal's interpretation and high-consequence steps throughout its subtree until delivery or withdrawal. A request for an end-to-end test alone leaves approvals in place. The rules for messages in the user's name still apply (`prompts/master.md`, E2E Handover).

**Send on the user's behalf.** Slack messages and GitHub comments in the user's name normally wait for a click on a draft card. Eligible `[AI auto reply]` messages can go out directly. A review verdict can also go out on the user's own explicit request. A new GitHub pull request opens without a draft-card click. See External System Writes in `prompts/master.md` for the conditions.

**Waiting on you** in Status identifies approvals (`takeoff`), actions or facts only the user can supply (`user_action`), finished work to judge (`review`) and material to read (`read`). See Status Block in `prompts/master.md`.

## 6. Delegation, Review and Reports

The lead gives the worker a goal, boundaries and acceptance criteria in a task spec. For repository work, `charliebot delegate --repo <path> --base-branch <branch> --task-spec-file <file>` creates the child (`rust/crates/app/cli/src/commands/delegate.rs`). See `charliebot delegate --help` for task types.

For an implementation, the reviewer prefers an available backend the work session has not used, and a failed reviewer is excluded from retries for that work run (`rust/crates/runtime/tasks/src/review.rs`). Two preferences narrow that choice first. A first review whose target holds a pool takes an available member of another model family paid by subscription and in the healthy tier, then of another model of the author's family on the same terms (logins and effort levels of a model are one model), then of another model family on any billing. A later review takes an available member on a model neither the author nor an earlier review used, paid by subscription and in the healthy tier. With no such member the usual preference decides. Section 4.3 covers delivery.

The parent receives the child's report and decides what remains (`rust/crates/runtime/tasks/src/dispatch.rs`). The team's report names each choice it made for the user and its basis, including applicable earlier answers or choice precedents (`prompts/master.md`, Action Boundaries).

## 7. Plans

The understanding page settles what to build. The plan describes how to build it. Each lead approves its own plan after verification (`skills/plan-approval/SKILL.md`). Delegation and improvement require an open manager session with open ancestors (`rust/crates/runtime/store/src/task_tree.rs`).

Use `prompts/plan_template.html` for the plan. The `charliebot plan` commands `present`, `amend`, `approve` and `close` manage its versions and outcome (`rust/crates/features/artifacts/src/plan_verbs.rs`). The Plans panel shows changes between versions and comments on individual blocks (`web/features/artifacts/static/plan-panel.js`).

## 8. Memory and Knowledge

### 8.1 Memory Store

The local Git repository at `$CHARLIEBOT_HOME/memory/` holds durable facts. Use `charliebot memory query` for lookup and `charliebot memory add` to propose a fact in `staging/`. The default daily curator reviews proposals for `entries/<topic>/<slug>.md`. A session can also commit a user-approved change. See `rust/crates/features/memory/src/memory.rs` and `skills/llm-context-guideline/SKILL.md`.

### 8.2 Taste Index

Use `charliebot taste query --domain <domain>` to read the user's choices in comparable situations (`rust/crates/features/taste/src/cli/mod.rs`).

### 8.3 Context

`scripts/sync-skills.sh` makes both shared and host-specific skills available to agents.

The task spec identifies the sources a worker needs. Compaction makes room for further turns in long conversations. The Claude Code driver's `context_window` sets the automatic compaction window (minimum 100000). It is optional for `cc-claude` and required for `cc-anthropic-compatible`. See `rust/crates/backends/all/src/drivers/claude_code/README.md` for defaults and section 9.2 for routing.

## 9. Backends, Pools and Call Classes

### 9.1 Backends

Choose a CLI such as Claude Code, Codex, Gemini CLI, OpenCode, Charlie Code, Antigravity CLI or Devin, or configure an Anthropic-compatible or OpenAI-compatible endpoint.

A backend option describes how to run an agent. Its `type` selects a driver under `rust/crates/backends/all/src/drivers/`. Start with `configs/config.example.yaml`. The server needs at least one entry in `backends.options` and a target for `backends.calls.new_session` (`rust/crates/infra/core/src/config.rs`).

An option flagged `manager_turns_only: true` serves only a manager session's turns: every other run skips it, whether a pool or a direct call names it — a delegated, review, verify, one-shot or scheduled-step run included. A scheduled prompt that fires into a manager session runs as that manager's turn, so it may use the option (`rust/crates/infra/core/src/config/option.rs`).

### 9.2 Pools and Call Classes

A call class describes the job, such as work or review. Use `backends.calls` to route it to an option, a pool or the caller's own backend (`session`) where supported. The optional `compaction` and `web_search` calls each need a single compatible option and are off when unset. See `rust/crates/infra/core/src/config.rs` for the classes and allowed targets.

Group options in `backends.pools`. Each member option needs `billing: subscription` or `billing: payg`. Healthy subscriptions take priority over near-full ones, with weekly scores ranking logins within a tier. Pay-as-you-go options run in list order ahead of overflow subscriptions. A session can return to an earlier available pay-as-you-go option differing only in `credential`. See `rust/crates/runtime/agents/src/slot_selector.rs` and `rust/crates/runtime/agents/src/model_pool.rs`.

A pool can continue a turn on another member when quota runs out (`rust/crates/runtime/tasks/src/handoff.rs`). Without a stated reset, the default cooldown is two hours for an exhausted gateway budget and 30 minutes for ordinary quota exhaustion (`rust/crates/runtime/agents/src/quota_ledger.rs`). The quota panel retains readings across restarts (`rust/crates/features/usage/src/quota_store.rs`).

Use `charliebot backend resolve --call <class>` to inspect the selection and `charliebot backend run` to try an option in the current directory (`rust/crates/runtime/agents/src/call_resolve.rs`, `rust/crates/runtime/agents/src/backend_run.rs`).

## 10. Worker Instructions

Managed worker instructions live in `harness_instructions.md` beside the run logs, leaving the checkout's own guide files in effect (`rust/crates/runtime/tasks/src/worker.rs`). For role and task rules see `prompts/worker.md`, `rust/crates/runtime/tasks/src/spawner_prompt.rs` and `rust/crates/runtime/tasks/src/review_text.rs`.

## 11. Communication and Streaming

Backend drivers translate native output into events the web client can display across backends. Run logs preserve raw output, stderr and translated events for diagnosis (`rust/crates/runtime/store/src/run_logs.rs`).

The session WebSocket carries live updates. The stored conversation in `data/chat_events.jsonl` lets a reader return to earlier turns. See `rust/crates/runtime/store/src/streaming.rs` for the events sent to the page and `rust/crates/runtime/store/src/layout.rs` for the files.

## 12. User Interface

Use the sidebar to filter, star, fork or archive sessions (`web/static/js/sidebar/`). Within a session, **For you** focuses on replies to the user, **Everything** shows the conversation in detail, and **Status** shows progress and decisions waiting on the user (`web/templates/index.html`).

- **English line** shows, under a message you typed on the web, how a native-speaking engineer might put it. Click the line to see why. It is off until `backends.calls.english` names an option or pool, which then receives the message and recent conversation. Very short messages, Talk speech and messages with nothing to learn from get no line (`rust/crates/features/english/src/lib.rs`).
- **Ask now** answers a question about a passage of a session's HTML artifact page. Select the passage, type the question and press **Ask now**. A read-only Claude Code run, chosen by `backends.calls.cold_read`, looks up the answer. The answer stays with the page, and no message reaches a session (`rust/crates/features/artifacts/src/page_ask.rs`).
- **Usage** shows session context and provider quotas when readings are available.
- **Host authentication** at `/host-auth` lets you handle browser logins and approve sudo requests.
- **Side questions** use a fork of the conversation and can return token usage with the answer (`rust/crates/features/side_question/src/ask.rs`).
- **Terminal** uses tmux. Open **Plans** alongside chat or visit `/diff` to compare files. The trace viewer uses Perfetto (`web/features/trace/templates/perfetto.html`).
- **Voice** sends push-to-talk recordings for transcription through a configured `voice.backends.<id>` (`rust/crates/features/voice/src/config.rs`). Set `voice.talk.trial` for a live Talk session. The server relays one conversation at a time and keeps the key on the server (`rust/crates/features/voice/src/talk/live_relay.rs`). `voice.talk.trial.enable_speaker_gate: true` keeps other voices from that service (`talk/gate.rs`). It compares each utterance on the server with a voice profile made from the dictation recordings (`talk/profile.rs`), and needs a speaker model file under `$CHARLIEBOT_HOME/models/` (source and checksum in `talk/speaker.rs`). With the gate on, `voice.talk.trial.judge` (`model`, `endpoint`, `litellm_tags`, `enable_passenger_words`) has a text model say whether an utterance that follows another voice's is for Talk (`talk/judge.rs`).
- **Files** can be browsed by absolute path through `/absolute_filepath/`. Consider the server user's file permissions when granting access to the interface (`rust/crates/features/files/src/api.rs`).
- **Shared browser** pairs a Chrome extension at `/browser/connect` for commands from `charliebot browser` (`rust/crates/features/browser/src/entry.rs`).
- **Slack auto-reply** shows answered and held messages at `/slack-auto-reply?session=<id>` for review and correction (`rust/crates/features/slack_auto_reply/src/routes.rs`).

## 13. Configuration and Secrets

The profile uses Starlark in `config.star` when present and otherwise `config.yaml`. See `configs/config.example.yaml` for examples and `rust/crates/infra/config-star/proto/config.proto` for Starlark settings. Keep secrets in `credentials.yaml` by section and key, with permissions set to `0600` (`configs/credentials.example.yaml`). The web login and run token signing use `charliebot.access_key` (`rust/crates/infra/core/src/run_token.rs`).

**1Password.** Install `op` on the server's `PATH`. Give a service account read access to a vault made for CharlieBot alone, with no access to any other, and store its raw token in `onepassword.service_account_token`. Use `op://` references for entries the server can resolve. The server keeps resolved values in memory and refreshes them on startup and file changes and retries failed reads every five minutes. Commands obtain resolved values through the profile's `run/credentials.sock` (`rust/crates/infra/core/src/credentials/store.rs`). Restart the server after rotating tokens for connected chat listeners.

- Keep tokens that CharlieBot rewrites raw, including `feishu.user_access_token`, `feishu.refresh_token` and Google refresh tokens written by `exchange-code`.
- Keep `slack.bot_token` raw for server-down alerts. A raw `charliebot.access_key` keeps login available during a vault outage.
- Use raw entries for trial or improve tools that copy credentials to another profile or host. Replace references before rolling back to a version without reference support.

**Masking.** Agent tool output masks stored secrets: values under credential keys ending in `key`, `token`, `secret` or `password`, the run's own `CHARLIEBOT_RUN_TOKEN`, and secrets from the extra files below. Every masked value must be at least 16 characters long, so shorter ones stay readable. It also masks tokens by shape — JWTs, JWEs, Databricks, GitHub, Google `ya29.` and AWS session tokens — which need no stored value (`rust/crates/infra/core/src/secret_mask.rs`). Split or encoded values can escape masking.

List extra sources in `paths.secret_files`. Supported forms include JSON and `KEY=value` with those key endings, netrc passwords, private key body lines and single-line values. Short key lines can remain visible. Check reported paths for unreadable or unsupported files (`rust/crates/infra/core/src/secret_mask/files.rs`).

Use `charliebot secret run --env NAME=SECRET -- PROGRAM` to pass a value without displaying it. Use `section.key` or the mask's `PATH#ENTRY` for `SECRET`, including `PATH#private-key` for a whole key (`rust/crates/app/cli/src/commands/secret.rs`). The scan guard blocks writes that add mask markers to existing files. This protection depends on the tool invoking the guard and does not cover `agy` writes (`rust/crates/app/cli/src/commands/scan_guard/masked_write.rs`).

**Storage maintenance**

- The backup section names the restic repository (`backup.repository`) and either its password file (`backup.password_file`) or, for an empty-password repository, `backup.insecure_no_password: true` (`rust/crates/features/cron/src/backup/config.rs`).
- When setting `disk_sweep.classes`, include `disk_sweep.protected` and `disk_sweep.run_deadline_seconds` (`rust/crates/features/disk_sweep/src/config.rs`).
- The optional `session_files` section moves the work files of sessions closed `days_after_close` days to an encrypted restic copy in `repository`, which must be a repository of its own rather than the backup's ([Operations](operations.md#scheduled-tasks) says which files stay and how to schedule the move); the scheduled `session_files` handler forgets each copy after `days_copy_stays` days, and stops moving when the repository's filesystem reads less than `free_space_floor_gb` free. A session's files leave only when the fetched copy compares equal and nothing changed since they were listed — one unequal or changed file keeps them all local. `charliebot session-files list` shows what the next run would move, and `charliebot session-files restore --session <id>` brings files back while their copy lasts, never writing over a file that differs; a later run moves them again while the session stays closed (`rust/crates/features/cron/src/session_files/`, `rust/crates/app/cli/src/commands/session_files.rs`).

## 14. Development

- **Style.** Follow [AGENTS.md](../AGENTS.md): Google style with 2-space indentation, Rust at 100 columns, and other code at 120 columns.
- **Build and test.** [rust/README.md](../rust/README.md) describes the Rust workspace. `dev/remote-run/README.md` describes the build hosts. The web tests are `node --test` from `web/`.
- **Checks.** See `.github/workflows/ci.yml` for CI jobs and `dev/check-pre-land.sh` for local landing checks. Section 4.3 covers pull requests. For release, `scripts/release.sh` requires the full `dev/required-checks.txt` list on main, including `release-only` jobs.

## 15. Where to Look

| Area | Owner |
|------|-------|
| Server routes and packages | `rust/crates/app/server/src/`, `rust/crates/app/wiring/src/entry.rs`, and [docs/registry.md](registry.md) |
| CLI | `rust/crates/app/cli/src/main.rs` |
| Task tree, runs, delegation, review, landing | `rust/crates/runtime/tasks/src/`, `rust/crates/runtime/store/src/task_tree.rs` |
| Backends, pools and call classes | `rust/crates/backends/all/src/drivers/`, `rust/crates/runtime/agents/src/`, `rust/crates/infra/core/src/config.rs` |
| Plans | `rust/crates/features/artifacts/src/` |
| Memory | `rust/crates/features/memory/src/` |
| Scheduled tasks and backup | `rust/crates/features/cron/src/` |
| Disk sweep | `rust/crates/features/disk_sweep/src/` |
| Drafts | `rust/crates/features/drafts/src/` |
| Voice, shared browser and file server | `rust/crates/features/voice/`, `rust/crates/features/browser/`, `rust/crates/features/files/` |
| Web UI | `web/` |
| Store API | [docs/store-api.md](store-api.md) |
| Networking | [docs/networking.md](networking.md) |
