# CharlieBot Project Specification

CharlieBot is a highly autonomous agent team that runs on your own machine. You give it a goal. Leads plan and split the work, workers carry it out in parallel, and independent reviewers check it and repair each blocking defect. The team lands the result and reports back. Scheduled tasks also find work on their own. You step in at three points: confirm how the team read your goal, handle the few steps that are hard to undo or that only you can do, and look at the result. The team does everything else on its own. For each choice it makes for you, it names the choice and what it rests on.

This file describes how the parts fit together. Each detail is owned by the file or code named beside it; follow the link for the detail itself.

## 1. Objectives

- The user gives a goal. The team turns it into work: leads plan and split it, workers implement it in isolated git worktrees, reviewers check and land it, and the team reports back.
- Leads nest. A lead delegates to workers and to other leads, and a scheduled task starts a lead without a message from the user.
- The user takes part at three points (section 5): confirming the reading of a goal, approving the few high-consequence steps, and reviewing the result.
- A profile runs on one host. Several profiles can run side by side, each with its own port (section 3.1).

## 2. Technical Stack

- **Server and CLI**: Rust in `rust/crates/`, built on axum and tokio. The server is `charliebot-server` (`rust/crates/app/server/src/main.rs`). The CLI is the `charliebot` binary (`rust/crates/app/cli/src/main.rs`).
- **Agent backends**: one driver per backend type under `rust/crates/backends/all/src/drivers/` (section 9).
- **Frontend**: vanilla JavaScript, served by the server's static mounts (`rust/crates/infra/compat/src/static_files.rs`). Tailwind CSS is built at build time only (`dev/build-css.sh`).
- **Storage**: JSON for state and run data. Starlark (`config.star`) or YAML (`config.yaml`) for configuration, YAML for secrets (`credentials.yaml`). The memory store is a local git repository.
- **Chat platforms**: Slack, Discord and Feishu. See [docs/chat-platforms.md](chat-platforms.md).

## 3. Home Directory and Repository Layout

### 3.1 Profile Home

`$CHARLIEBOT_HOME` holds one profile's config, credentials, memory and sessions. Unset, it is `~/.charliebot`. A set value must be an absolute path or start with `~`; a relative path is rejected. The path is resolved once, in `rust/crates/infra/core/src/home.rs`. The first run seeds a new profile through `rust/crates/infra/core/src/home_init.rs`. Several profiles can run side by side on one host, each with its own `server.port` in its own host configuration (`configs/config.example.yaml`).

```text
$CHARLIEBOT_HOME/
├── config.star            # Host configuration (or config.yaml): server, paths, backends, ...
├── credentials.yaml       # Secrets, as section -> key
├── memory/                # Memory store, a local git repository
│   ├── entries/<topic>/<slug>.md   # Admitted entries, one fact per file
│   └── staging/                    # Candidate entries, not yet admitted
├── disk-sweep/            # Records of the disk sweep's deletions
└── sessions/<session_id>/
    ├── metadata.json
    └── data/
        ├── runs/<run_id>/          # metadata.json, task_spec.md, events.jsonl, agent logs, conclusion.md
        ├── master_runs/            # Legacy manager runs
        └── chat_events.jsonl       # Full session events
```

The session and run layout is defined in `rust/crates/runtime/store/src/layout.rs`. A run directory holds the CLI's raw stream (`agent.raw.ndjson`), its stderr (`agent.stderr.log`), and the translated events (`events.jsonl`). When the run ends it keeps `conclusion.md`, the text `charliebot session conclusion` prints for the run (empty when it has none), so the conclusion stays readable after the events log is deleted. The file names are constants in `rust/crates/runtime/store/src/run_logs.rs` and `rust/crates/runtime/store/src/run_conclusion.rs`. The `run_log_compaction` cron handler replaces the logs with `.zst` files once the run's end is at least 24 hours old.

### 3.2 Worktrees

Each work run of a task with a repository gets a worktree under `paths.worktree_dir` (default `~/worktrees`). The directory name is the task branch name with `/` replaced by `-`. For example, branch `charliebot/task-{ts}-{id}` uses directory `charliebot-task-{ts}-{id}`. The executor removes the worktree once its task delivers. A failed, blocked or unproven task keeps it, and `keep_worktree` pins it.

`paths.workspace_dirs` lists the directories the server scans for git projects. The diff page's repository picker lists the projects it finds.

### 3.3 Repository Layout

The root of this repository holds these main entries. [README.md](../README.md) describes each one.

- `rust/` owns the server and CLI crates.
- `web/` owns the frontend.
- `prompts/` owns the agent prompts and page templates.
- `skills/` owns the repo-shared agent skills.
- `configs/` owns the example configuration and the default cron tasks.
- `hooks/` owns the list of checks that run at the end of a turn.
- `dev/` owns the maintenance tools, checks and harnesses.
- `scripts/` owns the operator scripts.
- `docs/` owns this file and the design documents.

## 4. Roles and the Task Tree

### 4.1 Roles

| Role | What it does | Where it is defined |
|------|--------------|---------------------|
| **Lead** | Plans a goal, splits it, and delegates the parts. Any layer of the tree can be a lead, including a session that a scheduled task starts. | `TaskProfile::Manager` in `rust/crates/runtime/store/src/metadata.rs`; `prompts/master.md`, `prompts/task_manager.md` |
| **Worker** | Implements one task and exits. With a repository, it works in its own git worktree, and a code change is committed to its own branch. It does not rebase, merge or remove its worktree. | `TaskProfile::Worker`; `prompts/worker.md`; `rust/crates/runtime/tasks/src/worker.rs` |
| **Reviewer** | Runs on the same task after a successful work run of an `implement` task. It checks the diff and repairs a blocking defect or resolves a rebase conflict with a commit; every other finding goes into its report. It lands the branch with `charliebot land` only when the head holds no unreviewed change; a head with a repair or a resolved conflict gets a new independent review first while the chain has a fix round left, and the head the last review leaves past the limit lands as usual. A resolved conflict uses a conflict round, not a fix round, and always gets its review. It prefers a selectable backend that the work's session has not used. | A review run (`RunKind::Review` in `rust/crates/infra/core/src/run_kind.rs`); `rust/crates/runtime/tasks/src/review.rs`; `rust/crates/runtime/tasks/src/review_text.rs` |
| **Improve loop** | Runs change, run and verify iterations on a task until it stops, through `charliebot improve start`. | `rust/crates/features/improve/`; `charliebot improve` in `rust/crates/app/cli/src/main.rs` |
| **Scheduled task** | Starts work on a schedule. Its prompt source is one of a prompt file, a handler, or an ordered list of worker steps (`steps`). | `configs/cron.default.yaml`; `rust/crates/features/cron/src/config.rs` |
| **Proactive agent** | Not a default task. `prompts/cron/proactive_agent/prompt.md` is sent as a fire's input when a host cron file sets `mode: master` and names it as its `prompt_file`. | `prompts/cron/proactive_agent/prompt.md`; `rust/crates/features/cron/src/loader.rs` (resolves `prompt_file`) |
| **Tenx project** | Not a default task. `dev/cron/tenx_project/prompt.md` is sent as a fire's input when a host cron file sets `mode: master` and names it as its `prompt_file`. | `dev/cron/tenx_project/prompt.md`; `rust/crates/features/cron/src/loader.rs` (resolves `prompt_file`) |

### 4.2 Sessions and Task Tree

A session is a node in the task tree. A session can be the root of a goal, a child that a lead delegated, or a scheduled task's session. Each task has runs. The run kinds are `manager_turn`, `work`, `review`, `iteration`, `scheduled_step` and `conditions_check`, which checks a finished `script-run` task against the test conditions its spec lists (`rust/crates/infra/core/src/run_kind.rs`). `charliebot session tree` prints the tree.

A project is a session that holds a project brief, and its tree; skill `project` states how it runs. Default tasks follow the instance time zone set in the host configuration, which defaults to the host zone. At 09:00 each day, `project-wake` tells each project lead what stood still in its project.

The older `ThreadMetadata` in `rust/crates/runtime/store/src/metadata.rs` is legacy. Worker state lives in the task tree.

### 4.3 Git Isolation and Landing

- A task with a repository has its own branch, `charliebot/task-{ts}-{id}`, and its work runs use their own worktree.
- `charliebot land` (`rust/crates/app/cli/src/commands/land.rs`, with the landing logic in `rust/crates/runtime/tasks/src/land.rs`) waits for the head's checks of the unmarked lines of `dev/required-checks.txt`, and of each `release-only` job that runs on pull_request and `needs` only those (the unit-test time recheck jobs, whose skip passes), before it queues the write, with no queue entry and no turn, when the CI gate applies (the base is the default branch, declares a pull_request workflow, and the head holds `dev/required-checks.txt`; any other landing records `landed-no-ci`). While no commit of main's last 10 has concluded its runs, a failure waits for the first that has. A failure that the newest concluded main commit also has does not count, and neither does one that the head's base commit has once its pending runs conclude; any other failure ends the landing `ci-failed` before the queue, and a check whose newest run is skipped with no newer run ends it `ci-timeout`, except a push run that GitHub replaced before it started, whose check takes the verdict of the first later main commit whose run was not replaced, once that run concludes (`rust/crates/runtime/tasks/src/land/head_gate.rs`, `rust/crates/runtime/tasks/src/land/replaced.rs`). A job that GitHub cancelled from outside is rerun once by the landing, and a job cancelled again after that rerun ends it `ci-timeout`. Holding the turn, it then rebases the reviewed branch onto the base branch and writes it with one push, and records `landed` — `landed-no-ci` when the gate does not hold the head — as soon as the push returns; main's own CI is `scripts/release.sh`'s gate, not the landing's. If the rebase conflicts, `charliebot land` aborts it, records `rebase-conflict` with the conflicting paths and base commit in `error`, and writes nothing; the task's review run resolves them as a conflict round, counted apart from the fix rounds, and a chain's third conflict records `landing-error` (`rust/crates/runtime/tasks/src/land/rebase_conflict.rs`). A change that the rebase leaves with no commit is already on the base, which the landing record names. A repo review run's landing accepts a head that moved past its review only when its tree is the clean rebase of the reviewed change: `git merge-tree` merges the reviewed change onto the head's base, and the head's tree must equal that merge (`rust/crates/runtime/tasks/src/land/review_rebase.rs`). Any other moved head records `review-needed` (exit 10), and the server queues a new independent review of it (`rust/crates/runtime/tasks/src/execution/review_spawn.rs`), up to the fix-round limit; a moved head past the limit lands as usual.
- The push guard admits a work run's push only to its own task branch, as a fast-forward or under its force-push grant (which never covers the default branch of a repository that a set `github.direct_land_repos` does not list), and a quick-edit run's landing queue refs under the queue's marker. It refuses every other push (`rust/crates/runtime/tasks/src/push_guard.rs`).
- A work run cannot land its own branch. Its `charliebot land` call is refused (`rust/crates/runtime/tasks/src/landing_caller.rs`).
- Dispatch refuses a base branch that `github.retired_branches` lists for the repository and names its replacement (`rust/crates/runtime/tasks/src/retired_branches.rs`).
- Dispatch also runs the launch's base branch and landing base reads, and refuses a base the launch would refuse. A read that fails or takes over 20 s lets the dispatch go on (`rust/crates/runtime/tasks/src/base_branch_check.rs`).
- When the config sets `github.direct_land_repos`, a task lands on a base branch only in a listed repository; dispatch writes `## Delivery` `- branch` into the spec of any other (`rust/crates/runtime/tasks/src/direct_landing.rs`).
- A task whose spec has a `## Delivery` section with `- branch` does not land. The reviewed branch is published, the landing records `approved-not-landed`, and nothing is written to the base (`rust/crates/runtime/tasks/src/delivery_mode.rs`, `rust/crates/runtime/tasks/src/branch_delivery.rs`).
- The reviewer's instructions forbid pushing the base branch with `git` by hand (`LAND_STEP` in `rust/crates/runtime/tasks/src/review_text.rs`).

## 5. Approvals and Where the User Steps In

The approval rules are owned by `prompts/master.md` (Action Boundaries and E2E Handover) and by `skills/plan-approval/SKILL.md`. This section names the parts that a contributor needs to know.

- **Confirm the reading.** An understanding page waits for its approver only when the estimated work exceeds about one worker-day (8 hours of worker time) or its result reaches other people. A host rule that requires a tracking issue makes the page wait for that answer whatever the size. Below the threshold, the line proceeds on its recommended reading and lists each place where another reading would change the result (`skills/plan-approval/SKILL.md`).
- **High-consequence steps wait for the user.** They are deleting unbacked-up data, an irreversible external transmission, a message in the user's name that reaches other people (except an `[AI auto reply]` message that goes without a click, `prompts/master.md`, External System Writes), any other step that affects other people (even with a local credential), spending beyond the budget or displacing others' queued cluster work, widening agent authority, merging into a shared main branch, and any step that an active rule names for the user's approval (`prompts/master.md`, Action Boundaries).
- **E2E handover.** A real user message that hands one goal to the agent tree approves that goal's high-consequence steps in advance, until delivery or a withdrawal (`prompts/master.md`, E2E Handover).
- **Reversible steps proceed.** For each choice the team makes for the user on a step it can undo alone, the reply, page or report names the choice and what it rests on, and ends the account at its outcome: the user raises any change (`prompts/master.md`, Action Boundaries).
- **Waiting on you.** The Status view of each session lists the items that wait for the user. Each item is one of `takeoff`, `user_action`, `review` or `read` (`prompts/master.md`, Status Block). A `user_action` item is an action or fact only the user has, such as a browser login; a `read` item is a page or document the session handed the user to read.
- **Draft cards.** A drafted message or a GitHub pull request or comment waits on its card, except that an `[AI auto reply]` message or comment may go out without a click (`prompts/master.md`, External System Writes). The server sends a draft only through the card's approval endpoint, `POST /api/sessions/{session_id}/drafts/{draft_id}/send` (`rust/crates/features/drafts/src/api.rs`).

## 6. Delegation, Review and Reports

The lead delegates a task, a worker runs it, and the result reaches the parent. For an `implement` task, the default type, a reviewer lands the result first; `charliebot delegate --help` describes the other types.

1. **Delegate.** The lead runs `charliebot delegate --repo <path> --base-branch <branch> --task-spec-file <file>` (`rust/crates/app/cli/src/commands/delegate.rs`). The CLI posts to `/api/internal/delegate`. `delegate_task_tree` (`rust/crates/runtime/tasks/src/routes.rs`) creates the child task and its first work run, and `execute_run` (`rust/crates/runtime/tasks/src/execution/launch.rs`) launches it.
2. **Work.** The worker runs in its worktree and is told not to rebase, merge or remove the worktree. Its events go to `events.jsonl` and out over the session WebSocket.
3. **Review.** When the work run of an `implement` task succeeds, `maybe_spawn_review` (`rust/crates/runtime/tasks/src/execution/after_run.rs`) starts a review run on the same task. `select_reviewer_backend` (`rust/crates/runtime/tasks/src/review.rs`) picks the reviewer backend. The reviewer reviews `git diff <base>...<branch>`, commits only to repair a blocking defect or to resolve a rebase conflict, reports every other finding, and lands the branch with `charliebot land`. A head with a repair or a resolved conflict gets a new independent review first, within the limits that section 4.1 states.
4. **Retry.** If a reviewer fails, the next selectable backend retries it. Failed reviewers stay excluded for that work run.
5. **Report.** A child's report reaches its parent node through `deliver_child_report` (`rust/crates/runtime/tasks/src/dispatch.rs`). The parent then decides the next step and reports to its own user. `trigger_master` (`rust/crates/runtime/tasks/src/master_trigger.rs`) is the separate path that wakes a chat-thread session.
6. **Worktree.** The executor removes the worktree once the task delivers (`rust/crates/runtime/tasks/src/execution.rs`).

## 7. Plans

For a large task, the lead drafts the plan before it builds.

- The lead writes the plan as an HTML artifact, using `prompts/plan_template.html`, and runs `charliebot plan present --file <artifact> --title <title>`. `charliebot plan amend --file <artifact> --note <why>` adds a version. `charliebot plan approve` records the approval on the latest version. `charliebot plan close --plan N --as superseded|abandoned|completed` ends the lineage. The plan logic lives in `rust/crates/features/artifacts/src/plans.rs` and `rust/crates/features/artifacts/src/plan_verbs.rs`.
- The web Plans panel shows each version, a diff against the one before, and block-anchored comments (`web/features/artifacts/static/plan-panel.js`).
- Each line approves its own plan after verify. The runtime gate in `rust/crates/runtime/store/src/task_tree.rs` (`check_task_authorization`, `runtime_gate`) admits `/delegate` and `/improve` only from an open manager whose ancestors are all open.

## 8. Memory and Knowledge

### 8.1 Memory Store

The memory store is a local git repository at `$CHARLIEBOT_HOME/memory/`. `ensure_store` in `rust/crates/features/memory/src/memory.rs` creates it on first use. Each entry is one fact in `entries/<topic>/<slug>.md`, with its scope, topic and audience in front matter. The `topics` file holds the controlled topic list.

- `charliebot memory add` stages a candidate in `staging/`; it does not write `entries/`.
- The daily memory-curation run lands its reviewed proposal into `entries/`. A session can also commit a change that the user approves (`skills/llm-context-guideline/SKILL.md`).
- `charliebot memory query` searches entries during a session.

### 8.2 Taste Index

`charliebot taste` records the user's choice precedents. The turn context reads them as the taste scope (`SCOPE_TASTE` in `rust/crates/runtime/services/src/turn.rs`).

### 8.3 Context

When a session nears its context window, the runtime auto-compacts it. The `compaction` call class names the option that runs the compaction call (section 9.2). The `cc-claude` and `cc-anthropic-compatible` option types take a `context_window` key that sets the auto-compact window for their runs (`rust/crates/backends/all/src/drivers/claude_code/README.md`). Worker tasks scope their files through the task spec.

## 9. Backends, Pools and Call Classes

### 9.1 Backends

`backends.options` in the host configuration lists the options. Each option's `type` is one of these names: `cc-claude`, `cc-anthropic-compatible`, `cc-openai-compatible`, `charlie-code`, `codex`, `devin`, `gemini`, `opencode` and `antigravity`. Each name belongs to a driver under `rust/crates/backends/all/src/drivers/`. The names that more than one crate spells are in `rust/crates/infra/core/src/backend_types.rs`. The backend traits (`Translate` and `AgentBackend`) are in `rust/crates/runtime/services/src/hooks/contracts.rs`.

The current option list is in `configs/config.example.yaml` and in each deployment's own host configuration. Read those files for the list, not this document.

### 9.2 Pools and Call Classes

- `backends.pools` groups options into pools. `rust/crates/runtime/agents/src/slot_selector.rs` selects a member.
  - Each member names a `backends.options` entry, whose `billing` is `subscription` or `payg`.
  - A call tries healthy subscriptions, near-full subscriptions, the first selectable pay-as-you-go slot in list
    order, then overflow subscriptions.
  - A session on a `payg` member returns at a turn start to a `payg` member listed earlier that differs from it only in
    `credential`, once that member is selectable.
  - In the best available subscription tier, logins across members rank by weekly score.
- `backends.calls` names the option or pool that each call class runs on. The call classes are `worker`, `improve`, `verify`, `review`, `cold_read`, `probe`, `autoname`, `triage`, `thread`, `new_session`, `improve_review`, `compaction`, `web_search` and `judge` (`rust/crates/infra/core/src/config.rs`).
- A call class with no setting refuses to run and names its key.
- A member that runs out of quota cools until its stated reset, or, when the error states none, for 2 hours after a spent gateway budget and 30 minutes after any other error. The state is kept in `state/quota_ledger.json`. The quota panel keeps the last reading of each account in `state/quota_readings.json`, so a restart shows the readings at once. A turn that hits the limit continues on the next member under a switch note (`rust/crates/runtime/tasks/src/handoff.rs`).
- `charliebot backend resolve --call <class>` prints the option the server picks. `charliebot backend run` runs one option once in the current directory (`rust/crates/runtime/agents/src/call_resolve.rs`, `rust/crates/runtime/agents/src/backend_run.rs`).

## 10. Worker Instructions

Each run writes its managed instructions to `harness_instructions.md` in its run directory (`HARNESS_INSTRUCTIONS_NAME` in `rust/crates/runtime/tasks/src/worker.rs`). The text holds the worker's role rules from `prompts/worker.md`, the review rules from `rust/crates/runtime/tasks/src/review_text.rs` for a reviewer, and the memory block. The worktree itself is never written, so the repository's own guide files stay in effect. Each backend passes the file on every launch, including resumed runs, through the mechanism its CLI offers. A manager turn is the one path that writes an instructions file into a working directory (`CLAUDE.md` or `AGENTS.md`).

## 11. Communication and Streaming

- **WebSockets** carry live events: `/ws/sessions/{session_id}` for session events, `/ws/terminal` for the web terminal, `/ws/voice/{session_id}` for voice previews, `/ws/talk/trial` for the Talk tab's live session, and `/ws/browser` for the shared-browser extension. The browser does not read SSE. Historical logs load over HTTP GET.
- **Persistence.** Run state is written to disk as it changes, so a manager can resume after a restart.
- **Streams.** A Claude Code worker runs with `--output-format stream-json --verbose`, and its raw stream goes to `agent.raw.ndjson`. Each backend's `translate` method turns the native stream into the events in `events.jsonl`.
- **Frames.** `socket_frames` in `rust/crates/runtime/store/src/streaming.rs` shapes the copy that goes to the page. `data/chat_events.jsonl` keeps the full events.

## 12. User Interface

- **Sidebar.** Sessions are grouped, can be filtered, and can be starred, archived and forked. Each row shows its state, including running, queued, unread, pending trigger, pending plan and Waiting on you (`web/static/js/sidebar/`).
- **Session views.** For you shows the replies addressed to the user. Everything shows the full transcript. Status shows the Goal, Remaining, Now and Waiting on you fields (`web/templates/index.html`).
- **Side questions.** A pane beside the chat forks the session's conversation for one question and answers with its text and token use; nothing is stored (`rust/crates/features/side_question/`).
- **Tabs.** Terminal, Plans, Chat and, with `voice.talk.trial` configured, Talk.
- **Trace.** The Perfetto trace view is in `web/features/trace/templates/perfetto.html`.
- **Voice.** Push-to-talk records locally and transcribes online through the selected backend: `gemini`, `muse` or `openai_realtime`. The configuration is in `voice.backends.<id>` (`rust/crates/features/voice/src/config.rs`). The transcript shows first, then goes to the master with the voice note (`rust/crates/features/voice/src/turn.rs`). The Talk tab's live session relays through the server, so the model key stays server-side (`voice.talk.trial`, `rust/crates/features/voice/src/talk/`).
- **File server.** `/absolute_filepath/{*path}` answers GET and HEAD with a directory listing or a file the server can read (`rust/crates/features/files/`).
- **Shared browser.** `/browser/connect` pairs a Chrome extension with the agent; `charliebot browser` sends its commands through `/api/browser/command` (`rust/crates/features/browser/`).
- **Slack auto-reply.** `/slack-auto-reply?session=<id>` lists the Slack messages the AI answered or held, with Done and correction routes (`rust/crates/features/slack_auto_reply/`).

## 13. Configuration and Secrets

- The host configuration (`config.star`, else `config.yaml`; "Host configuration" in `skills/charliebot/SKILL.md`) holds the settings in sections. `configs/config.example.yaml` is the example file for those sections.
- `credentials.yaml` holds the secrets as section -> key, such as the API keys.
- A value that starts with `op://` is a 1Password reference; every other value is the secret itself (`rust/crates/infra/core/src/credentials.rs`). The server runs `op read` for each reference at start and when the file changes, tries failed ones again every 5 minutes, and keeps the values in memory only. Commands get them from the server over the socket `run/credentials.sock`, which only the server's user can open. A reference that cannot be read is an error that names the entry; it is never read as unset. After a new token, a connected Slack, Discord or Feishu listener needs a server restart.
- To set it up: install `op` on the server's `PATH`, make a 1Password vault for CharlieBot alone, give a service account read access to that vault and no other, and put its token in `onepassword.service_account_token`.
- Keep these entries raw: tokens that CharlieBot rewrites (`feishu.user_access_token`, `feishu.refresh_token`, a Google account's `refresh_token` that `exchange-code` writes), and `slack.bot_token` where the server-down alert is on, since it posts while no server can fetch. Keeping `charliebot.access_key` raw is advised: while 1Password is unreachable a referenced key refuses every login.
- The trial and improve-round tools that copy a credential into another home or host stop when that entry is a reference.
- Before a switch to a release without this feature, replace each `op://` value with its raw value.
- Agent tool output shows `<masked: credentials.yaml section.key>` in place of each value under a key ending in `key`, `token`, `secret` or `password` that has 16 characters or more (`rust/crates/infra/core/src/secret_mask.rs`).
- `paths.secret_files` in the host configuration lists further files, whose secrets show as `<masked: PATH#ENTRY>` under the same length rule; the short last body line of a private key may stay readable. The file's form decides its secrets: JSON and `KEY=value` files give the values of keys with those endings, netrc its passwords, a PEM or OpenSSH private key each body line, and any other one-line file the line. A file that is missing, unreadable or of another form is reported by path, and the other sources stay masked (`rust/crates/infra/core/src/secret_mask/files.rs`).
- `charliebot secret run --env NAME=SECRET -- PROGRAM` starts the program with the value in `NAME`, so the caller names a secret without reading it. `SECRET` is `section.key` of `credentials.yaml` or `PATH#ENTRY` as the mask text writes it (`PATH#private-key` is the whole key file).
- The mask matches the stored text: a value that is split or encoded is not masked.
- `charliebot scan-guard` refuses a write that adds such a mask text to an existing file, so writing a masked read back cannot replace the stored value; agy's writes do not pass the guard (`rust/crates/app/cli/src/commands/scan_guard/masked_write.rs`).
- `charliebot.access_key` in `credentials.yaml` is the key that the web login asks for. The server also signs run tokens with it (`rust/crates/infra/core/src/run_token.rs`). The example file is `configs/credentials.example.yaml`.
- The backup section names the restic repository (`backup.repository`) and either its password file (`backup.password_file`) or, for an empty-password repository, `backup.insecure_no_password: true` (`rust/crates/features/cron/src/backup/config.rs`).
- The disk sweep names its standing classes under `disk_sweep.classes` (`rust/crates/features/disk_sweep/src/config.rs`).

## 14. Development

- **Style.** Follow [AGENTS.md](../AGENTS.md): Google style with 2-space indentation, Rust at 100 columns, and other code at 120 columns.
- **Build and test.** [rust/README.md](../rust/README.md) describes the Rust workspace. `dev/remote-run/README.md` describes the build hosts. The web tests are `node --test` from `web/`.
- **Checks.** CI runs the jobs that `.github/workflows/ci.yml` defines. `dev/required-checks.txt` lists the required ones: `charliebot land` waits for its unmarked lines, and for each `release-only` job that runs on pull_request and `needs` only those (a skip of such a job passes), before queueing, and `scripts/release.sh` requires every line, `release-only` ones included, on the `main` commit. A repository opts in to the CI gate by holding `dev/required-checks.txt` at its head; section 4.3 names the other conditions. For a head the gate holds, `charliebot land` and `charliebot land queue pr-merge` wait for and judge the checks of the unmarked lines. A head without the list is not held by the CI gate: `charliebot land` records `landed-no-ci`, and `charliebot land queue pr-merge` merges with no check wait. `dev/check-pre-land.sh` runs the static checks that CI runs before any build, then `cargo fmt --check` and the structure tests, which `charliebot land` runs before it writes the base branch.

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
| Web UI | `web/` |
| Store API | [docs/store-api.md](store-api.md) |
| Networking | [docs/networking.md](networking.md) |
